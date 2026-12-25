//! Live updates of a conversation as server-sent events (console-webchat
//! D6).
//!
//! The stream subscribes to the [`ChatHub`] first, then sends the entries
//! after the client's last seen seq (`Last-Event-ID`, or `?after=` on the
//! first connection) from the store, then forwards live events, skipping
//! entries it already sent. It ends — and the browser reconnects with its
//! `Last-Event-ID` — after [`MAX_STREAM`], when the subscriber lags behind,
//! when the member is no longer a member, and when the platform shuts
//! down.
//!
//! Events: `entry` (id = seq, data = the entry's HTML), `status` (JSON
//! `{seq, status, label}`), `progress` (the progress text; empty when it
//! is removed).

use std::collections::VecDeque;
use std::convert::Infallible;
use std::time::Duration;

use agents_channel_console::ChatEvent;
use agents_core::TenantId;
use agents_store::{ConsoleEntry, Store};
use askama::Template;
use axum::extract::{Path, Query};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::Stream;
use serde::Deserialize;
use tokio::sync::{broadcast, watch};
use tokio::time::Instant;

use super::{EntryFragment, entry_view, status_key, status_label, visible_thread};
use crate::console::i18n::Tr;
use crate::console::workspace::Ws;

/// Longest life of one stream; the browser then reconnects (and the
/// session and membership are checked again).
pub const MAX_STREAM: Duration = Duration::from_secs(600);
/// Keep-alive comment interval (proxies close idle connections).
pub const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// Entries replayed at most per connection.
const REPLAY_LIMIT: u32 = 500;

#[derive(Debug, Deserialize)]
pub(crate) struct EventsQuery {
    #[serde(default)]
    after: Option<i64>,
}

/// `GET /console/w/{ws}/chat/t/{thread}/events`.
pub(crate) async fn events(
    ws: Ws,
    Path((_, id)): Path<(String, String)>,
    Query(q): Query<EventsQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(chat) = ws.app.deps.chat.clone() else {
        return ws.not_found().await;
    };
    let thread = match visible_thread(&ws, &id).await {
        Ok(Some(t)) => t,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let after = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<i64>().ok())
        .or(q.after)
        .unwrap_or(0)
        .max(0);
    let hub = chat.hub();
    let tenant = ws.tenant.id;
    // Subscribe before reading the store: nothing written in between is
    // missed, duplicates are skipped by seq.
    let rx = hub.subscribe(tenant, &thread.id);
    let backlog = match ws
        .store()
        .console_entries_after(&thread.id, after, REPLAY_LIMIT)
        .await
    {
        Ok(b) => b,
        Err(e) => return ws.internal_error(&e).await,
    };
    let state = StreamState {
        store: ws.app.store().clone(),
        tenant,
        agent_slug: thread.agent_slug.to_string(),
        me: ws.session.user_id.clone(),
        tr: ws.tr(),
        rx,
        shutdown: chat.shutdown(),
        deadline: Instant::now() + MAX_STREAM,
        last: after,
        pending: backlog.into_iter().map(Pending::Entry).collect(),
        done: false,
    };
    let mut state = state;
    if let Some(p) = hub.progress(tenant, &thread.id) {
        state.pending.push_back(Pending::Progress(Some(p)));
    }
    let mut resp = Sse::new(stream(state))
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
        .into_response();
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

enum Pending {
    Entry(ConsoleEntry),
    Progress(Option<String>),
}

struct StreamState {
    store: Store,
    tenant: TenantId,
    agent_slug: String,
    me: String,
    tr: Tr,
    rx: broadcast::Receiver<ChatEvent>,
    shutdown: watch::Receiver<bool>,
    deadline: Instant,
    /// The highest seq sent.
    last: i64,
    pending: VecDeque<Pending>,
    done: bool,
}

impl StreamState {
    fn entry_event(&mut self, e: &ConsoleEntry) -> Option<Event> {
        if e.seq <= self.last {
            return None;
        }
        self.last = e.seq;
        let view = entry_view(self.tr, e, &self.me, &self.agent_slug);
        let html = EntryFragment { e: &view }.render().ok()?;
        Some(
            Event::default()
                .event("entry")
                .id(e.seq.to_string())
                .data(html),
        )
    }

    fn progress_event(p: Option<&str>) -> Event {
        Event::default()
            .event("progress")
            .data(p.unwrap_or_default())
    }

    /// Whether the member may still read the thread.
    async fn still_member(&self) -> bool {
        matches!(
            self.store.tenant(self.tenant).member(&self.me).await,
            Ok(Some(_))
        )
    }

    async fn next(&mut self) -> Option<Event> {
        if self.done {
            return None;
        }
        while let Some(p) = self.pending.pop_front() {
            match p {
                Pending::Entry(e) => {
                    if let Some(ev) = self.entry_event(&e) {
                        return Some(ev);
                    }
                }
                Pending::Progress(p) => return Some(Self::progress_event(p.as_deref())),
            }
        }
        loop {
            if *self.shutdown.borrow() {
                return None;
            }
            let event = tokio::select! {
                _ = tokio::time::sleep_until(self.deadline) => return None,
                changed = self.shutdown.changed() => {
                    if changed.is_err() || *self.shutdown.borrow() {
                        return None;
                    }
                    continue;
                }
                event = self.rx.recv() => event,
            };
            let event = match event {
                Ok(e) => e,
                // Fell behind or the hub went away: end; the browser
                // reconnects and catches up from the store.
                Err(_) => return None,
            };
            if !self.still_member().await {
                self.done = true;
                return None;
            }
            match event {
                ChatEvent::Entry(e) => {
                    if let Some(ev) = self.entry_event(&e) {
                        return Some(ev);
                    }
                }
                ChatEvent::Status { seq, status } => {
                    let data = serde_json::json!({
                        "seq": seq,
                        "status": status_key(status),
                        "label": status_label(self.tr, status),
                    });
                    return Some(Event::default().event("status").data(data.to_string()));
                }
                ChatEvent::Progress(p) => return Some(Self::progress_event(p.as_deref())),
            }
        }
    }
}

fn stream(state: StreamState) -> impl Stream<Item = Result<Event, Infallible>> {
    futures::stream::unfold(state, |mut state| async move {
        let event = state.next().await?;
        Some((Ok(event), state))
    })
}
