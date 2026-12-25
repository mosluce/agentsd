//! An agent's skills and their history (agent-skills; skill-direct-apply
//! D7).
//!
//! The agent page's skills tab (`GET /console/w/{ws}/agents/{agent}/skills`)
//! lists the agent's skills with their content, each with a link to its
//! timeline, followed by the agent's change feed: every revision of every
//! skill (deleted ones included), newest first, filtered by `actor` and `via`
//! GET parameters and paged by 50 (`page`), so no JavaScript is needed.
//!
//! A skill's timeline (`GET …/skills/{skill}/history`) lists its revisions
//! and compares two of them (`?from=&to=`, by default the newest one and the
//! one before it) with the server-side line diff below; it also opens for a
//! deleted skill. Any non-`delete` revision can be restored
//! (`POST …/skills/{skill}/revisions/{rev}/restore`), which brings a deleted
//! skill back under its original id.
//!
//! Every member (owner or admin) may add, change, delete and restore skills
//! (skill-direct-apply D7). Each change is written by the store together
//! with a revision whose actor is the signed-in member with `via = console`
//! (D2), and to the security log (names only, never a description or body;
//! D9). Skills and revisions of other agents or workspaces are the shared
//! 404 page.

use agents_core::TenantRole;
use agents_store::{
    MAX_SKILL_BODY_CHARS, MAX_SKILL_DESCRIPTION_CHARS, MAX_SKILL_NAME_CHARS, MAX_SKILLS_PER_AGENT,
    NewSecurityEvent, SKILL_REVISIONS_PAGE_SIZE, SecurityEventKind, Skill, SkillChangeActor,
    SkillChangeVia, SkillChatSource, SkillDraft, SkillError, SkillId, SkillRevision,
    SkillRevisionAction, SkillRevisionFilter, SkillRevisionId, StoreError,
};
use askama::Template;
use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;

use super::Message;
use super::Tr;
use super::agents::{AgentHead, AgentTab, agent_head, find, record};
use super::line::LINE_CHANNEL_KIND;
use super::schedules::{Names, utc_time};
use super::view::{Flash, FormErrors, Shell, render};
use super::workspace::Ws;

/// Largest line-diff table computed; bigger bodies are shown as fully
/// replaced.
const DIFF_MAX_CELLS: usize = 1_000_000;
/// LINE "conversation" of 1:1 chats (the channel id of a LINE direct chat).
const LINE_DM: &str = "dm";

/// The skills tab of agent `slug`.
fn tab_path(slug: &str) -> String {
    format!("/agents/{slug}/skills")
}

/// The timeline of skill `id` of agent `slug`.
fn history_path(slug: &str, id: SkillId) -> String {
    format!("/agents/{slug}/skills/{id}/history")
}

// ----- line diff -------------------------------------------------------------

/// One line of a diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    /// `add`, `del` or `same`.
    pub class: &'static str,
    pub text: String,
}

impl DiffLine {
    fn new(class: &'static str, text: &str) -> Self {
        Self {
            class,
            text: text.to_owned(),
        }
    }
}

/// Line diff of `before` → `after` from their longest common subsequence.
/// Removed lines come before added ones at each change.
pub fn line_diff(before: &str, after: &str) -> Vec<DiffLine> {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    let (n, m) = (a.len(), b.len());
    if n.saturating_mul(m) > DIFF_MAX_CELLS {
        return a
            .iter()
            .map(|l| DiffLine::new("del", l))
            .chain(b.iter().map(|l| DiffLine::new("add", l)))
            .collect();
    }
    // lcs[i][j]: LCS length of a[i..] and b[j..].
    let w = m + 1;
    let mut lcs = vec![0u32; (n + 1) * w];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * w + j] = if a[i] == b[j] {
                lcs[(i + 1) * w + j + 1] + 1
            } else {
                lcs[(i + 1) * w + j].max(lcs[i * w + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::with_capacity(n.max(m));
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            out.push(DiffLine::new("same", a[i]));
            i += 1;
            j += 1;
        } else if i < n && (j == m || lcs[(i + 1) * w + j] >= lcs[i * w + j + 1]) {
            out.push(DiffLine::new("del", a[i]));
            i += 1;
        } else {
            out.push(DiffLine::new("add", b[j]));
            j += 1;
        }
    }
    out
}

// ----- texts -----------------------------------------------------------------

/// The console text of a revision's source type.
pub(crate) fn via_key(via: SkillChangeVia) -> &'static str {
    match via {
        SkillChangeVia::Chat => "skills-via-chat",
        SkillChangeVia::Console => "skills-via-console",
        SkillChangeVia::Migration => "skills-via-migration",
    }
}

/// The name of a chat channel kind (`discord`, `line`); product names are
/// not translated.
pub(crate) fn channel_label(kind: &str) -> String {
    match kind {
        "discord" => "Discord".to_owned(),
        LINE_CHANNEL_KIND => "LINE".to_owned(),
        agents_store::CONSOLE_CHANNEL_KIND => "Console".to_owned(),
        other => other.to_owned(),
    }
}

fn action_key(action: SkillRevisionAction) -> &'static str {
    match action {
        SkillRevisionAction::Create => "skills-action-create",
        SkillRevisionAction::Update => "skills-action-update",
        SkillRevisionAction::Delete => "skills-action-delete",
        SkillRevisionAction::Restore => "skills-action-restore",
        SkillRevisionAction::Baseline => "skills-action-baseline",
    }
}

fn action_tone(action: SkillRevisionAction) -> &'static str {
    match action {
        SkillRevisionAction::Create => "success",
        SkillRevisionAction::Update => "info",
        SkillRevisionAction::Delete => "danger",
        SkillRevisionAction::Restore => "warning",
        SkillRevisionAction::Baseline => "neutral",
    }
}

fn role_key(role: TenantRole) -> &'static str {
    match role {
        TenantRole::Owner => "members-role-owner",
        TenantRole::Admin => "members-role-admin",
    }
}

/// The form field (`name`, `description`, `body`) and message of a
/// validation error; `None` for "not found" errors (a 404).
fn field_error(e: SkillError) -> Option<(&'static str, Message)> {
    let max = |key: &str, n: usize| Message::new(key).num("max", n as i64);
    Some(match e {
        SkillError::NameEmpty => ("name", Message::new("skills-error-name-empty")),
        SkillError::NameTooLong => (
            "name",
            max("skills-error-name-too-long", MAX_SKILL_NAME_CHARS),
        ),
        SkillError::NameHasNewline => ("name", Message::new("skills-error-name-newline")),
        SkillError::DuplicateName => ("name", Message::new("skills-error-duplicate-name")),
        SkillError::TooManySkills => (
            "name",
            max(
                "skills-error-too-many-skills",
                MAX_SKILLS_PER_AGENT as usize,
            ),
        ),
        SkillError::DescriptionEmpty => (
            "description",
            Message::new("skills-error-description-empty"),
        ),
        SkillError::DescriptionTooLong => (
            "description",
            max(
                "skills-error-description-too-long",
                MAX_SKILL_DESCRIPTION_CHARS,
            ),
        ),
        SkillError::DescriptionHasNewline => (
            "description",
            Message::new("skills-error-description-newline"),
        ),
        SkillError::BodyEmpty => ("body", Message::new("skills-error-body-empty")),
        SkillError::BodyTooLong => (
            "body",
            max("skills-error-body-too-long", MAX_SKILL_BODY_CHARS),
        ),
        SkillError::RestoreOfDelete => ("name", Message::new("skills-restore-error-delete")),
        SkillError::NotFound | SkillError::RevisionNotFound => return None,
    })
}

/// Where a chat change was made, as the console shows it.
fn origin_text(c: &SkillChatSource, names: &Names, tr: Tr) -> String {
    match (c.channel_kind.as_str(), c.channel_id.as_deref()) {
        (LINE_CHANNEL_KIND, Some(LINE_DM)) => tr.t("skills-origin-line-dm"),
        (LINE_CHANNEL_KIND, Some(group)) => {
            tr.t1("skills-origin-line-group", "name", names.line_group(group))
        }
        (agents_store::CONSOLE_CHANNEL_KIND, Some(channel)) => {
            // A session's channel is its id; a direct message's channel is
            // the agent's key.
            if channel.starts_with(agents_store::CONSOLE_SESSION_PREFIX) {
                tr.t1(
                    "skills-origin-console-session",
                    "name",
                    names.channel(agents_store::CONSOLE_CHANNEL_KIND, channel),
                )
            } else {
                tr.t("skills-origin-console-dm")
            }
        }
        (_, Some(channel)) => match c.thread_id.as_deref() {
            Some(thread) => tr.t2(
                "skills-origin-discord-thread",
                "channel",
                channel,
                "thread",
                thread,
            ),
            None => tr.t1("skills-origin-discord", "channel", channel),
        },
        (_, None) => tr.t("skills-origin-unknown"),
    }
}

/// Who made a revision: the name it was stored with (the chat display
/// name), else the console user's name, else the id; with the role then.
fn actor_text(r: &SkillRevision, names: &Names, tr: Tr) -> String {
    let name = r
        .actor_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| names.get(&r.actor_id));
    match r.actor_role {
        Some(role) => tr.t2("skills-actor", "name", name, "role", tr.t(role_key(role))),
        // A chat change without a role: a group member who is not a
        // workspace member (line-group-skill-edit-mode D3). Backfilled
        // rows of unknown actors have no chat source and stay plain.
        None if r.chat.is_some() => tr.t1("skills-actor-guest", "name", name),
        None => name,
    }
}

// ----- views -----------------------------------------------------------------

/// Submitted (or prefilled) values of a skill form, kept as typed.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct SkillValues {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    body: String,
}

impl SkillValues {
    fn from_draft(d: &SkillDraft) -> Self {
        Self {
            name: d.name.clone(),
            description: d.description.clone(),
            body: d.body.clone(),
        }
    }

    /// The draft, with the browser's CRLF line breaks made LF.
    fn draft(&self) -> SkillDraft {
        SkillDraft::new(
            self.name.clone(),
            self.description.replace("\r\n", "\n"),
            self.body.replace("\r\n", "\n"),
        )
    }
}

/// One skill form (new, edit). Field ids are `{prefix}-name`,
/// `{prefix}-description` and `{prefix}-body`.
pub struct SkillForm {
    pub action: String,
    pub prefix: String,
    pub name: String,
    pub description: String,
    pub body: String,
    pub name_error: Option<Message>,
    pub description_error: Option<Message>,
    pub body_error: Option<Message>,
    /// Shown expanded (it has errors).
    pub open: bool,
}

impl SkillForm {
    fn new(action: String, prefix: String, v: SkillValues, errors: &FormErrors) -> Self {
        let get = |f: &str| errors.get(&format!("{prefix}-{f}")).cloned();
        let (name_error, description_error, body_error) =
            (get("name"), get("description"), get("body"));
        let open = name_error.is_some() || description_error.is_some() || body_error.is_some();
        Self {
            action,
            name: v.name,
            description: v.description,
            body: v.body,
            name_error,
            description_error,
            body_error,
            open,
            prefix,
        }
    }
}

/// A skill in the list.
pub struct SkillView {
    pub id: String,
    pub name: String,
    pub description: String,
    pub body: String,
    pub updated: String,
    pub history_href: String,
    pub form: SkillForm,
}

/// One revision, in the change feed or a timeline.
pub struct RevisionView {
    pub id: String,
    pub skill_name: String,
    pub action: String,
    pub tone: &'static str,
    pub actor: String,
    /// `Chat` / `Console` / `Platform upgrade`.
    pub via: String,
    /// Chat changes: the channel kind and where (group, channel, thread).
    pub origin: Option<String>,
    /// Chat changes: the excerpt of the message that asked for it.
    pub excerpt: Option<String>,
    pub run_id: Option<String>,
    /// Restores: `Restored from #12`.
    pub restored_from: Option<String>,
    pub at: String,
    /// The timeline of the revision's skill, comparing it with the one
    /// before it.
    pub history_href: String,
    /// The restore form's action; `None` for `delete` revisions.
    pub restore_action: Option<String>,
    /// Shown in the timeline's comparison.
    pub selected: bool,
}

fn revision_view(r: &SkillRevision, ws: &Ws, slug: &str, names: &Names, tr: Tr) -> RevisionView {
    let history = ws.url(&history_path(slug, r.skill_id));
    let chat = r.chat.as_ref();
    RevisionView {
        id: r.id.to_string(),
        skill_name: r.skill_name().to_owned(),
        action: tr.t(action_key(r.action)),
        tone: action_tone(r.action),
        actor: actor_text(r, names, tr),
        via: tr.t(via_key(r.via)),
        origin: chat.map(|c| {
            format!(
                "{} · {}",
                channel_label(&c.channel_kind),
                origin_text(c, names, tr)
            )
        }),
        excerpt: chat
            .and_then(|c| c.source_excerpt.clone())
            .filter(|e| !e.trim().is_empty()),
        run_id: chat.map(|c| c.run_id.clone()).filter(|r| !r.is_empty()),
        restored_from: r
            .restored_from
            .map(|id| tr.t1("skills-restored-from", "revision", id)),
        at: utc_time(r.created_at),
        restore_action: (r.action != SkillRevisionAction::Delete).then(|| {
            ws.url(&format!(
                "/agents/{slug}/skills/{}/revisions/{}/restore",
                r.skill_id, r.id
            ))
        }),
        history_href: format!("{history}?to={}", r.id),
        selected: false,
    }
}

/// Every name a list of revisions needs (actors and LINE groups).
async fn revision_names(ws: &Ws, revisions: &[SkillRevision], more: &[&str]) -> Names {
    let mut ids: Vec<&str> = Vec::with_capacity(revisions.len() + more.len());
    for r in revisions {
        ids.push(&r.actor_id);
    }
    ids.extend_from_slice(more);
    Names::load(ws, ids).await
}

/// `GET` filters of the change feed (skill-direct-apply D7).
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct FeedQuery {
    #[serde(default)]
    actor: String,
    #[serde(default)]
    via: String,
    #[serde(default)]
    page: String,
}

impl FeedQuery {
    fn via(&self) -> Option<SkillChangeVia> {
        SkillChangeVia::parse(self.via.trim())
    }

    fn actor(&self) -> Option<String> {
        Some(self.actor.trim().to_owned()).filter(|a| !a.is_empty())
    }

    /// 1-based page number (anything else is the first page).
    fn page(&self) -> u32 {
        self.page
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|p| *p >= 1 && *p <= 10_000)
            .unwrap_or(1)
    }

    /// The feed's URL with these filters and page `page`.
    fn href(&self, base: &str, page: u32) -> String {
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        if let Some(a) = self.actor() {
            q.append_pair("actor", &a);
        }
        if let Some(v) = self.via() {
            q.append_pair("via", v.as_str());
        }
        if page > 1 {
            q.append_pair("page", &page.to_string());
        }
        let q = q.finish();
        if q.is_empty() {
            format!("{base}#skill-changes")
        } else {
            format!("{base}?{q}#skill-changes")
        }
    }
}

/// A choice of a `<select>`.
pub struct Choice {
    pub value: String,
    pub label: String,
    pub selected: bool,
}

/// The agent's change feed below the skill list.
pub struct ChangeFeed {
    pub rows: Vec<RevisionView>,
    pub actors: Vec<Choice>,
    pub vias: Vec<Choice>,
    pub filtered: bool,
    pub clear_href: String,
    pub newer_href: Option<String>,
    pub older_href: Option<String>,
}

/// The form a failed submission re-renders, with the posted values.
enum Posted {
    New(SkillValues),
    Skill(SkillId, SkillValues),
}

#[derive(Template)]
#[template(path = "console/agent_skills.html")]
pub struct AgentSkillsPage {
    pub shell: Shell,
    pub ws_url: String,
    pub head: AgentHead,
    pub errors: FormErrors,
    pub slug: String,
    pub summary: String,
    pub skills: Vec<SkillView>,
    /// The add form (below the limit).
    pub new_form: Option<SkillForm>,
    pub name_hint: String,
    pub description_hint: String,
    pub body_hint: String,
    pub feed: ChangeFeed,
}

/// Renders the skills tab of agent `slug`.
async fn render_page(
    ws: &Ws,
    slug: &str,
    query: &FeedQuery,
    status: StatusCode,
    posted: Option<Posted>,
    errors: FormErrors,
) -> Response {
    let tr = ws.tr();
    let r = match record(ws, slug).await {
        Ok(Some(r)) => r,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let slug = r.definition.slug.to_string();
    let ts = ws.store();
    let skills = match ts.skills(r.key).await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let page_no = query.page();
    let filter = SkillRevisionFilter {
        actor: query.actor(),
        via: query.via(),
        limit: SKILL_REVISIONS_PAGE_SIZE,
        offset: (page_no - 1) * SKILL_REVISIONS_PAGE_SIZE,
    };
    let page = match ts.agent_skill_revisions(r.key, &filter).await {
        Ok(p) => p,
        Err(e) => return ws.internal_error(&e).await,
    };
    let actors = match ts.skill_revision_actors(r.key).await {
        Ok(a) => a,
        Err(e) => return ws.internal_error(&e).await,
    };
    let mut more: Vec<&str> = skills.iter().map(|s| s.updated_by.as_str()).collect();
    more.extend(actors.iter().map(|a| a.id.as_str()));
    let names = revision_names(ws, &page.revisions, &more).await;
    let head = match agent_head(ws, &r, AgentTab::Skills, None).await {
        Ok(h) => h,
        Err(resp) => return *resp,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let base = ws.url(&tab_path(&slug));
    let mut posted = posted;

    let skill_views = skills
        .iter()
        .map(|s| {
            let v = match posted.take() {
                Some(Posted::Skill(id, v)) if id == s.id => v,
                other => {
                    posted = other;
                    SkillValues::from_draft(&s.draft())
                }
            };
            let form = SkillForm::new(
                format!("{base}/{}", s.id),
                format!("skill-{}", s.id),
                v,
                &errors,
            );
            skill_view(ws, &slug, s, &names, tr, form)
        })
        .collect();
    let new_form = (skills.len() < MAX_SKILLS_PER_AGENT as usize).then(|| {
        let v = match posted.take() {
            Some(Posted::New(v)) => v,
            _ => SkillValues::default(),
        };
        SkillForm::new(base.clone(), "skill-new".to_owned(), v, &errors)
    });
    let actor = filter.actor.clone().unwrap_or_default();
    let mut actor_choices = vec![Choice {
        value: String::new(),
        label: tr.t("skills-filter-actor-all"),
        selected: actor.is_empty(),
    }];
    actor_choices.extend(actors.iter().map(|a| {
        Choice {
            label: a
                .name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| names.get(&a.id)),
            selected: a.id == actor,
            value: a.id.clone(),
        }
    }));
    let via = filter.via;
    let mut via_choices = vec![Choice {
        value: String::new(),
        label: tr.t("skills-filter-via-all"),
        selected: via.is_none(),
    }];
    via_choices.extend(
        [
            SkillChangeVia::Chat,
            SkillChangeVia::Console,
            SkillChangeVia::Migration,
        ]
        .into_iter()
        .map(|v| Choice {
            value: v.as_str().to_owned(),
            label: tr.t(via_key(v)),
            selected: via == Some(v),
        }),
    );
    let feed = ChangeFeed {
        rows: page
            .revisions
            .iter()
            .map(|r| revision_view(r, ws, &slug, &names, tr))
            .collect(),
        actors: actor_choices,
        vias: via_choices,
        filtered: filter.actor.is_some() || filter.via.is_some(),
        clear_href: format!("{base}#skill-changes"),
        newer_href: (page_no > 1).then(|| query.href(&base, page_no - 1)),
        older_href: page.has_more.then(|| query.href(&base, page_no + 1)),
    };
    render(
        status,
        &AgentSkillsPage {
            shell: ws.shell("agents", &st).await,
            ws_url: ws.url(""),
            head,
            errors,
            slug,
            summary: tr.n2(
                "skills-summary",
                "count",
                skills.len(),
                "max",
                MAX_SKILLS_PER_AGENT as usize,
            ),
            skills: skill_views,
            new_form,
            name_hint: tr.n("skills-field-name-hint", "max", MAX_SKILL_NAME_CHARS),
            description_hint: tr.n(
                "skills-field-description-hint",
                "max",
                MAX_SKILL_DESCRIPTION_CHARS,
            ),
            body_hint: tr.n("skills-field-body-hint", "max", MAX_SKILL_BODY_CHARS),
            feed,
        },
    )
}

fn skill_view(ws: &Ws, slug: &str, s: &Skill, names: &Names, tr: Tr, form: SkillForm) -> SkillView {
    SkillView {
        id: s.id.to_string(),
        name: s.name.clone(),
        description: s.description.clone(),
        body: s.body.clone(),
        updated: tr.t2(
            "skills-updated",
            "name",
            names.get(&s.updated_by),
            "date",
            utc_time(s.updated_at),
        ),
        history_href: ws.url(&history_path(slug, s.id)),
        form,
    }
}

/// 422 with the field error of `e` on the form `posted` came from (404
/// for "not found" errors).
async fn invalid(ws: &Ws, slug: &str, posted: Posted, e: SkillError) -> Response {
    let Some((field, message)) = field_error(e) else {
        return ws.not_found().await;
    };
    let prefix = match &posted {
        Posted::New(_) => "skill-new".to_owned(),
        Posted::Skill(id, _) => format!("skill-{id}"),
    };
    let mut errors = FormErrors::default();
    errors.add(&format!("{prefix}-{field}"), message);
    render_page(
        ws,
        slug,
        &FeedQuery::default(),
        StatusCode::UNPROCESSABLE_ENTITY,
        Some(posted),
        errors,
    )
    .await
}

/// The signed-in member as the actor of a console change
/// (skill-direct-apply D2): id, display name and role, `via = console`.
async fn console_actor(ws: &Ws) -> SkillChangeActor {
    let id = ws.session.user_id.clone();
    let name = ws
        .app
        .person_name(&id)
        .await
        .filter(|n| !n.trim().is_empty());
    SkillChangeActor::console(id, name, ws.role)
}

/// Records a console skill event of agent `slug` (names only; D9).
fn record_event(
    ws: &Ws,
    kind: SecurityEventKind,
    slug: &str,
    skill_name: &str,
    actor: &SkillChangeActor,
) {
    ws.record(
        NewSecurityEvent::skill_change(kind, slug, skill_name, actor)
            .tenant(ws.tenant.id)
            .ip(ws.ctx.client_ip),
    );
}

// ----- handlers --------------------------------------------------------------

/// `GET /console/w/{ws}/agents/{agent}/skills[?actor=&via=&page=]`.
pub(crate) async fn page(
    ws: Ws,
    Path((_, slug)): Path<(String, String)>,
    Query(q): Query<FeedQuery>,
) -> Response {
    render_page(&ws, &slug, &q, StatusCode::OK, None, FormErrors::default()).await
}

/// `POST /console/w/{ws}/agents/{agent}/skills` (members): adds a skill,
/// in effect from the next run.
pub(crate) async fn create(
    ws: Ws,
    Path((_, slug)): Path<(String, String)>,
    axum::Form(v): axum::Form<SkillValues>,
) -> Response {
    let Some(spec) = find(&ws, &slug) else {
        return ws.not_found().await;
    };
    let actor = console_actor(&ws).await;
    let result = ws
        .store()
        .create_skill(spec.key, &v.draft(), &actor, ws.app.now())
        .await;
    match result {
        Ok(Ok(w)) => {
            let skill = &w.skill;
            record_event(
                &ws,
                SecurityEventKind::SkillCreated,
                spec.id.as_str(),
                &skill.name,
                &actor,
            );
            tracing::info!(tenant = %ws.tenant.id, agent = %spec.key, skill = %skill.id, revision = %w.revision.id, "console added skill");
            ws.redirect_with(
                &tab_path(spec.id.as_str()),
                Flash::success(Message::new("skills-flash-created").text("name", &skill.name)),
            )
            .await
        }
        Ok(Err(e)) => invalid(&ws, &slug, Posted::New(v), e).await,
        Err(StoreError::NotFound(_)) => ws.not_found().await,
        Err(e) => ws.internal_error(&e).await,
    }
}

/// `POST /console/w/{ws}/agents/{agent}/skills/{skill}` (members).
pub(crate) async fn update(
    ws: Ws,
    Path((_, slug, id)): Path<(String, String, String)>,
    axum::Form(v): axum::Form<SkillValues>,
) -> Response {
    let Some(spec) = find(&ws, &slug) else {
        return ws.not_found().await;
    };
    let Ok(id) = id.parse::<SkillId>() else {
        return ws.not_found().await;
    };
    let actor = console_actor(&ws).await;
    let result = ws
        .store()
        .update_skill(spec.key, id, &v.draft(), &actor, ws.app.now())
        .await;
    match result {
        Ok(Ok(w)) => {
            let skill = &w.skill;
            record_event(
                &ws,
                SecurityEventKind::SkillUpdated,
                spec.id.as_str(),
                &skill.name,
                &actor,
            );
            tracing::info!(tenant = %ws.tenant.id, agent = %spec.key, skill = %skill.id, revision = %w.revision.id, "console changed skill");
            ws.redirect_with(
                &tab_path(spec.id.as_str()),
                Flash::success(Message::new("skills-flash-updated").text("name", &skill.name)),
            )
            .await
        }
        Ok(Err(e)) => invalid(&ws, &slug, Posted::Skill(id, v), e).await,
        Err(StoreError::NotFound(_)) => ws.not_found().await,
        Err(e) => ws.internal_error(&e).await,
    }
}

#[derive(Template)]
#[template(path = "console/skill_delete.html")]
pub struct SkillDeletePage {
    pub shell: Shell,
    pub ws_url: String,
    pub slug: String,
    pub agent_name: String,
    pub id: String,
    pub name: String,
    pub description: String,
}

/// The agent `slug` and its skill `id`, if both are this workspace's.
async fn skill_of(
    ws: &Ws,
    slug: &str,
    id: &str,
) -> Result<Option<(agents_core::AgentSpec, Skill)>, StoreError> {
    let Some(spec) = find(ws, slug) else {
        return Ok(None);
    };
    let Ok(id) = id.parse::<SkillId>() else {
        return Ok(None);
    };
    Ok(ws.store().skill(spec.key, id).await?.map(|s| (spec, s)))
}

/// `GET /console/w/{ws}/agents/{agent}/skills/{skill}/delete` (members):
/// the confirmation page.
pub(crate) async fn delete_page(
    ws: Ws,
    Path((_, slug, id)): Path<(String, String, String)>,
) -> Response {
    let (spec, skill) = match skill_of(&ws, &slug, &id).await {
        Ok(Some(found)) => found,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    render(
        StatusCode::OK,
        &SkillDeletePage {
            shell: ws.shell("agents", &st).await,
            ws_url: ws.url(""),
            slug: spec.id.to_string(),
            agent_name: spec.name.clone(),
            id: skill.id.to_string(),
            name: skill.name,
            description: skill.description,
        },
    )
}

/// `POST /console/w/{ws}/agents/{agent}/skills/{skill}/delete` (members).
/// The skill's history stays and it can be restored from there.
pub(crate) async fn delete(
    ws: Ws,
    Path((_, slug, id)): Path<(String, String, String)>,
) -> Response {
    let Some(spec) = find(&ws, &slug) else {
        return ws.not_found().await;
    };
    let Ok(id) = id.parse::<SkillId>() else {
        return ws.not_found().await;
    };
    let actor = console_actor(&ws).await;
    match ws
        .store()
        .delete_skill(spec.key, id, &actor, ws.app.now())
        .await
    {
        Ok(Ok(w)) => {
            let skill = &w.skill;
            record_event(
                &ws,
                SecurityEventKind::SkillDeleted,
                spec.id.as_str(),
                &skill.name,
                &actor,
            );
            tracing::info!(tenant = %ws.tenant.id, agent = %spec.key, skill = %skill.id, revision = %w.revision.id, "console deleted skill");
            ws.redirect_with(
                &tab_path(spec.id.as_str()),
                Flash::success(Message::new("skills-flash-deleted").text("name", &skill.name)),
            )
            .await
        }
        Ok(Err(_)) | Err(StoreError::NotFound(_)) => ws.not_found().await,
        Err(e) => ws.internal_error(&e).await,
    }
}

// ----- the timeline ----------------------------------------------------------

/// `?from=&to=` of a skill's timeline.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct CompareQuery {
    #[serde(default)]
    from: String,
    #[serde(default)]
    to: String,
}

/// A name or description in a comparison: the old value when it changed.
pub struct ChangedText {
    pub before: Option<String>,
    pub after: String,
}

impl ChangedText {
    fn new(before: Option<&str>, after: Option<&str>) -> Self {
        let after = after.unwrap_or_default().to_owned();
        Self {
            before: before.filter(|b| *b != after).map(str::to_owned),
            after,
        }
    }
}

/// Two versions of a skill side by side (D7).
pub struct Comparison {
    /// `#3 · Change · date`, or "Before this change" when the newer
    /// revision is compared with its own previous content.
    pub from_label: String,
    pub to_label: String,
    /// The newer revision: who, where, excerpt.
    pub to: RevisionView,
    pub name: ChangedText,
    pub description: ChangedText,
    pub diff: Vec<DiffLine>,
    /// Either side is deleted (no content).
    pub from_deleted: bool,
    pub to_deleted: bool,
    pub same: bool,
}

#[derive(Template)]
#[template(path = "console/skill_history.html")]
pub struct SkillHistoryPage {
    pub shell: Shell,
    pub ws_url: String,
    pub head: AgentHead,
    pub errors: FormErrors,
    pub slug: String,
    pub title: String,
    /// The skill no longer exists (its last revision is a delete).
    pub deleted: bool,
    pub action: String,
    pub revisions: Vec<RevisionView>,
    pub from_choices: Vec<Choice>,
    pub to_choices: Vec<Choice>,
    pub comparison: Option<Comparison>,
}

fn revision_label(r: &SkillRevision, tr: Tr) -> String {
    format!(
        "#{} · {} · {}",
        r.id,
        tr.t(action_key(r.action)),
        utc_time(r.created_at)
    )
}

/// The version a revision leaves: its content after the change, `None`
/// after a delete.
fn version(r: &SkillRevision) -> Option<&SkillDraft> {
    r.after.as_ref()
}

/// Renders the timeline of skill `id` of agent `slug` (404 when the skill
/// has no revision on this workspace's agent, or `from`/`to` are not its
/// revisions).
async fn render_history(
    ws: &Ws,
    slug: &str,
    id: &str,
    q: &CompareQuery,
    status: StatusCode,
    errors: FormErrors,
) -> Response {
    let tr = ws.tr();
    let r = match record(ws, slug).await {
        Ok(Some(r)) => r,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let Ok(skill_id) = id.parse::<SkillId>() else {
        return ws.not_found().await;
    };
    let slug = r.definition.slug.to_string();
    let ts = ws.store();
    let revisions = match ts.skill_revisions(r.key, skill_id).await {
        Ok(rs) if !rs.is_empty() => rs,
        Ok(_) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let current = match ts.skill(r.key, skill_id).await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    // A revision of this skill, by the query's id; `Err` for anything else.
    let pick = |v: &str| -> Result<Option<usize>, ()> {
        let v = v.trim();
        if v.is_empty() {
            return Ok(None);
        }
        let id: SkillRevisionId = v.parse().map_err(|_| ())?;
        revisions
            .iter()
            .position(|r| r.id == id)
            .map(Some)
            .ok_or(())
    };
    let (Ok(from), Ok(to)) = (pick(&q.from), pick(&q.to)) else {
        return ws.not_found().await;
    };
    // Newest first: the one before index i is i + 1.
    let to = to.unwrap_or(0);
    let from = from.or_else(|| (to + 1 < revisions.len()).then_some(to + 1));
    let names = revision_names(ws, &revisions, &[]).await;
    let to_rev = &revisions[to];
    let (from_version, from_label, from_deleted) = match from {
        Some(i) => {
            let f = &revisions[i];
            (
                version(f),
                revision_label(f, tr),
                f.action == SkillRevisionAction::Delete,
            )
        }
        None => (
            to_rev.before.as_ref(),
            tr.t("skills-compare-before-change"),
            to_rev.before.is_none(),
        ),
    };
    let to_version = version(to_rev);
    let before_body = from_version.map(|d| d.body.as_str()).unwrap_or_default();
    let after_body = to_version.map(|d| d.body.as_str()).unwrap_or_default();
    let diff = line_diff(before_body, after_body);
    let name = ChangedText::new(
        from_version.map(|d| d.name.as_str()),
        to_version.map(|d| d.name.as_str()),
    );
    let description = ChangedText::new(
        from_version.map(|d| d.description.as_str()),
        to_version.map(|d| d.description.as_str()),
    );
    let same = from_version == to_version;
    let mut to_view = revision_view(to_rev, ws, &slug, &names, tr);
    to_view.selected = true;
    let comparison = Comparison {
        from_label,
        to_label: revision_label(to_rev, tr),
        to: to_view,
        name,
        description,
        diff,
        from_deleted,
        to_deleted: to_rev.action == SkillRevisionAction::Delete,
        same,
    };
    let revision_views = revisions
        .iter()
        .enumerate()
        .map(|(i, rev)| {
            let mut v = revision_view(rev, ws, &slug, &names, tr);
            v.selected = i == to || Some(i) == from;
            v
        })
        .collect();
    let choices = |selected: Option<usize>| {
        revisions
            .iter()
            .enumerate()
            .map(|(i, rev)| Choice {
                value: rev.id.to_string(),
                label: revision_label(rev, tr),
                selected: Some(i) == selected,
            })
            .collect::<Vec<_>>()
    };
    let skill_name = current
        .as_ref()
        .map(|s| s.name.clone())
        .unwrap_or_else(|| revisions[0].skill_name().to_owned());
    let head = match agent_head(ws, &r, AgentTab::Skills, None).await {
        Ok(h) => h,
        Err(resp) => return *resp,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    render(
        status,
        &SkillHistoryPage {
            shell: ws.shell("agents", &st).await,
            ws_url: ws.url(""),
            head,
            errors,
            title: tr.t1("skills-history-title", "name", &skill_name),
            deleted: current.is_none(),
            action: ws.url(&history_path(&slug, skill_id)),
            slug,
            revisions: revision_views,
            from_choices: choices(from),
            to_choices: choices(Some(to)),
            comparison: Some(comparison),
        },
    )
}

/// `GET /console/w/{ws}/agents/{agent}/skills/{skill}/history[?from=&to=]`
/// (members): the skill's timeline, also for a deleted skill.
pub(crate) async fn history(
    ws: Ws,
    Path((_, slug, id)): Path<(String, String, String)>,
    Query(q): Query<CompareQuery>,
) -> Response {
    render_history(&ws, &slug, &id, &q, StatusCode::OK, FormErrors::default()).await
}

/// `POST /console/w/{ws}/agents/{agent}/skills/{skill}/revisions/{rev}/restore`
/// (members): the skill gets that revision's content again, as a new
/// `restore` revision; a deleted skill comes back under its id. Back to the
/// skills tab; a failure (a skill with the same name, the limit, a `delete`
/// revision) is a 422 on the timeline.
pub(crate) async fn restore(
    ws: Ws,
    Path((_, slug, id, rev)): Path<(String, String, String, String)>,
) -> Response {
    let Some(spec) = find(&ws, &slug) else {
        return ws.not_found().await;
    };
    let (Ok(skill_id), Ok(rev_id)) = (id.parse::<SkillId>(), rev.parse::<SkillRevisionId>()) else {
        return ws.not_found().await;
    };
    let ts = ws.store();
    // The revision must be one of this skill's (and so this agent's).
    match ts.skill_revision(spec.key, rev_id).await {
        Ok(Some(r)) if r.skill_id == skill_id => {}
        Ok(_) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    }
    let actor = console_actor(&ws).await;
    match ts
        .restore_skill(spec.key, rev_id, &actor, ws.app.now())
        .await
    {
        Ok(Ok(w)) => {
            let skill = &w.skill;
            record_event(
                &ws,
                SecurityEventKind::SkillRestored,
                spec.id.as_str(),
                &skill.name,
                &actor,
            );
            tracing::info!(tenant = %ws.tenant.id, agent = %spec.key, skill = %skill.id, from = %rev_id, revision = %w.revision.id, "console restored skill");
            ws.redirect_with(
                &tab_path(spec.id.as_str()),
                Flash::success(
                    Message::new("skills-flash-restored")
                        .text("name", &skill.name)
                        .text("revision", rev_id),
                ),
            )
            .await
        }
        Ok(Err(e)) => {
            let message = match e {
                SkillError::DuplicateName => Message::new("skills-restore-error-duplicate-name"),
                SkillError::TooManySkills => Message::new("skills-restore-error-too-many")
                    .num("max", i64::from(MAX_SKILLS_PER_AGENT)),
                other => match field_error(other) {
                    Some((_, m)) => m,
                    None => return ws.not_found().await,
                },
            };
            let mut errors = FormErrors::default();
            errors.add(&format!("revision-{rev_id}"), message);
            let q = CompareQuery {
                from: String::new(),
                to: rev_id.to_string(),
            };
            render_history(
                &ws,
                &slug,
                &id,
                &q,
                StatusCode::UNPROCESSABLE_ENTITY,
                errors,
            )
            .await
        }
        Err(StoreError::NotFound(_)) => ws.not_found().await,
        Err(e) => ws.internal_error(&e).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(d: &[DiffLine]) -> Vec<String> {
        d.iter()
            .map(|l| {
                let sign = match l.class {
                    "add" => '+',
                    "del" => '-',
                    _ => ' ',
                };
                format!("{sign}{}", l.text)
            })
            .collect()
    }

    #[test]
    fn diff_marks_added_and_removed_lines() {
        let d = line_diff("a\nb\nc", "a\nc\nd");
        assert_eq!(render(&d), vec![" a", "-b", " c", "+d"]);
    }

    #[test]
    fn diff_of_a_changed_line_removes_then_adds() {
        let d = line_diff("one\ntwo\nthree", "one\n2\nthree");
        assert_eq!(render(&d), vec![" one", "-two", "+2", " three"]);
    }

    #[test]
    fn diff_of_empty_sides() {
        assert_eq!(render(&line_diff("", "x")), vec!["+x"]);
        assert_eq!(render(&line_diff("x", "")), vec!["-x"]);
        assert!(line_diff("", "").is_empty());
    }

    #[test]
    fn every_action_and_source_has_a_text() {
        for a in [
            SkillRevisionAction::Create,
            SkillRevisionAction::Update,
            SkillRevisionAction::Delete,
            SkillRevisionAction::Restore,
            SkillRevisionAction::Baseline,
        ] {
            assert_eq!(action_key(a), format!("skills-action-{}", a.as_str()));
        }
        for v in [
            SkillChangeVia::Chat,
            SkillChangeVia::Console,
            SkillChangeVia::Migration,
        ] {
            assert_eq!(via_key(v), format!("skills-via-{}", v.as_str()));
        }
    }

    #[test]
    fn feed_query_keeps_filters_in_page_links() {
        let q = FeedQuery {
            actor: " 42 ".into(),
            via: "chat".into(),
            page: "2".into(),
        };
        assert_eq!(q.page(), 2);
        assert_eq!(q.href("/b", 3), "/b?actor=42&via=chat&page=3#skill-changes");
        assert_eq!(q.href("/b", 1), "/b?actor=42&via=chat#skill-changes");
        let bad = FeedQuery {
            actor: String::new(),
            via: "nope".into(),
            page: "0".into(),
        };
        assert_eq!(bad.page(), 1);
        assert_eq!(bad.via(), None);
        assert_eq!(bad.href("/b", 1), "/b#skill-changes");
    }
}
