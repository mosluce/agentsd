//! Acceptance tests of the console chat (console-webchat): the Chat page
//! drives the real chat path (handler, runner, scripted model, fake
//! sandbox) through HTTP, and live updates arrive as server-sent events.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod acc_mt5;

use std::time::Duration;

use acc_mt5::*;
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_core::{AgentId, TenantRole};
use agents_scheduler::{Actor, DecisionSource, ScheduleDelivery, ScheduleDraftInput};
use agents_store::{ConsoleEntry, ConsoleEntryKind, ConsoleEntryStatus, DeliveryStatus};
use axum::http::StatusCode;
use serde_json::{Value, json};

/// A second member of tenant A (an admin), signing in with Discord.
const A2: &str = "310000000000000002";

async fn daemon() -> Daemon {
    Daemon::start_with(Opts {
        chat: true,
        ..Opts::default()
    })
    .await
}

fn ws(d: &Daemon) -> String {
    format!("/console/w/{}", d.a.id)
}

/// The thread id a Chat page shows (`data-thread="…"`).
fn thread_of(body: &str) -> String {
    let m = "data-thread=\"";
    let s = body.find(m).unwrap_or_else(|| panic!("no thread: {body}")) + m.len();
    let e = body[s..].find('"').unwrap();
    body[s..s + e].to_owned()
}

async fn entries(d: &Daemon, thread: &str) -> Vec<ConsoleEntry> {
    d.store
        .tenant(d.a.id)
        .console_entries_tail(thread, 500)
        .await
        .unwrap()
}

/// Waits until the thread's transcript satisfies `ok` (5 s at most).
async fn wait_for(
    d: &Daemon,
    thread: &str,
    ok: impl Fn(&[ConsoleEntry]) -> bool,
) -> Vec<ConsoleEntry> {
    for _ in 0..200 {
        let es = entries(d, thread).await;
        if ok(&es) {
            return es;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("transcript never matched: {:#?}", entries(d, thread).await);
}

fn replies(es: &[ConsoleEntry]) -> Vec<&str> {
    es.iter()
        .filter(|e| e.kind == ConsoleEntryKind::Reply)
        .map(|e| e.text.as_str())
        .collect()
}

/// Sends `text` to `thread` from `page` (no script: expects a redirect).
async fn say(b: &mut Browser, page: &str, ws: &str, thread: &str, text: &str) -> Resp {
    let csrf = b.get(page).await.csrf();
    b.post(
        &format!("{ws}/chat/t/{thread}/messages"),
        &csrf,
        &[("text", text)],
    )
    .await
}

/// Sends `text` like the page's script (JSON answer).
async fn say_js(b: &mut Browser, page: &str, ws: &str, thread: &str, text: &str) -> Resp {
    let csrf = b.get(page).await.csrf();
    b.post(
        &format!("{ws}/chat/t/{thread}/messages"),
        &csrf,
        &[("text", text), ("js", "1")],
    )
    .await
}

fn json_text(v: &[Value]) -> String {
    serde_json::to_string(v).unwrap()
}

async fn add_admin(d: &Daemon) -> Browser {
    d.store
        .tenant(d.a.id)
        .add_member(A2, TenantRole::Admin)
        .await
        .unwrap();
    d.login(A2, "Ken").await
}

/// Creates a session bound to `agent` as `b` and returns its id.
async fn create_session(b: &mut Browser, ws: &str, name: &str, agent: &str) -> String {
    let r = b
        .submit(
            &format!("{ws}/chat/sessions/new"),
            &format!("{ws}/chat/sessions"),
            &[("name", name), ("agent", agent)],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    r.location.rsplit('/').next().unwrap().to_owned()
}

// ---------------------------------------------------------------- SSE

/// A minimal server-sent events client.
struct Sse {
    resp: reqwest::Response,
    buf: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Ev {
    event: String,
    id: String,
    data: String,
}

impl Sse {
    async fn open(b: &Browser, path: &str, last_event_id: Option<i64>) -> Result<Self, StatusCode> {
        let cookies = b
            .cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        let mut req = b
            .http
            .get(format!("{}{path}", b.base))
            .header("cookie", cookies)
            .header("accept", "text/event-stream");
        if let Some(id) = last_event_id {
            req = req.header("last-event-id", id.to_string());
        }
        let resp = req.send().await.unwrap();
        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
        if status != StatusCode::OK {
            return Err(status);
        }
        Ok(Self {
            resp,
            buf: String::new(),
        })
    }

    /// The next event (keep-alive comments skipped); `None` when the stream
    /// ended or nothing arrived within `wait`.
    async fn next(&mut self, wait: Duration) -> Option<Ev> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some(end) = self.buf.find("\n\n") {
                let block = self.buf[..end].to_owned();
                self.buf.drain(..end + 2);
                let mut ev = Ev {
                    event: "message".into(),
                    id: String::new(),
                    data: String::new(),
                };
                let mut data = Vec::new();
                let mut any = false;
                for line in block.lines() {
                    if line.starts_with(':') {
                        continue;
                    }
                    any = true;
                    let (k, v) = line.split_once(':').unwrap_or((line, ""));
                    let v = v.strip_prefix(' ').unwrap_or(v);
                    match k {
                        "event" => ev.event = v.to_owned(),
                        "id" => ev.id = v.to_owned(),
                        "data" => data.push(v.to_owned()),
                        _ => {}
                    }
                }
                if !any {
                    continue;
                }
                ev.data = data.join("\n");
                return Some(ev);
            }
            let chunk = tokio::time::timeout_at(deadline, self.resp.chunk()).await;
            match chunk {
                Ok(Ok(Some(bytes))) => self.buf.push_str(&String::from_utf8_lossy(&bytes)),
                _ => return None,
            }
        }
    }

    /// The next `entry` event.
    async fn next_entry(&mut self, wait: Duration) -> Option<Ev> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let ev = self.next(left).await?;
            if ev.event == "entry" {
                return Some(ev);
            }
        }
    }
}

const WAIT: Duration = Duration::from_secs(5);
/// The tenant event poller runs every 2 s.
const PICKUP: Duration = Duration::from_millis(3500);

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn direct_message_runs_every_message_and_keeps_the_context() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let home = mei.get(&format!("{ws}/chat")).await;
    assert_eq!(home.status, StatusCode::OK, "{}", home.body);
    assert!(
        home.body
            .contains(&format!("{ws}/chat\" aria-current=\"page\"")),
        "nav: {}",
        home.body
    );
    let page = format!("{ws}/chat/dm/{WRITER}");
    let thread = thread_of(&mei.get(&page).await.body);
    assert!(thread.starts_with("d_"), "{thread}");

    d.provider.push_response(text_response("hello Mei"));
    let r = say(&mut mei, &page, &ws, &thread, "hi").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location, page);
    let es = wait_for(&d, &thread, |es| replies(es) == ["hello Mei"]).await;
    let mine = es
        .iter()
        .find(|e| e.kind == ConsoleEntryKind::Human)
        .unwrap();
    assert!(mine.triggered);
    assert_eq!(mine.author_name.as_deref(), Some("Mei"));
    let es = wait_for(&d, &thread, |es| {
        es[0].status == Some(ConsoleEntryStatus::Done)
    })
    .await;
    assert_eq!(es[0].author_person.as_deref(), Some(A1));
    let first = d.provider.requests();
    assert!(
        json_text(&first[0].messages).contains("message from: Mei"),
        "{:?}",
        first[0].messages
    );

    // The next message continues the conversation.
    d.provider.push_response(text_response("PINEAPPLE"));
    say(&mut mei, &page, &ws, &thread, "what is the secret?").await;
    wait_for(&d, &thread, |es| replies(es).len() == 2).await;
    let second = &d.provider.requests()[1];
    assert!(
        json_text(&second.messages).contains("hello Mei"),
        "no history: {:?}",
        second.messages
    );

    // A new conversation starts from an empty history; the transcript
    // keeps the old messages and marks the start.
    let csrf = mei.get(&page).await.csrf();
    let r = mei
        .post(&format!("{ws}/chat/dm/{WRITER}/new"), &csrf, &[])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let es = entries(&d, &thread).await;
    assert_eq!(es.last().unwrap().kind, ConsoleEntryKind::Divider);
    d.provider.push_response(text_response("who are you?"));
    say(&mut mei, &page, &ws, &thread, "the secret?").await;
    wait_for(&d, &thread, |es| replies(es).len() == 3).await;
    let third = &d.provider.requests()[2];
    assert!(
        !json_text(&third.messages).contains("PINEAPPLE"),
        "{:?}",
        third.messages
    );
    assert_eq!(replies(&entries(&d, &thread).await)[0], "hello Mei");

    // The run is recorded on the console channel, and the usage page names it.
    let usage = mei.get(&format!("{ws}/usage")).await;
    assert!(usage.body.contains("Console"), "{}", usage.body);
}

#[tokio::test]
async fn direct_messages_are_private_to_their_member() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let mut ken = add_admin(&d).await;
    let page = format!("{ws}/chat/dm/{WRITER}");
    let meis = thread_of(&mei.get(&page).await.body);
    let kens = thread_of(&ken.get(&page).await.body);
    assert_ne!(meis, kens);
    // Ken cannot read or write Mei's direct message.
    let csrf = ken.get(&page).await.csrf();
    let r = ken
        .post(
            &format!("{ws}/chat/t/{meis}/messages"),
            &csrf,
            &[("text", "hi")],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(matches!(
        Sse::open(&ken, &format!("{ws}/chat/t/{meis}/events"), None).await,
        Err(StatusCode::NOT_FOUND)
    ));
    assert!(entries(&d, &meis).await.is_empty());
    // The owner neither.
    let csrf = mei.get(&page).await.csrf();
    let r = mei
        .post(
            &format!("{ws}/chat/t/{kens}/messages"),
            &csrf,
            &[("text", "hi")],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn non_members_get_the_shared_404() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let thread = thread_of(&mei.get(&format!("{ws}/chat/dm/{WRITER}")).await.body);
    let mut bob = d.login(B1, "Bob").await;
    for path in [
        format!("{ws}/chat"),
        format!("{ws}/chat/dm/{WRITER}"),
        format!("{ws}/chat/sessions/new"),
    ] {
        assert_eq!(bob.get(&path).await.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert!(matches!(
        Sse::open(&bob, &format!("{ws}/chat/t/{thread}/events"), None).await,
        Err(StatusCode::NOT_FOUND)
    ));
}

#[tokio::test]
async fn sessions_are_shared_and_follow_the_group_rule() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let mut ken = add_admin(&d).await;
    let id = create_session(&mut ken, &ws, "Marketing", WRITER).await;
    assert!(id.starts_with("s_"), "{id}");
    let page = format!("{ws}/chat/s/{id}");
    // Every member sees it in the list.
    let home = mei.get(&format!("{ws}/chat")).await;
    assert!(home.body.contains("Marketing"), "{}", home.body);

    // A message without the mention is shown but never reaches the agent.
    say(&mut mei, &page, &ws, &id, "the secret is MANGO").await;
    say(&mut mei, &page, &ws, &id, "mail team@writer.example").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(d.provider.request_count(), 0);
    let es = entries(&d, &id).await;
    assert_eq!(es.len(), 2);
    assert!(es.iter().all(|e| !e.triggered && e.status.is_none()));

    // The mention runs the agent, which never saw the chatter.
    d.provider.push_response(text_response("I don't know"));
    say(&mut ken, &page, &ws, &id, "@writer what is the secret?").await;
    wait_for(&d, &id, |es| replies(es) == ["I don't know"]).await;
    let req = &d.provider.requests()[0];
    let msgs = json_text(&req.messages);
    assert!(!msgs.contains("MANGO"), "{msgs}");
    assert!(msgs.contains("message from: Ken"), "{msgs}");

    // Two members in the same session: each message names its author.
    d.provider.push_response(text_response("ok Mei"));
    say(&mut mei, &page, &ws, &id, "thanks @writer").await;
    wait_for(&d, &id, |es| replies(es).len() == 2).await;
    let req = &d.provider.requests()[1];
    let last_user = json_text(&req.messages);
    assert!(last_user.contains("message from: Mei"), "{last_user}");
    // Sequential in the conversation: the second run saw the first reply.
    assert!(last_user.contains("I don't know"), "{last_user}");
}

#[tokio::test]
async fn session_management() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let mut ken = add_admin(&d).await;
    let id = create_session(&mut mei, &ws, "Ops", WRITER).await;
    let page = format!("{ws}/chat/s/{id}");

    // Any member renames; the agent cannot change.
    let csrf = ken.get(&page).await.csrf();
    let r = ken
        .post(
            &format!("{ws}/chat/s/{id}/rename"),
            &csrf,
            &[("name", "Ops 2")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let csrf = ken.get(&page).await.csrf();
    let unique = d.a.unique_slug;
    ken.post(
        &format!("{ws}/chat/s/{id}/rename"),
        &csrf,
        &[("name", "Ops 3"), ("agent", unique)],
    )
    .await;
    let t = d
        .store
        .tenant(d.a.id)
        .console_thread(&id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(t.name.as_deref(), Some("Ops 2"));
    assert_eq!(t.agent_key, d.a.writer);

    // Invalid names are refused.
    let r = mei
        .submit(
            &format!("{ws}/chat/sessions/new"),
            &format!("{ws}/chat/sessions"),
            &[("name", "  "), ("agent", WRITER)],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);

    // Only the creator or an owner deletes: Ken (admin, not the creator)
    // cannot.
    let r = ken.get(&format!("{ws}/chat/s/{id}/delete")).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let csrf = ken.get(&page).await.csrf();
    let r = ken
        .post(&format!("{ws}/chat/s/{id}/delete"), &csrf, &[])
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(
        d.store
            .tenant(d.a.id)
            .console_thread(&id)
            .await
            .unwrap()
            .is_some()
    );
    // Mei (creator and owner) can.
    say(&mut mei, &page, &ws, &id, "hello").await;
    let r = mei
        .submit(
            &format!("{ws}/chat/s/{id}/delete"),
            &format!("{ws}/chat/s/{id}/delete"),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        d.store
            .tenant(d.a.id)
            .console_thread(&id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(entries(&d, &id).await.is_empty());
    assert_eq!(mei.get(&page).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn messages_are_validated() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let page = format!("{ws}/chat/dm/{WRITER}");
    let thread = thread_of(&mei.get(&page).await.body);
    let long = "x".repeat(d.config.limits.console_message_max_chars + 1);
    let r = say(&mut mei, &page, &ws, &thread, &long).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let r = say_js(&mut mei, &page, &ws, &thread, &long).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("error"), "{}", r.body);
    let r = say_js(&mut mei, &page, &ws, &thread, "   ").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(entries(&d, &thread).await.is_empty());
    assert_eq!(d.provider.request_count(), 0);
    // A valid message with the script gets its seq.
    d.provider.push_response(text_response("ok"));
    let r = say_js(&mut mei, &page, &ws, &thread, "hi").await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.body);
    let v: Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(v["seq"], 1);
}

#[tokio::test]
async fn live_updates_reach_every_viewer_and_catch_up() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let mut ken = add_admin(&d).await;
    let id = create_session(&mut mei, &ws, "Live", WRITER).await;
    let page = format!("{ws}/chat/s/{id}");
    let events = format!("{ws}/chat/t/{id}/events");
    let mut a = Sse::open(&mei, &format!("{events}?after=0"), None)
        .await
        .unwrap();
    let mut b = Sse::open(&ken, &format!("{events}?after=0"), None)
        .await
        .unwrap();

    say(&mut ken, &page, &ws, &id, "hi all").await;
    for s in [&mut a, &mut b] {
        let ev = s.next_entry(WAIT).await.expect("entry");
        assert_eq!(ev.id, "1");
        assert!(ev.data.contains("hi all"), "{}", ev.data);
        assert!(ev.data.contains("Ken"), "{}", ev.data);
    }

    // A reply with HTML is shown as text.
    d.provider
        .push_response(text_response("**done** <script>alert(1)</script>"));
    say(&mut mei, &page, &ws, &id, "@writer go").await;
    let mut kinds = Vec::new();
    let mut reply = None;
    while let Some(ev) = a.next(WAIT).await {
        kinds.push(ev.event.clone());
        if ev.event == "entry" && ev.data.contains("done") {
            reply = Some(ev.data.clone());
        }
        if ev.event == "status" && ev.data.contains("\"done\"") {
            break;
        }
    }
    let reply = reply.expect("reply event");
    assert!(!reply.contains("<script>"), "{reply}");
    assert!(reply.contains("&lt;script&gt;"), "{reply}");
    assert!(reply.contains("<strong>done</strong>"), "{reply}");
    assert!(kinds.contains(&"status".to_owned()), "{kinds:?}");
    let page_body = mei.get(&page).await.body;
    assert!(!page_body.contains("<script>alert(1)"), "{page_body}");

    // Reconnecting with Last-Event-ID replays only what came after.
    let mut again = Sse::open(&ken, &events, Some(1)).await.unwrap();
    let ev = again.next_entry(WAIT).await.unwrap();
    assert_eq!(ev.id, "2");
    assert!(ev.data.contains("@writer go"), "{}", ev.data);
    let ev = again.next_entry(WAIT).await.unwrap();
    assert_eq!(ev.id, "3");
}

#[tokio::test]
async fn runs_finish_without_any_connection() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let page = format!("{ws}/chat/dm/{WRITER}");
    let thread = thread_of(&mei.get(&page).await.body);
    d.provider.push_response(text_response("finished anyway"));
    let r = say_js(&mut mei, &page, &ws, &thread, "work on this").await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    // Nobody is watching; the reply is still stored.
    wait_for(&d, &thread, |es| replies(es) == ["finished anyway"]).await;
    let body = mei.get(&page).await.body;
    assert!(body.contains("finished anyway"), "{body}");
}

#[tokio::test]
async fn a_removed_member_loses_the_stream() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let ken = add_admin(&d).await;
    let id = create_session(&mut mei, &ws, "S", WRITER).await;
    let page = format!("{ws}/chat/s/{id}");
    let mut s = Sse::open(&ken, &format!("{ws}/chat/t/{id}/events?after=0"), None)
        .await
        .unwrap();
    d.store.tenant(d.a.id).remove_member(A2).await.unwrap();
    say(&mut mei, &page, &ws, &id, "secret plans").await;
    assert_eq!(s.next_entry(WAIT).await, None);
    let mut ken = ken;
    assert_eq!(ken.get(&page).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn streams_end_at_shutdown() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let thread = thread_of(&mei.get(&format!("{ws}/chat/dm/{WRITER}")).await.body);
    let mut s = Sse::open(&mei, &format!("{ws}/chat/t/{thread}/events?after=0"), None)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    d.asm.console_streams.send(true).unwrap();
    // The stream ends (no event, end of body) well before the keep-alive.
    assert_eq!(s.next(WAIT).await, None);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn suspended_workspaces_cannot_chat() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let page = format!("{ws}/chat/dm/{WRITER}");
    let thread = thread_of(&mei.get(&page).await.body);
    let csrf = mei.get(&page).await.csrf();
    d.store.operator().suspend(d.a.id).await.unwrap();
    let r = mei
        .post(
            &format!("{ws}/chat/t/{thread}/messages"),
            &csrf,
            &[("text", "hi")],
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert!(entries(&d, &thread).await.is_empty());
}

#[tokio::test]
async fn refusals_are_notices() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let page = format!("{ws}/chat/dm/{WRITER}");
    let thread = thread_of(&mei.get(&page).await.body);
    // Through the CLI, like an operator: the daemon picks the change up
    // from the tenant event log.
    d.cli(&["tenant", "set-quota", &d.a.id.to_string(), "0"]);
    tokio::time::sleep(PICKUP).await;
    say(&mut mei, &page, &ws, &thread, "hi").await;
    let es = wait_for(&d, &thread, |es| {
        es.iter().any(|e| e.kind != ConsoleEntryKind::Human)
    })
    .await;
    assert_eq!(d.provider.request_count(), 0);
    let notice = es
        .iter()
        .find(|e| e.kind != ConsoleEntryKind::Human)
        .unwrap();
    assert!(notice.text.to_lowercase().contains("quota"), "{notice:?}");
}

#[tokio::test]
async fn disabled_agents_answer_with_a_notice() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let id = create_session(&mut mei, &ws, "S", WRITER).await;
    let page = format!("{ws}/chat/s/{id}");
    d.asm
        .directory
        .set_disabled(d.a.id, d.a.writer, true)
        .await
        .unwrap();
    let body = mei.get(&page).await.body;
    assert!(
        !body.contains(&format!("{ws}/chat/dm/{WRITER}\"")),
        "listed: {body}"
    );
    say(&mut mei, &page, &ws, &id, "@writer hi").await;
    let es = wait_for(&d, &id, |es| {
        es.iter().any(|e| e.kind == ConsoleEntryKind::Notice)
    })
    .await;
    assert!(es.iter().any(|e| e.text.contains("disabled")), "{es:?}");
    assert_eq!(d.provider.request_count(), 0);
}

#[tokio::test]
async fn skill_changes_are_made_as_the_speaker() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let mut ken = add_admin(&d).await;
    d.store
        .tenant(d.a.id)
        .set_chat_skill_edits_enabled(d.a.writer, true)
        .await
        .unwrap();
    let id = create_session(&mut mei, &ws, "S", WRITER).await;
    let page = format!("{ws}/chat/s/{id}");
    d.provider.push_response(tool_use_response(&[(
        "t1",
        "skill_write",
        json!({"action": "create", "name": "Price list", "description": "When pricing", "body": "A = 10"}),
    )]));
    d.provider.push_response(text_response("learned"));
    say(&mut ken, &page, &ws, &id, "@writer remember: A = 10").await;
    wait_for(&d, &id, |es| replies(es) == ["learned"]).await;
    let follow_up = json_text(&d.provider.requests()[1].messages);
    assert!(!follow_up.contains("is_error\":true"), "{follow_up}");
    let ts = d.store.tenant(d.a.id);
    let skill = ts
        .skill_by_name(d.a.writer, "Price list")
        .await
        .unwrap()
        .expect("skill created");
    let revisions = ts.skill_revisions(d.a.writer, skill.id).await.unwrap();
    assert_eq!(revisions.len(), 1);
    assert_eq!(revisions[0].actor_id, A2);
    assert_eq!(revisions[0].actor_role, Some(TenantRole::Admin));
}

#[tokio::test]
async fn schedule_tools_only_in_sessions() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let dm_page = format!("{ws}/chat/dm/{WRITER}");
    let dm = thread_of(&mei.get(&dm_page).await.body);
    d.provider.push_response(text_response("no schedules here"));
    say(&mut mei, &dm_page, &ws, &dm, "every day at 9").await;
    wait_for(&d, &dm, |es| replies(es).len() == 1).await;
    let tools = json_text(&d.provider.requests()[0].tools);
    assert!(!tools.contains("schedule_propose"), "{tools}");

    let id = create_session(&mut mei, &ws, "S", WRITER).await;
    let page = format!("{ws}/chat/s/{id}");
    d.provider.push_response(text_response("sure"));
    say(&mut mei, &page, &ws, &id, "@writer every day at 9").await;
    wait_for(&d, &id, |es| replies(es).len() == 1).await;
    let tools = json_text(&d.provider.requests()[1].tools);
    assert!(tools.contains("schedule_propose"), "{tools}");
}

#[tokio::test]
async fn proposals_in_a_session() {
    let d = daemon().await;
    let ws = ws(&d);
    let cards = d.asm.proposal_cards.clone();
    let events = d.asm.scheduler.proposal_events();
    tokio::spawn(cards.run(events, std::future::pending()));
    let mut mei = d.login(A1, "Mei").await;
    let id = create_session(&mut mei, &ws, "S", WRITER).await;
    let page = format!("{ws}/chat/s/{id}");

    // A direct-message destination is refused in a session.
    d.provider.push_response(tool_use_response(&[(
        "t1",
        "schedule_propose",
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "news", "delivery": "direct_message"}),
    )]));
    d.provider.push_response(text_response("cannot"));
    say(&mut mei, &page, &ws, &id, "@writer DM me news at 9").await;
    wait_for(&d, &id, |es| replies(es).len() == 1).await;
    let follow_up = json_text(&d.provider.requests()[1].messages);
    assert!(follow_up.contains("console direct messages"), "{follow_up}");

    // "Here" is the session: the notice appears there, and so does the
    // decision made in the console.
    d.provider.push_response(tool_use_response(&[(
        "t2",
        "schedule_propose",
        json!({"kind": "create", "cron": "0 9 * * *", "prompt": "news"}),
    )]));
    d.provider.push_response(text_response("proposed"));
    say(&mut mei, &page, &ws, &id, "@writer news at 9 here").await;
    let es = wait_for(&d, &id, |es| {
        es.iter().any(|e| e.kind == ConsoleEntryKind::Proposal)
    })
    .await;
    assert!(
        es.iter()
            .any(|e| e.kind == ConsoleEntryKind::Proposal && e.text.contains("0 9 * * *")),
        "{es:?}"
    );
    let proposal = d
        .store
        .tenant(d.a.id)
        .pending_proposals(Some(d.a.writer))
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(proposal.origin.channel_kind.as_deref(), Some("console"));
    assert_eq!(proposal.origin.channel_id.as_deref(), Some(id.as_str()));
    d.asm
        .scheduler
        .service(d.a.id)
        .approve(proposal.id, A1, DecisionSource::Console)
        .await
        .unwrap();
    wait_for(&d, &id, |es| {
        es.iter()
            .any(|e| e.kind == ConsoleEntryKind::Notice && e.text.contains("approved"))
    })
    .await;
}

#[tokio::test]
async fn scheduled_results_are_delivered_to_a_session() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let id = create_session(&mut mei, &ws, "News", WRITER).await;
    let service = d.asm.scheduler.service(d.a.id);
    let writer = AgentId::new(WRITER).unwrap();
    let created = service
        .create(
            &writer,
            &Actor::Member(A1.into()),
            ScheduleDraftInput {
                cron: "0 9 * * *".into(),
                timezone: "UTC".into(),
                prompt: "news".into(),
                delivery: ScheduleDelivery::channel("console", &id),
            },
        )
        .await
        .unwrap();
    d.provider.push_response(text_response("today's news"));
    service.run_now(&writer, created.id).await.unwrap();
    let es = wait_for(&d, &id, |es| {
        es.iter().any(|e| e.kind == ConsoleEntryKind::Schedule)
    })
    .await;
    assert!(
        es.iter()
            .any(|e| e.kind == ConsoleEntryKind::Schedule && e.text.contains("today's news")),
        "{es:?}"
    );
    // The schedule's run did not become the session's mention history.
    d.provider.push_response(text_response("hi"));
    say(
        &mut mei,
        &format!("{ws}/chat/s/{id}"),
        &ws,
        &id,
        "@writer hi",
    )
    .await;
    wait_for(&d, &id, |es| replies(es).len() == 1).await;
    let last = d.provider.requests().pop().unwrap();
    assert!(!json_text(&last.messages).contains("today's news"));

    // Once the session is deleted, delivering fails and is recorded.
    d.store
        .tenant(d.a.id)
        .delete_console_session(&id)
        .await
        .unwrap();
    service.run_now(&writer, created.id).await.unwrap();
    let mut failed = false;
    for _ in 0..200 {
        let runs = d
            .store
            .tenant(d.a.id)
            .latest_runs(d.a.writer)
            .await
            .unwrap();
        if runs
            .iter()
            .any(|r| matches!(r.delivery, Some(DeliveryStatus::Failed { .. })))
        {
            failed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(failed, "no failed delivery recorded");
}

#[tokio::test]
async fn the_schedule_form_offers_sessions_of_the_agent() {
    let d = daemon().await;
    let ws = ws(&d);
    let mut mei = d.login(A1, "Mei").await;
    let id = create_session(&mut mei, &ws, "Daily", WRITER).await;
    let form = mei
        .get(&format!("{ws}/agents/{WRITER}/schedules/new"))
        .await;
    assert_eq!(form.status, StatusCode::OK, "{}", form.body);
    assert!(form.body.contains("Console: # Daily"), "{}", form.body);
    assert!(
        form.body.contains(&format!("channel:{id}")),
        "{}",
        form.body
    );
    // Not offered to another agent.
    let other = mei
        .get(&format!("{ws}/agents/{}/schedules/new", d.a.unique_slug))
        .await;
    assert!(!other.body.contains("Console: # Daily"), "{}", other.body);
}
