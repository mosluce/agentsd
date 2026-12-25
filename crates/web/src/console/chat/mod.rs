//! The Chat page (console-webchat): members' direct messages with each
//! agent and shared sessions bound to one agent.
//!
//! The page writes members' messages to the transcript itself
//! (`console_entries`), publishes them on the [`ChatHub`] and hands those
//! that trigger a run to the runtime through [`ConsoleChat::dispatch`]
//! (D4). Replies, notices, statuses and progress come back through the
//! console channel adapter and reach the browser as server-sent events
//! ([`sse`]). Without the runtime (`ConsoleDeps::chat` is `None`) there is
//! no Chat page.

mod markdown;
mod sse;

use std::sync::Arc;

use agents_channel_console::{ChatEvent, ChatHub, mentions};
use agents_core::channel::{Author, ConversationRef, InboundMessage, InboundRoute, MessageRef};
use agents_core::{AgentKey, TenantId};
use agents_store::{
    AgentRecord, ConsoleEntry, ConsoleEntryKind, ConsoleEntryStatus, ConsoleThread,
    ConsoleThreadKind, MAX_CONSOLE_SESSION_NAME_CHARS, NewConsoleEntry, StoreError,
};
use askama::Template;
use async_trait::async_trait;
use axum::Router;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use tokio::sync::watch;

use super::App;
use super::i18n::{Message, Tr};
use super::view::{self, Flash, FormErrors, Shell, render};
use super::workspace::Ws;

/// Transcript entries shown when a conversation is opened (older ones are
/// not shown in this version).
pub const PAGE_ENTRIES: u32 = 200;

/// Written to a conversation when a message arrives while the platform is
/// shutting down (it was not run; console-webchat D4).
pub const SHUTTING_DOWN_NOTICE: &str = "The platform is restarting, so this message was not handled. Please send it again in a moment.";

/// What the Chat page needs from the runtime (implemented by `agentsd`).
#[async_trait]
pub trait ConsoleChat: Send + Sync {
    /// Live updates of threads, shared with the console channel adapter.
    fn hub(&self) -> Arc<ChatHub>;
    /// Whether new messages are handled (false once shutdown began).
    fn accepting(&self) -> bool;
    /// Hands `msg` of `tenant` to the tenant's chat handler. Called
    /// synchronously so messages keep their order.
    fn dispatch(&self, tenant: TenantId, msg: InboundMessage);
    /// Starts a new, empty conversation in place of the direct message
    /// `conversation`, after the run in progress there.
    async fn reset_direct(
        &self,
        tenant: TenantId,
        conversation: ConversationRef,
    ) -> Result<(), String>;
    /// Becomes `true` when the platform shuts down: live streams end.
    fn shutdown(&self) -> watch::Receiver<bool>;
    /// Longest accepted message, in characters (`[limits]
    /// console_message_max_chars`).
    fn max_message_chars(&self) -> usize;
}

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/console/w/{ws}/chat", get(home))
        .route("/console/w/{ws}/chat/dm/{agent}", get(open_dm))
        .route(
            "/console/w/{ws}/chat/dm/{agent}/new",
            post(new_dm_conversation),
        )
        .route("/console/w/{ws}/chat/s/{id}", get(open_session))
        .route("/console/w/{ws}/chat/s/{id}/rename", post(rename_session))
        .route(
            "/console/w/{ws}/chat/s/{id}/delete",
            get(delete_page).post(delete_session),
        )
        .route("/console/w/{ws}/chat/sessions/new", get(new_session_form))
        .route("/console/w/{ws}/chat/sessions", post(create_session))
        .route("/console/w/{ws}/chat/t/{thread}/messages", post(send))
        .route("/console/w/{ws}/chat/t/{thread}/events", get(sse::events))
}

fn chat(ws: &Ws) -> Option<Arc<dyn ConsoleChat>> {
    ws.app.deps.chat.clone()
}

// ----- views --------------------------------------------------------

/// An entry of the agent list.
pub struct AgentItem {
    pub slug: String,
    pub name: String,
    pub href: String,
    pub current: bool,
}

/// An entry of the session list.
pub struct SessionItem {
    pub name: String,
    pub agent_slug: String,
    pub href: String,
    pub current: bool,
}

/// One transcript entry, ready to show (also sent as an SSE event).
#[derive(Debug, Clone)]
pub struct EntryView {
    pub seq: i64,
    /// CSS modifier: `human`, `reply`, `notice`, `schedule`, `proposal`,
    /// `divider`.
    pub kind: &'static str,
    /// Who or what wrote it (member name, agent id, "Notice", …).
    pub label: String,
    /// Written by the signed-in member.
    pub own: bool,
    /// A session message that did not mention the agent.
    pub quiet: bool,
    pub time_iso: String,
    pub time_short: String,
    /// Safe HTML of the text.
    pub html: String,
    /// Rendered as Markdown (agent and platform texts).
    pub markdown: bool,
    /// `working`, `done` or `failed` and its label.
    pub status: Option<(&'static str, String)>,
}

/// One entry as an HTML fragment (the page and SSE use the same markup).
#[derive(Template)]
#[template(path = "console/chat_entry.html")]
pub struct EntryFragment<'a> {
    pub e: &'a EntryView,
}

pub fn status_key(s: ConsoleEntryStatus) -> &'static str {
    s.as_str()
}

pub fn status_label(tr: Tr, s: ConsoleEntryStatus) -> String {
    tr.t(match s {
        ConsoleEntryStatus::Working => "chat-status-working",
        ConsoleEntryStatus::Done => "chat-status-done",
        ConsoleEntryStatus::Failed => "chat-status-failed",
    })
}

/// The view of `e` for member `me` in a thread of agent `agent_slug`.
pub fn entry_view(tr: Tr, e: &ConsoleEntry, me: &str, agent_slug: &str) -> EntryView {
    let (kind, label, markdown) = match e.kind {
        ConsoleEntryKind::Human => (
            "human",
            e.author_name
                .clone()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| tr.t("chat-unknown-member")),
            false,
        ),
        ConsoleEntryKind::Reply => ("reply", agent_slug.to_owned(), true),
        ConsoleEntryKind::Notice => ("notice", tr.t("chat-label-notice"), true),
        ConsoleEntryKind::Schedule => ("schedule", tr.t("chat-label-schedule"), true),
        ConsoleEntryKind::Proposal => ("proposal", tr.t("chat-label-proposal"), true),
        ConsoleEntryKind::Divider => ("divider", tr.t("chat-divider-new"), false),
    };
    EntryView {
        seq: e.seq,
        kind,
        label,
        own: e.kind == ConsoleEntryKind::Human && e.author_person.as_deref() == Some(me),
        quiet: e.kind == ConsoleEntryKind::Human
            && !e.triggered
            && e.thread_id
                .starts_with(agents_store::CONSOLE_SESSION_PREFIX),
        time_iso: e.created_at.to_rfc3339(),
        time_short: e.created_at.format("%H:%M").to_string(),
        html: if markdown {
            markdown::render(&e.text)
        } else {
            markdown::escape(&e.text)
        },
        markdown,
        status: e.status.map(|s| (status_key(s), status_label(tr, s))),
    }
}

/// The open conversation.
pub struct ThreadView {
    pub id: String,
    pub is_dm: bool,
    pub title: String,
    pub agent_slug: String,
    pub agent_name: String,
    pub agent_disabled: bool,
    pub can_delete: bool,
    pub entries: Vec<EntryView>,
    pub last_seq: i64,
    pub progress: Option<String>,
    pub back_href: String,
    pub post_url: String,
    pub events_url: String,
    pub new_url: String,
    pub rename_url: String,
    pub delete_url: String,
    pub placeholder: String,
}

#[derive(Template)]
#[template(path = "console/chat.html")]
pub struct ChatPage {
    pub shell: Shell,
    pub ws_url: String,
    pub agents: Vec<AgentItem>,
    pub sessions: Vec<SessionItem>,
    pub current: Option<ThreadView>,
    pub max_chars: usize,
    pub errors: FormErrors,
    pub rename_value: String,
}

impl ChatPage {
    pub fn entry_html(&self, e: &EntryView) -> String {
        EntryFragment { e }.render().unwrap_or_default()
    }
}

/// The URL path of a thread's page.
fn thread_href(ws: &Ws, thread: &ConsoleThread) -> String {
    match thread.kind {
        ConsoleThreadKind::Dm => ws.url(&format!("/chat/dm/{}", thread.agent_slug)),
        ConsoleThreadKind::Session => ws.url(&format!("/chat/s/{}", thread.id)),
    }
}

async fn enabled_agents(ws: &Ws) -> Result<Vec<AgentRecord>, StoreError> {
    let mut agents: Vec<AgentRecord> = ws
        .store()
        .list_agents()
        .await?
        .into_iter()
        .filter(|a| !a.definition.disabled)
        .collect();
    agents.sort_by(|a, b| {
        a.definition
            .name
            .to_lowercase()
            .cmp(&b.definition.name.to_lowercase())
            .then_with(|| a.slug().as_str().cmp(b.slug().as_str()))
    });
    Ok(agents)
}

/// Whether the signed-in member may see `thread`: every session, and only
/// their own direct messages.
fn may_see(ws: &Ws, thread: &ConsoleThread) -> bool {
    match thread.kind {
        ConsoleThreadKind::Session => true,
        ConsoleThreadKind::Dm => thread.person_id.as_deref() == Some(ws.session.user_id.as_str()),
    }
}

fn can_delete(ws: &Ws, thread: &ConsoleThread) -> bool {
    thread.kind == ConsoleThreadKind::Session
        && (ws.is_owner() || thread.created_by == ws.session.user_id)
}

/// A thread of this workspace the member may see.
pub(crate) async fn visible_thread(ws: &Ws, id: &str) -> Result<Option<ConsoleThread>, StoreError> {
    Ok(ws
        .store()
        .console_thread(id)
        .await?
        .filter(|t| may_see(ws, t)))
}

async fn page(
    ws: &Ws,
    current: Option<&ConsoleThread>,
    status: StatusCode,
    errors: FormErrors,
) -> Response {
    let Some(chat) = chat(ws) else {
        return ws.not_found().await;
    };
    let tr = ws.tr();
    let st = match ws.status().await {
        Ok(st) => st,
        Err(e) => return ws.internal_error(&e).await,
    };
    let agents = match enabled_agents(ws).await {
        Ok(a) => a,
        Err(e) => return ws.internal_error(&e).await,
    };
    let sessions = match ws.store().console_sessions().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let current_dm_agent = current
        .filter(|t| t.kind == ConsoleThreadKind::Dm)
        .map(|t| t.agent_key);
    let current_id = current.map(|t| t.id.as_str());
    let agents = agents
        .iter()
        .map(|a| AgentItem {
            slug: a.slug().to_string(),
            name: a.definition.name.clone(),
            href: ws.url(&format!("/chat/dm/{}", a.slug())),
            current: current_dm_agent == Some(a.key),
        })
        .collect();
    let session_items = sessions
        .iter()
        .map(|s| SessionItem {
            name: s.name.clone().unwrap_or_default(),
            agent_slug: s.agent_slug.to_string(),
            href: thread_href(ws, s),
            current: current_id == Some(s.id.as_str()),
        })
        .collect();
    let current_view = match current {
        Some(t) => {
            let entries = match ws.store().console_entries_tail(&t.id, PAGE_ENTRIES).await {
                Ok(e) => e,
                Err(e) => return ws.internal_error(&e).await,
            };
            let slug = t.agent_slug.to_string();
            let views: Vec<EntryView> = entries
                .iter()
                .map(|e| entry_view(tr, e, &ws.session.user_id, &slug))
                .collect();
            let is_dm = t.kind == ConsoleThreadKind::Dm;
            Some(ThreadView {
                id: t.id.clone(),
                is_dm,
                title: if is_dm {
                    t.agent_name.clone()
                } else {
                    t.name.clone().unwrap_or_default()
                },
                agent_slug: slug.clone(),
                agent_name: t.agent_name.clone(),
                agent_disabled: t.agent_disabled,
                can_delete: can_delete(ws, t),
                last_seq: entries.last().map_or(0, |e| e.seq),
                entries: views,
                progress: chat.hub().progress(ws.tenant.id, &t.id),
                back_href: ws.url("/chat"),
                post_url: ws.url(&format!("/chat/t/{}/messages", t.id)),
                events_url: ws.url(&format!("/chat/t/{}/events", t.id)),
                new_url: ws.url(&format!("/chat/dm/{slug}/new")),
                rename_url: ws.url(&format!("/chat/s/{}/rename", t.id)),
                delete_url: ws.url(&format!("/chat/s/{}/delete", t.id)),
                placeholder: if is_dm {
                    tr.t1("chat-placeholder-dm", "agent", &t.agent_name)
                } else {
                    tr.t1("chat-placeholder-session", "agent", &slug)
                },
            })
        }
        None => None,
    };
    let rename_value = current.and_then(|t| t.name.clone()).unwrap_or_default();
    let shell = ws.shell("chat", &st).await;
    render(
        status,
        &ChatPage {
            shell,
            ws_url: ws.url(""),
            agents,
            sessions: session_items,
            current: current_view,
            max_chars: chat.max_message_chars(),
            errors,
            rename_value,
        },
    )
}

// ----- pages ----------------------------------------------------------

/// `GET /console/w/{ws}/chat`: the lists, no conversation open.
pub(crate) async fn home(ws: Ws) -> Response {
    page(&ws, None, StatusCode::OK, FormErrors::default()).await
}

/// `GET /console/w/{ws}/chat/dm/{agent}`: the member's direct message with
/// the agent (created on first use).
pub(crate) async fn open_dm(ws: Ws, Path((_, agent)): Path<(String, String)>) -> Response {
    if chat(&ws).is_none() {
        return ws.not_found().await;
    }
    match dm_thread(&ws, &agent).await {
        Ok(Some(t)) => page(&ws, Some(&t), StatusCode::OK, FormErrors::default()).await,
        Ok(None) => ws.not_found().await,
        Err(e) => ws.internal_error(&e).await,
    }
}

/// The member's DM with the agent whose id is `slug`.
async fn dm_thread(ws: &Ws, slug: &str) -> Result<Option<ConsoleThread>, StoreError> {
    let Some(agent) = ws
        .store()
        .list_agents()
        .await?
        .into_iter()
        .find(|a| a.slug().as_str() == slug)
    else {
        return Ok(None);
    };
    match ws.store().console_dm(&ws.session.user_id, agent.key).await {
        Ok(t) => Ok(Some(t)),
        Err(StoreError::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `GET /console/w/{ws}/chat/s/{id}`: a shared session.
pub(crate) async fn open_session(ws: Ws, Path((_, id)): Path<(String, String)>) -> Response {
    if chat(&ws).is_none() {
        return ws.not_found().await;
    }
    match visible_thread(&ws, &id).await {
        Ok(Some(t)) if t.kind == ConsoleThreadKind::Session => {
            page(&ws, Some(&t), StatusCode::OK, FormErrors::default()).await
        }
        Ok(_) => ws.not_found().await,
        Err(e) => ws.internal_error(&e).await,
    }
}

// ----- sending --------------------------------------------------------

#[derive(Debug, Deserialize)]
pub(crate) struct SendForm {
    #[serde(default)]
    text: String,
    /// Set by the page's script: answer with JSON instead of a redirect.
    #[serde(default)]
    js: Option<String>,
}

fn json_error(status: StatusCode, text: String) -> Response {
    (status, axum::Json(serde_json::json!({ "error": text }))).into_response()
}

/// `POST /console/w/{ws}/chat/t/{thread}/messages`: a member's message.
pub(crate) async fn send(
    ws: Ws,
    Path((_, id)): Path<(String, String)>,
    axum::Form(form): axum::Form<SendForm>,
) -> Response {
    let Some(chat) = chat(&ws) else {
        return ws.not_found().await;
    };
    let thread = match visible_thread(&ws, &id).await {
        Ok(Some(t)) => t,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let js = form.js.is_some();
    let back = thread_href(&ws, &thread);
    let text = form.text.trim_end().to_owned();
    let max = chat.max_message_chars();
    let problem = if text.trim().is_empty() {
        Some(Message::new("chat-error-empty"))
    } else if text.chars().count() > max {
        Some(Message::new("chat-error-too-long").text("max", max))
    } else {
        None
    };
    if let Some(m) = problem {
        if js {
            return json_error(StatusCode::UNPROCESSABLE_ENTITY, ws.tr().msg(&m));
        }
        return ws_redirect(&ws, &back, Flash::danger(m)).await;
    }
    let me = ws.session.user_id.clone();
    let name = ws.app.person_name(&me).await.unwrap_or_else(|| me.clone());
    let triggered = match thread.kind {
        ConsoleThreadKind::Dm => true,
        ConsoleThreadKind::Session => mentions(&text, thread.agent_slug.as_str()),
    };
    let entry = NewConsoleEntry {
        kind: ConsoleEntryKind::Human,
        author_person: Some(me.clone()),
        author_name: Some(name.clone()),
        text: text.clone(),
        triggered,
        status: None,
    };
    let written = match ws.store().append_console_entry(&thread.id, &entry).await {
        Ok(e) => e,
        Err(StoreError::NotFound(_)) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let hub = chat.hub();
    let tenant = ws.tenant.id;
    hub.publish(tenant, &thread.id, ChatEvent::Entry(written.clone()));
    if triggered {
        if chat.accepting() {
            chat.dispatch(tenant, inbound(&thread, &written, me, name, text));
        } else {
            let notice = NewConsoleEntry::system(ConsoleEntryKind::Notice, SHUTTING_DOWN_NOTICE);
            match ws.store().append_console_entry(&thread.id, &notice).await {
                Ok(n) => hub.publish(tenant, &thread.id, ChatEvent::Entry(n)),
                Err(e) => {
                    tracing::warn!(%tenant, error = %e, "console: cannot write the shutdown notice")
                }
            }
        }
    }
    if js {
        return (
            StatusCode::ACCEPTED,
            axum::Json(serde_json::json!({ "seq": written.seq })),
        )
            .into_response();
    }
    Redirect::to(&back).into_response()
}

/// The inbound message of entry `e` in `thread`.
fn inbound(
    thread: &ConsoleThread,
    e: &ConsoleEntry,
    author: String,
    name: String,
    text: String,
) -> InboundMessage {
    let (route, channel_key) = match thread.kind {
        ConsoleThreadKind::Dm => (InboundRoute::ConsoleDirect, thread.agent_key.to_string()),
        ConsoleThreadKind::Session => (InboundRoute::Bound, thread.id.clone()),
    };
    InboundMessage {
        conversation: ConversationRef {
            channel_kind: agents_channel_console::KIND.to_owned(),
            channel_key,
            conversation_key: thread.id.clone(),
        },
        route,
        message_id: e.seq.to_string(),
        source: MessageRef {
            channel_kind: agents_channel_console::KIND.to_owned(),
            channel_key: thread.id.clone(),
            message_id: e.seq.to_string(),
        },
        author: Author {
            id: author,
            display_name: name,
        },
        text,
        attachments: vec![],
    }
}

async fn ws_redirect(ws: &Ws, path: &str, flash: Flash) -> Response {
    view::set_flash(&ws.app, &ws.session, &flash).await;
    Redirect::to(path).into_response()
}

/// `POST /console/w/{ws}/chat/dm/{agent}/new`: a new direct-message
/// conversation (after the run in progress).
pub(crate) async fn new_dm_conversation(
    ws: Ws,
    Path((_, agent)): Path<(String, String)>,
) -> Response {
    let Some(chat) = chat(&ws) else {
        return ws.not_found().await;
    };
    let thread = match dm_thread(&ws, &agent).await {
        Ok(Some(t)) => t,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let back = thread_href(&ws, &thread);
    let conversation = ConversationRef {
        channel_kind: agents_channel_console::KIND.to_owned(),
        channel_key: thread.agent_key.to_string(),
        conversation_key: thread.id.clone(),
    };
    if let Err(e) = chat.reset_direct(ws.tenant.id, conversation).await {
        tracing::warn!(tenant = %ws.tenant.id, error = %e, "console: cannot start a new conversation");
        return ws_redirect(
            &ws,
            &back,
            Flash::danger(Message::new("chat-error-new-failed")),
        )
        .await;
    }
    let divider = NewConsoleEntry::system(ConsoleEntryKind::Divider, "");
    match ws.store().append_console_entry(&thread.id, &divider).await {
        Ok(d) => chat
            .hub()
            .publish(ws.tenant.id, &thread.id, ChatEvent::Entry(d)),
        Err(e) => return ws.internal_error(&e).await,
    }
    ws_redirect(&ws, &back, Flash::success(Message::new("chat-flash-new"))).await
}

// ----- sessions -------------------------------------------------------

#[derive(Template)]
#[template(path = "console/chat_session_new.html")]
pub struct NewSessionPage {
    pub shell: Shell,
    pub ws_url: String,
    pub agents: Vec<(String, String)>,
    pub errors: FormErrors,
    pub name_value: String,
    pub agent_value: String,
    pub max_name: usize,
}

async fn new_session_view(
    ws: &Ws,
    status: StatusCode,
    errors: FormErrors,
    name_value: String,
    agent_value: String,
) -> Response {
    if chat(ws).is_none() {
        return ws.not_found().await;
    }
    let st = match ws.status().await {
        Ok(st) => st,
        Err(e) => return ws.internal_error(&e).await,
    };
    let agents = match enabled_agents(ws).await {
        Ok(a) => a
            .iter()
            .map(|a| (a.slug().to_string(), a.definition.name.clone()))
            .collect(),
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("chat", &st).await;
    render(
        status,
        &NewSessionPage {
            shell,
            ws_url: ws.url(""),
            agents,
            errors,
            name_value,
            agent_value,
            max_name: MAX_CONSOLE_SESSION_NAME_CHARS,
        },
    )
}

/// `GET /console/w/{ws}/chat/sessions/new`.
pub(crate) async fn new_session_form(ws: Ws) -> Response {
    new_session_view(
        &ws,
        StatusCode::OK,
        FormErrors::default(),
        String::new(),
        String::new(),
    )
    .await
}

#[derive(Debug, Deserialize)]
pub(crate) struct SessionForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    agent: String,
}

/// A valid session name, or the error.
fn session_name(raw: &str) -> Result<String, Message> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(Message::new("chat-error-name-empty"));
    }
    if name.chars().count() > MAX_CONSOLE_SESSION_NAME_CHARS {
        return Err(
            Message::new("chat-error-name-too-long").text("max", MAX_CONSOLE_SESSION_NAME_CHARS)
        );
    }
    Ok(name.to_owned())
}

/// `POST /console/w/{ws}/chat/sessions`: creates a session.
pub(crate) async fn create_session(ws: Ws, axum::Form(form): axum::Form<SessionForm>) -> Response {
    if chat(&ws).is_none() {
        return ws.not_found().await;
    }
    let mut errors = FormErrors::default();
    let name = match session_name(&form.name) {
        Ok(n) => Some(n),
        Err(m) => {
            errors.add("name", m);
            None
        }
    };
    let agents = match enabled_agents(&ws).await {
        Ok(a) => a,
        Err(e) => return ws.internal_error(&e).await,
    };
    let agent: Option<AgentKey> = agents
        .iter()
        .find(|a| a.slug().as_str() == form.agent)
        .map(|a| a.key);
    if agent.is_none() {
        errors.add("agent", Message::new("chat-error-agent"));
    }
    let (Some(name), Some(agent)) = (name, agent) else {
        return new_session_view(
            &ws,
            StatusCode::UNPROCESSABLE_ENTITY,
            errors,
            form.name,
            form.agent,
        )
        .await;
    };
    match ws
        .store()
        .create_console_session(agent, &name, &ws.session.user_id)
        .await
    {
        Ok(t) => {
            tracing::info!(tenant = %ws.tenant.id, session = %t.id, "console session created");
            let href = thread_href(&ws, &t);
            ws_redirect(
                &ws,
                &href,
                Flash::success(Message::new("chat-flash-created").text("name", &name)),
            )
            .await
        }
        Err(StoreError::NotFound(_)) => {
            errors.add("agent", Message::new("chat-error-agent"));
            new_session_view(
                &ws,
                StatusCode::UNPROCESSABLE_ENTITY,
                errors,
                form.name,
                form.agent,
            )
            .await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct RenameForm {
    #[serde(default)]
    name: String,
    /// A session's agent cannot change; a request trying to is refused.
    #[serde(default)]
    agent: Option<String>,
}

/// `POST /console/w/{ws}/chat/s/{id}/rename`: renames a session (any
/// member).
pub(crate) async fn rename_session(
    ws: Ws,
    Path((_, id)): Path<(String, String)>,
    axum::Form(form): axum::Form<RenameForm>,
) -> Response {
    if chat(&ws).is_none() {
        return ws.not_found().await;
    }
    let thread = match visible_thread(&ws, &id).await {
        Ok(Some(t)) if t.kind == ConsoleThreadKind::Session => t,
        Ok(_) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let back = thread_href(&ws, &thread);
    if form
        .agent
        .as_deref()
        .is_some_and(|a| a != thread.agent_slug.as_str())
    {
        return ws_redirect(
            &ws,
            &back,
            Flash::danger(Message::new("chat-error-agent-fixed")),
        )
        .await;
    }
    let name = match session_name(&form.name) {
        Ok(n) => n,
        Err(m) => {
            let mut errors = FormErrors::default();
            errors.add("rename-name", m);
            return page(&ws, Some(&thread), StatusCode::UNPROCESSABLE_ENTITY, errors).await;
        }
    };
    match ws.store().rename_console_session(&thread.id, &name).await {
        Ok(true) => {
            ws_redirect(
                &ws,
                &back,
                Flash::success(Message::new("chat-flash-renamed").text("name", &name)),
            )
            .await
        }
        Ok(false) => ws.not_found().await,
        Err(e) => ws.internal_error(&e).await,
    }
}

#[derive(Template)]
#[template(path = "console/chat_session_delete.html")]
pub struct DeleteSessionPage {
    pub shell: Shell,
    pub name: String,
    pub agent_slug: String,
    pub action: String,
    pub cancel: String,
    pub errors: FormErrors,
}

async fn session_for_delete(ws: &Ws, id: &str) -> Result<Option<ConsoleThread>, StoreError> {
    Ok(visible_thread(ws, id)
        .await?
        .filter(|t| t.kind == ConsoleThreadKind::Session))
}

async fn delete_view(
    ws: &Ws,
    t: &ConsoleThread,
    status: StatusCode,
    errors: FormErrors,
) -> Response {
    let st = match ws.status().await {
        Ok(st) => st,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("chat", &st).await;
    render(
        status,
        &DeleteSessionPage {
            shell,
            name: t.name.clone().unwrap_or_default(),
            agent_slug: t.agent_slug.to_string(),
            action: ws.url(&format!("/chat/s/{}/delete", t.id)),
            cancel: thread_href(ws, t),
            errors,
        },
    )
}

/// `GET /console/w/{ws}/chat/s/{id}/delete`: confirmation.
pub(crate) async fn delete_page(ws: Ws, Path((_, id)): Path<(String, String)>) -> Response {
    if chat(&ws).is_none() {
        return ws.not_found().await;
    }
    let t = match session_for_delete(&ws, &id).await {
        Ok(Some(t)) => t,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let mut errors = FormErrors::default();
    let status = if can_delete(&ws, &t) {
        StatusCode::OK
    } else {
        errors.add("delete", Message::new("chat-error-delete-not-allowed"));
        StatusCode::FORBIDDEN
    };
    delete_view(&ws, &t, status, errors).await
}

/// `POST /console/w/{ws}/chat/s/{id}/delete`: only the creator or an owner.
pub(crate) async fn delete_session(ws: Ws, Path((_, id)): Path<(String, String)>) -> Response {
    if chat(&ws).is_none() {
        return ws.not_found().await;
    }
    let t = match session_for_delete(&ws, &id).await {
        Ok(Some(t)) => t,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    if !can_delete(&ws, &t) {
        let mut errors = FormErrors::default();
        errors.add("delete", Message::new("chat-error-delete-not-allowed"));
        return delete_view(&ws, &t, StatusCode::FORBIDDEN, errors).await;
    }
    match ws.store().delete_console_session(&t.id).await {
        Ok(_) => {
            tracing::info!(tenant = %ws.tenant.id, session = %t.id, "console session deleted");
            let name = t.name.unwrap_or_default();
            ws_redirect(
                &ws,
                &ws.url("/chat"),
                Flash::success(Message::new("chat-flash-deleted").text("name", name)),
            )
            .await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}
