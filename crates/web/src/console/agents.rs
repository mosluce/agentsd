//! Agent pages (`docs/console-ux.md` §7.5–7.7): list, create, edit,
//! disable / enable and delete with a typed-ID confirmation.
//!
//! Every write goes through the shared [`agents_tenancy::AgentDirectory`],
//! so the next lookup (the Discord router, the scheduler, the runner) sees
//! the change without a restart, and is published as
//! [`TenantEvent::AgentChanged`].

use std::collections::HashMap;

use agents_core::agent::Effort;
use agents_core::image::{ImageUnavailable, image_generation_availability};
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, AgentSpec, ProgressDisplay, ResourceLimits};
use agents_store::{AgentDefinition, AgentRecord, KeyProvider, StoreError};
use agents_tenancy::{DirectoryError, TenantEvent};
use askama::Template;
use axum::extract::{Path, Query, RawForm, RawQuery};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;

use super::schedules::{self, SchedulesSection};
use super::view::{self, Flash, FormErrors, Shell, render};
use super::workspace::Ws;
use super::{ConsoleEvent, Message, ModelFamily, ModelSource, Tr};

/// Longest agent name (Unicode characters).
pub const NAME_MAX: usize = 80;
/// Longest instructions (Unicode characters), design D13.
pub const INSTRUCTIONS_MAX: usize = 32_000;

const EFFORTS: [(Effort, &str, &str, &str); 5] = [
    (
        Effort::Low,
        "low",
        "agents-effort-low",
        "agents-effort-low-hint",
    ),
    (
        Effort::Medium,
        "medium",
        "agents-effort-medium",
        "agents-effort-medium-hint",
    ),
    (
        Effort::High,
        "high",
        "agents-effort-high",
        "agents-effort-high-hint",
    ),
    (
        Effort::Xhigh,
        "xhigh",
        "agents-effort-xhigh",
        "agents-effort-xhigh-hint",
    ),
    (
        Effort::Max,
        "max",
        "agents-effort-max",
        "agents-effort-max-hint",
    ),
];

fn effort_value(e: Effort) -> &'static str {
    EFFORTS
        .iter()
        .find(|(v, ..)| *v == e)
        .map_or("medium", |(_, value, ..)| value)
}

fn effort_label(e: Effort, tr: Tr) -> String {
    EFFORTS
        .iter()
        .find(|(v, ..)| *v == e)
        .map_or_else(String::new, |(_, _, key, _)| tr.t(key))
}

fn parse_effort(raw: &str) -> Option<Effort> {
    EFFORTS
        .iter()
        .find(|(_, value, ..)| *value == raw)
        .map(|(e, ..)| *e)
}

/// `15_000_000` → `15`, `3_500_000` → `3.5` (dollars per million tokens).
pub fn price_dollars(micros: u64) -> String {
    let whole = micros / 1_000_000;
    let frac = micros % 1_000_000;
    if frac == 0 {
        return whole.to_string();
    }
    let frac = format!("{frac:06}");
    format!("{whole}.{}", frac.trim_end_matches('0'))
}

/// CPUs as shown in hints (`1.0`, `1.5`).
fn cpus_text(cpus: f64) -> String {
    if cpus.fract() == 0.0 {
        format!("{cpus:.1}")
    } else {
        format!("{cpus}")
    }
}

/// The agent `slug` of this workspace (an agent of another workspace or a
/// malformed id is reported like a missing one).
pub(crate) fn find(ws: &Ws, slug: &str) -> Option<AgentSpec> {
    let id = AgentId::new(slug).ok()?;
    ws.app.deps.directory.by_slug(ws.tenant.id, &id)
}

async fn changed(ws: &Ws, key: AgentKey) {
    ws.app
        .emit(ConsoleEvent::Tenant(TenantEvent::AgentChanged {
            tenant_id: ws.tenant.id,
            key,
        }))
        .await;
}

// ----- list -------------------------------------------------------------------

pub struct AgentRow {
    pub name: String,
    pub slug: String,
    pub model: String,
    pub effort: String,
    pub network: String,
    /// The agent has internet access.
    pub egress: bool,
    /// `.status--*` modifier (console-visual-redesign D8).
    pub status_class: &'static str,
    pub status: String,
    /// How to make an unavailable model usable again: (label, href).
    pub fix: Option<(String, String)>,
    pub cost: String,
    pub disabled: bool,
    /// Enabled, but its model is not available ("needs attention").
    pub problem: bool,
}

/// The list filter (`?filter=`, console-visual-redesign D6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentFilter {
    All,
    Active,
    Attention,
    Disabled,
}

impl AgentFilter {
    const ALL: [Self; 4] = [Self::All, Self::Active, Self::Attention, Self::Disabled];

    /// Unknown or missing values show every agent.
    pub fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("active") => Self::Active,
            Some("attention") => Self::Attention,
            Some("disabled") => Self::Disabled,
            _ => Self::All,
        }
    }

    fn value(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Active => Some("active"),
            Self::Attention => Some("attention"),
            Self::Disabled => Some("disabled"),
        }
    }

    fn label_key(self) -> &'static str {
        match self {
            Self::All => "agents-filter-all",
            Self::Active => "agents-filter-active",
            Self::Attention => "agents-filter-attention",
            Self::Disabled => "agents-filter-disabled",
        }
    }

    pub fn matches(self, row: &AgentRow) -> bool {
        match self {
            Self::All => true,
            Self::Active => !row.disabled,
            Self::Attention => row.problem,
            Self::Disabled => row.disabled,
        }
    }
}

/// One link of the filter bar.
pub struct FilterTab {
    pub href: String,
    pub label: String,
    pub count: usize,
    pub current: bool,
}

#[derive(Template)]
#[template(path = "console/agents.html")]
pub struct AgentsPage {
    pub shell: Shell,
    pub ws_url: String,
    /// The rows the filter shows.
    pub rows: Vec<AgentRow>,
    /// Agents in the workspace (before filtering).
    pub total: usize,
    pub tabs: Vec<FilterTab>,
    pub summary: String,
}

/// The fix for an enabled agent that runs with an invalid workspace key:
/// replace the key (platform-fixed-model D5).
fn fix_link(ws: &Ws, provider: KeyProvider, tr: Tr) -> (String, String) {
    (
        tr.t1(
            "agents-fix-replace-key",
            "provider",
            super::settings::provider_name(provider),
        ),
        ws.url("/settings#model-keys"),
    )
}

/// `GET /console/w/{ws}/agents[?filter=active|attention|disabled]`.
pub(crate) async fn list(ws: Ws, RawQuery(query): RawQuery) -> Response {
    let tr = ws.tr();
    // Parsed leniently: a malformed or repeated parameter is not an error.
    let raw = query.as_deref().and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "filter")
            .map(|(_, v)| v.into_owned())
    });
    let filter = AgentFilter::parse(raw.as_deref());
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let key_infos = match ws.store().model_keys().await {
        Ok(k) => k,
        Err(e) => return ws.internal_error(&e).await,
    };
    let keys: Vec<KeyProvider> = key_infos.iter().map(|k| k.provider).collect();
    let now = ws.app.now();
    let usage = match ws
        .store()
        .usage_by_agent(
            agents_store::usage::month_start(now),
            agents_store::usage::next_month_start(now),
        )
        .await
    {
        Ok(u) => u,
        Err(e) => return ws.internal_error(&e).await,
    };
    let cost: HashMap<AgentKey, u64> = usage
        .iter()
        .map(|u| (u.agent_key, u.summary.cost_micros))
        .collect();
    let mut rows: Vec<AgentRow> = ws
        .app
        .deps
        .directory
        .list(ws.tenant.id)
        .into_iter()
        .map(|a| {
            let invalid_key = ws.app.invalid_key_for(&a.model, &key_infos);
            let problem = invalid_key.is_some() && !a.disabled;
            let (status_class, key) = if a.disabled {
                ("idle", "agents-status-disabled")
            } else if problem {
                ("bad", "agents-status-key-invalid")
            } else {
                ("ok", "agents-status-active")
            };
            let slug = a.id.to_string();
            let effective = ws.app.effective(&a.model, a.effort, &keys);
            AgentRow {
                fix: invalid_key
                    .filter(|_| problem)
                    .map(|provider| fix_link(&ws, provider, tr)),
                name: a.name.clone(),
                slug,
                model: effective.model.to_owned(),
                effort: effort_label(effective.effort, tr),
                network: tr.t(match a.network {
                    NetworkMode::None => "agents-network-none-short",
                    NetworkMode::Egress => "agents-network-egress-short",
                }),
                egress: a.network == NetworkMode::Egress,
                status_class,
                status: tr.t(key),
                cost: view::usd(cost.get(&a.key).copied().unwrap_or(0)),
                disabled: a.disabled,
                problem,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        b.problem
            .cmp(&a.problem)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.slug.cmp(&b.slug))
    });
    let ws_url = ws.url("");
    // Every count comes from the full list.
    let tabs = AgentFilter::ALL
        .iter()
        .map(|f| FilterTab {
            href: match f.value() {
                Some(v) => format!("{ws_url}/agents?filter={v}"),
                None => format!("{ws_url}/agents"),
            },
            label: tr.t(f.label_key()),
            count: rows.iter().filter(|r| f.matches(r)).count(),
            current: *f == filter,
        })
        .collect();
    let total = rows.len();
    let summary = tr.t3(
        "agents-summary",
        "active",
        st.agents_active,
        "disabled",
        st.agents_disabled,
        "amount",
        view::usd(cost.values().sum()),
    );
    rows.retain(|r| filter.matches(r));
    let shell = ws.shell("agents", &st).await;
    render(
        StatusCode::OK,
        &AgentsPage {
            shell,
            ws_url,
            rows,
            total,
            tabs,
            summary,
        },
    )
}

// ----- form -------------------------------------------------------------------

/// Submitted (or prefilled) values of the agent form, kept as typed.
#[derive(Debug, Clone, Default)]
pub struct AgentValues {
    pub name: String,
    pub slug: String,
    pub model: String,
    pub effort: String,
    pub instructions: String,
    pub network: String,
    pub cpus: String,
    pub memory_mb: String,
    pub pids: String,
    /// `setup` when opened from the setup guide.
    pub from: String,
    /// "Let the agent help manage schedules" (agent-schedules design D4).
    pub schedule_tools: bool,
    /// Whether the submitted form carried the schedule tools switch (forms
    /// without it keep the stored value).
    pub schedule_tools_sent: bool,
    /// "Allow skill changes in chat" (skill-direct-apply). Tools tab.
    pub chat_skill_edits: bool,
    /// Whether the submitted form carried the switch (forms without it
    /// keep the stored value).
    pub chat_skill_edits_sent: bool,
    /// "Image generation" (image-generation D9). Tools tab. Off by default.
    pub image_generation: bool,
    /// Whether the submitted form carried the switch. A disabled (unavailable)
    /// switch is not sent, which keeps the stored value.
    pub image_generation_sent: bool,
    /// Progress messages in Discord (`off`/`delete`/`collapse`/`keep`;
    /// discord-progress-feedback D7). Advanced tab.
    pub progress_display: String,
    /// Whether the submitted form carried the field (forms without it keep
    /// the stored value).
    pub progress_display_sent: bool,
    /// The tab a save came from (`section`, design D10); empty for the
    /// full form.
    pub section: String,
    /// The form left the model alone (another tab, or a settings tab that
    /// shows the platform model read-only): the stored model is kept even
    /// if the tenant may no longer choose it.
    pub keep_stored_model: bool,
    /// Whether the submitted form carried `model` / `effort` (the settings
    /// tab leaves them out while they are fixed by the platform,
    /// platform-fixed-model D5).
    pub model_sent: bool,
    pub effort_sent: bool,
}

impl AgentValues {
    /// Parses an `application/x-www-form-urlencoded` body (repeated
    /// `connectors` fields are allowed).
    fn parse(body: &[u8]) -> Self {
        let mut v = Self::default();
        for (k, val) in url::form_urlencoded::parse(body) {
            let val = val.into_owned();
            match k.as_ref() {
                "name" => v.name = val,
                "slug" => v.slug = val,
                "model" => {
                    v.model = val;
                    v.model_sent = true;
                }
                "effort" => {
                    v.effort = val;
                    v.effort_sent = true;
                }
                "instructions" => v.instructions = val,
                "network" => v.network = val,
                "cpus" => v.cpus = val,
                "memory_mb" => v.memory_mb = val,
                "pids" => v.pids = val,
                "from" => v.from = val,
                "section" => v.section = val,
                // A hidden `0` precedes the checkbox's `1`: the last wins.
                "schedule_tools" => {
                    v.schedule_tools = val == "1";
                    v.schedule_tools_sent = true;
                }
                "chat_skill_edits" => {
                    v.chat_skill_edits = val == "1";
                    v.chat_skill_edits_sent = true;
                }
                "image_generation" => {
                    v.image_generation = val == "1";
                    v.image_generation_sent = true;
                }
                "progress_display" => {
                    v.progress_display = val;
                    v.progress_display_sent = true;
                }
                _ => {}
            }
        }
        // On by default (agent-schedules design D4).
        if !v.schedule_tools_sent {
            v.schedule_tools = true;
        }
        // On by default (skill-direct-apply: 允許在聊天中修改技能).
        if !v.chat_skill_edits_sent {
            v.chat_skill_edits = true;
        }
        v
    }

    fn from_record(
        r: &AgentRecord,
        schedule_tools: bool,
        chat_skill_edits: bool,
        image_generation: bool,
        progress_display: ProgressDisplay,
    ) -> Self {
        let d = &r.definition;
        let (cpus, memory_mb, pids) = match d.resources {
            Some(res) => (
                cpus_text(res.cpus),
                res.memory_mb.to_string(),
                res.pids.to_string(),
            ),
            None => Default::default(),
        };
        Self {
            name: d.name.clone(),
            slug: d.slug.to_string(),
            model: d.model.clone(),
            effort: effort_value(d.effort).to_owned(),
            instructions: d.instructions.clone(),
            network: match d.network {
                NetworkMode::None => "none",
                NetworkMode::Egress => "egress",
            }
            .to_owned(),
            cpus,
            memory_mb,
            pids,
            from: String::new(),
            schedule_tools,
            schedule_tools_sent: false,
            chat_skill_edits,
            chat_skill_edits_sent: false,
            image_generation,
            image_generation_sent: false,
            progress_display: progress_display.as_str().to_owned(),
            progress_display_sent: false,
            section: String::new(),
            keep_stored_model: false,
            model_sent: false,
            effort_sent: false,
        }
    }

    /// Takes `tab`'s fields from `posted` and keeps the rest (`self` holds
    /// the stored values). A checkbox of the tab missing from the form is
    /// unchecked; fields of other tabs in the form are ignored.
    fn overlay(mut self, tab: AgentTab, posted: Self) -> Self {
        match tab {
            AgentTab::Settings => {
                self.name = posted.name;
                self.slug = posted.slug;
                // Left out while fixed by the platform: keep the stored ones.
                if posted.model_sent {
                    self.model = posted.model;
                }
                if posted.effort_sent {
                    self.effort = posted.effort;
                }
                self.instructions = posted.instructions;
                self.keep_stored_model = !posted.model_sent;
            }
            AgentTab::Tools => {
                if !posted.network.is_empty() {
                    self.network = posted.network;
                }
                self.schedule_tools = posted.schedule_tools_sent && posted.schedule_tools;
                self.schedule_tools_sent = true;
                self.chat_skill_edits = posted.chat_skill_edits_sent && posted.chat_skill_edits;
                self.chat_skill_edits_sent = true;
                // Unlike the other switches, a missing field keeps the stored
                // value: the switch is not sent while it is unavailable.
                if posted.image_generation_sent {
                    self.image_generation = posted.image_generation;
                    self.image_generation_sent = true;
                }
            }
            AgentTab::Advanced => {
                self.cpus = posted.cpus;
                self.memory_mb = posted.memory_mb;
                self.pids = posted.pids;
                if posted.progress_display_sent {
                    self.progress_display = posted.progress_display;
                    self.progress_display_sent = true;
                }
            }
            AgentTab::Schedules | AgentTab::Google | AgentTab::Github | AgentTab::Skills => {}
        }
        if tab != AgentTab::Settings {
            self.keep_stored_model = true;
        }
        self.section = tab.value().to_owned();
        self
    }
}

/// Validates the form; `current` is the edited agent (for the duplicate-ID
/// check and to keep its enabled state and other connectors).
fn validate(
    ws: &Ws,
    v: &AgentValues,
    current: Option<&AgentRecord>,
    keys: &[KeyProvider],
    errors: &mut FormErrors,
) -> Option<AgentDefinition> {
    let tr = ws.tr();
    let deps = &ws.app.deps;
    let name = v.name.trim().to_owned();
    if name.is_empty() {
        errors.add("name", Message::new("agents-error-name-required"));
    } else if name.chars().count() > NAME_MAX {
        errors.add(
            "name",
            Message::new("agents-error-name-length").num("max", NAME_MAX as i64),
        );
    }
    let slug_raw = v.slug.trim();
    let slug = if slug_raw.is_empty() {
        errors.add("slug", Message::new("agents-error-slug-required"));
        None
    } else {
        match AgentId::new(slug_raw) {
            Ok(id) => {
                let taken = deps
                    .directory
                    .by_slug(ws.tenant.id, &id)
                    .is_some_and(|other| Some(other.key) != current.map(|c| c.key));
                if taken {
                    errors.add(
                        "slug",
                        Message::new("agents-error-slug-taken").text("slug", &id),
                    );
                }
                Some(id)
            }
            Err(_) => {
                errors.add("slug", Message::new("agents-error-slug-format"));
                None
            }
        }
    };
    let model = v.model.trim().to_owned();
    if model.is_empty() {
        errors.add("model", Message::new("agents-error-model-required"));
    } else if !ws.app.model_allowed(&model, keys)
        // Keeping a saved catalog model is allowed: it runs on the platform
        // model until a key for its family is registered (platform-fixed-model).
        // A model the catalog no longer knows must be replaced.
        // Other tabs leave the model alone, whatever it is.
        && !(current.is_some_and(|c| c.definition.model == model)
            && (v.keep_stored_model || deps.models.iter().any(|m| m.id == model)))
    {
        // In the catalog but no key for its family: say which key would let
        // the workspace choose it (platform-fixed-model D5).
        let message = match deps.models.iter().find(|m| m.id == model) {
            Some(m) => Message::new("agents-error-model-no-credential")
                .text("model", &model)
                .text(
                    "provider",
                    match m.family {
                        ModelFamily::Claude => "Anthropic",
                        ModelFamily::OpenAi => "OpenAI",
                    },
                ),
            None => Message::new("agents-error-model-unavailable").text("model", &model),
        };
        errors.add("model", message);
    }
    // An empty value (no radio sent) falls back to the default; anything
    // else must be one of the offered levels.
    if v.progress_display_sent && v.progress_display.parse::<ProgressDisplay>().is_err() {
        errors.add(
            "progress_display",
            Message::new("agents-error-progress-invalid"),
        );
    }
    let raw_effort = v.effort.trim();
    let mut effort = if raw_effort.is_empty() {
        Effort::default()
    } else if let Some(e) = parse_effort(raw_effort) {
        e
    } else {
        errors.add("effort", Message::new("agents-error-effort-invalid"));
        Effort::default()
    };
    // Runs on the platform model use the platform effort: a posted effort
    // is ignored and the stored one kept for when a key is registered
    // (platform-fixed-model D5).
    if !ws.app.has_key_for(&model, keys) {
        effort = current.map_or_else(Effort::default, |c| c.definition.effort);
    }
    let count = v.instructions.chars().count();
    if count > INSTRUCTIONS_MAX {
        errors.add(
            "instructions",
            Message::new("agents-error-instructions-length")
                .text("count", view::grouped(count as u64))
                .text("max", view::grouped(INSTRUCTIONS_MAX as u64)),
        );
    }
    let network = if v.network == "egress" {
        NetworkMode::Egress
    } else {
        NetworkMode::None
    };
    // Connectors are managed only on the "Google services" tab
    // (connectors-to-console D6): saving any form keeps the stored ones,
    // and a new agent has none.
    let connectors: Vec<String> = current
        .map(|c| c.definition.connectors.clone())
        .unwrap_or_default();
    let resources = resources(ws, v, tr, errors);
    if !errors.is_empty() {
        return None;
    }
    Some(AgentDefinition {
        slug: slug?,
        name,
        model,
        effort,
        network,
        instructions: v.instructions.clone(),
        connectors,
        resources: resources?,
        disabled: current.is_some_and(|c| c.definition.disabled),
    })
}

/// The resource override: `Some(None)` when all fields are empty (platform
/// default), `None` when a field is invalid (errors added).
fn resources(
    ws: &Ws,
    v: &AgentValues,
    tr: Tr,
    errors: &mut FormErrors,
) -> Option<Option<ResourceLimits>> {
    let max = ws.app.deps.tenants.max_resources;
    let default = ws.app.deps.directory.config().default_resources;
    let (cpus, memory, pids) = (v.cpus.trim(), v.memory_mb.trim(), v.pids.trim());
    if cpus.is_empty() && memory.is_empty() && pids.is_empty() {
        return Some(None);
    }
    let mut ok = true;
    let over = |errors: &mut FormErrors, field: &str, label_key: &str, max_text: String| {
        errors.add(
            field,
            Message::new("agents-error-resource-max")
                .text("field", tr.t(label_key))
                .text("max", max_text),
        );
    };
    let mut limits = default;
    if !cpus.is_empty() {
        match cpus.parse::<f64>() {
            Ok(c) if c.is_finite() && c > 0.0 => {
                if c > max.cpus {
                    over(errors, "cpus", "agents-field-cpus", cpus_text(max.cpus));
                    ok = false;
                }
                limits.cpus = c;
            }
            _ => {
                errors.add("cpus", Message::new("agents-error-resource-invalid"));
                ok = false;
            }
        }
    }
    if !memory.is_empty() {
        match memory.parse::<u64>() {
            Ok(m) if m > 0 => {
                if m > max.memory_mb {
                    over(
                        errors,
                        "memory_mb",
                        "agents-field-memory",
                        max.memory_mb.to_string(),
                    );
                    ok = false;
                }
                limits.memory_mb = m;
            }
            _ => {
                errors.add("memory_mb", Message::new("agents-error-resource-invalid"));
                ok = false;
            }
        }
    }
    if !pids.is_empty() {
        match pids.parse::<i64>() {
            Ok(p) if p > 0 => {
                if p > max.pids {
                    over(errors, "pids", "agents-field-pids", max.pids.to_string());
                    ok = false;
                }
                limits.pids = p;
            }
            _ => {
                errors.add("pids", Message::new("agents-error-resource-invalid"));
                ok = false;
            }
        }
    }
    ok.then_some(Some(limits))
}

pub struct ModelChoice {
    pub id: String,
    pub label: String,
    pub selected: bool,
}

/// The usable models of one family, for an `<optgroup>`.
pub struct ModelGroup {
    pub label: String,
    pub choices: Vec<ModelChoice>,
}

/// The model select (platform-fixed-model D5): the platform model (with
/// its price) when the tenant has no key for its family, and every model of
/// the families the tenant has a key for, grouped by family. An edited
/// agent's `saved` catalog model that is not a choice (no key for its
/// family) stays offered, marked as pending a key, so saving other fields
/// keeps it. `selected` falls back to the platform model when it is not a
/// choice.
fn model_groups(
    ws: &Ws,
    keys: &[KeyProvider],
    selected: &str,
    saved: Option<&str>,
    tr: Tr,
) -> Vec<ModelGroup> {
    let mut choices: Vec<(&super::ModelOption, Option<ModelSource>)> = ws
        .app
        .model_choices(keys)
        .into_iter()
        .map(|(m, s)| (m, Some(s)))
        .collect();
    if let Some(saved) = saved
        && !choices.iter().any(|(m, _)| m.id == saved)
        && let Some(m) = ws.app.deps.models.iter().find(|m| m.id == saved)
    {
        choices.insert(0, (m, None));
    }
    let selected = if choices.iter().any(|(m, _)| m.id == selected) {
        selected
    } else {
        ws.app.platform_model().model.as_str()
    };
    [ModelFamily::Claude, ModelFamily::OpenAi]
        .into_iter()
        .filter_map(|family| {
            let choices: Vec<ModelChoice> = choices
                .iter()
                .filter(|(m, _)| m.family == family)
                .map(|(m, source)| {
                    let label = match (source, m.platform_price) {
                        (None, _) => tr.t2(
                            "agents-model-saved-pending",
                            "model",
                            &m.id,
                            "provider",
                            super::settings::provider_name(m.family.key_provider()),
                        ),
                        (Some(ModelSource::Platform), Some(p)) => format!(
                            "{} — {}",
                            tr.t1("agents-model-platform", "model", &m.id),
                            tr.t2(
                                "agents-model-price",
                                "input",
                                price_dollars(p.input_per_mtok_micros),
                                "output",
                                price_dollars(p.output_per_mtok_micros),
                            )
                        ),
                        (Some(ModelSource::Platform), None) => {
                            tr.t1("agents-model-platform", "model", &m.id)
                        }
                        (Some(ModelSource::Workspace), _) => {
                            tr.t1("agents-model-workspace-key", "model", &m.id)
                        }
                    };
                    ModelChoice {
                        selected: m.id == selected,
                        id: m.id.clone(),
                        label,
                    }
                })
                .collect();
            (!choices.is_empty()).then(|| ModelGroup {
                label: tr.t(match family {
                    ModelFamily::Claude => "agents-model-family-claude",
                    ModelFamily::OpenAi => "agents-model-family-openai",
                }),
                choices,
            })
        })
        .collect()
}

/// How the settings tab shows the model and effort of a stored agent
/// (platform-fixed-model D5).
pub struct ModelLock {
    /// The tenant has no key at all: the platform model, shown read-only
    /// (no `model` field is sent).
    pub model: Option<String>,
    /// The agent runs with platform credentials: the platform effort,
    /// shown read-only (no `effort` field is sent).
    pub effort: Option<String>,
    /// Why they are fixed and how to choose freely.
    pub note: Option<String>,
    /// The stored model differs from the one runs use: when it applies.
    pub stored: Option<String>,
}

fn model_lock(
    ws: &Ws,
    d: &agents_store::AgentDefinition,
    keys: &[KeyProvider],
    tr: Tr,
) -> ModelLock {
    let effective = ws.app.effective(&d.model, d.effort, keys);
    let platform = !effective.tenant_key;
    let stored = (effective.model != d.model).then(|| {
        let provider = ws
            .app
            .deps
            .models
            .iter()
            .find(|m| m.id == d.model)
            .map(|m| super::settings::provider_name(m.family.key_provider()));
        match provider {
            Some(p) => tr.t2(
                "agents-model-stored-pending",
                "model",
                &d.model,
                "provider",
                p,
            ),
            None => tr.t1("agents-model-stored-retired", "model", &d.model),
        }
    });
    ModelLock {
        model: keys.is_empty().then(|| effective.model.to_owned()),
        effort: platform.then(|| {
            tr.t1(
                "agents-effort-platform",
                "level",
                effort_label(effective.effort, tr),
            )
        }),
        note: platform.then(|| tr.t("agents-model-platform-note")),
        stored,
    }
}

pub struct EffortChoice {
    pub value: &'static str,
    pub title: String,
    pub hint: String,
    pub checked: bool,
}

// ----- the agent page: header and tabs -------------------------------------------

/// The tabs of the agent page (console-visual-redesign D10). Each has its
/// own URL; settings, tools and advanced each have their own form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentTab {
    Settings,
    Tools,
    /// Google Drive and Google Calendar (connectors-to-console); shown only
    /// when the platform offers at least one of them.
    Google,
    /// The agent's GitHub connection and repos (github-connector D9); shown
    /// only when `[github]` is configured.
    Github,
    Schedules,
    /// The agent's skills, their history and restores (skill-direct-apply D7).
    Skills,
    Advanced,
}

impl AgentTab {
    const ALL: [Self; 7] = [
        Self::Settings,
        Self::Tools,
        Self::Google,
        Self::Github,
        Self::Schedules,
        Self::Skills,
        Self::Advanced,
    ];

    /// The tab's URL after `/agents/{agent}`.
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Settings => "",
            Self::Tools => "/tools",
            Self::Google => "/google",
            Self::Github => "/github",
            Self::Schedules => "/schedules",
            Self::Skills => "/skills",
            Self::Advanced => "/advanced",
        }
    }

    fn label_key(self) -> &'static str {
        match self {
            Self::Settings => "agents-tab-settings",
            Self::Tools => "agents-tab-tools",
            Self::Google => "agents-tab-google",
            Self::Github => "agents-tab-github",
            Self::Schedules => "agents-tab-schedules",
            Self::Skills => "agents-tab-skills",
            Self::Advanced => "agents-tab-advanced",
        }
    }

    /// The form value naming the tab (`section`, `back`).
    pub fn value(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Tools => "tools",
            Self::Google => "google",
            Self::Github => "github",
            Self::Schedules => "schedules",
            Self::Skills => "skills",
            Self::Advanced => "advanced",
        }
    }

    /// The tab a save's `section` names; the schedules tab has no agent
    /// form, and anything else means the full form.
    fn section(raw: &str) -> Option<Self> {
        match raw {
            "settings" => Some(Self::Settings),
            "tools" => Some(Self::Tools),
            "advanced" => Some(Self::Advanced),
            _ => None,
        }
    }

    /// Where a disable / enable `back` returns to (`edit` is the settings
    /// tab, as older forms send it); anything else is the agent list.
    fn back(raw: &str) -> Option<Self> {
        match raw {
            "edit" | "settings" => Some(Self::Settings),
            "tools" => Some(Self::Tools),
            "google" => Some(Self::Google),
            "github" => Some(Self::Github),
            "schedules" => Some(Self::Schedules),
            "skills" => Some(Self::Skills),
            "advanced" => Some(Self::Advanced),
            _ => None,
        }
    }
}

/// The Google connectors when the "Google services" tab is shown: the
/// platform offers Google Drive or Google Calendar.
pub(crate) fn google_tab(ws: &Ws) -> Option<std::sync::Arc<dyn super::GoogleConnectors>> {
    ws.app
        .deps
        .google
        .clone()
        .filter(|g| g.drive_available() || g.calendar_available())
}

/// One link of the tab bar.
pub struct TabLink {
    pub href: String,
    pub label: String,
    pub current: bool,
    /// Pending proposals (schedules tab).
    pub count: usize,
}

/// The header shared by every tab: the stored values, not the form's.
pub struct AgentHead {
    pub name: String,
    pub slug: String,
    pub status_class: &'static str,
    pub status: String,
    pub model: String,
    pub effort: String,
    pub cost: String,
    pub created: String,
    pub disabled: bool,
    /// The current tab's value (the enable form's `back`).
    pub tab: &'static str,
    pub tabs: Vec<TabLink>,
}

/// Loads the header of `r`'s page; `pending` is the agent's pending
/// proposal count when the caller already has it.
pub(crate) async fn agent_head(
    ws: &Ws,
    r: &AgentRecord,
    tab: AgentTab,
    pending: Option<usize>,
) -> Result<AgentHead, Box<Response>> {
    let tr = ws.tr();
    let d = &r.definition;
    let key_infos = match ws.store().model_keys().await {
        Ok(k) => k,
        Err(e) => return Err(Box::new(ws.internal_error(&e).await)),
    };
    let keys: Vec<KeyProvider> = key_infos.iter().map(|k| k.provider).collect();
    let now = ws.app.now();
    let cost = match ws
        .store()
        .usage_by_agent(
            agents_store::usage::month_start(now),
            agents_store::usage::next_month_start(now),
        )
        .await
    {
        Ok(u) => u
            .iter()
            .find(|u| u.agent_key == r.key)
            .map_or(0, |u| u.summary.cost_micros),
        Err(e) => return Err(Box::new(ws.internal_error(&e).await)),
    };
    let pending = match pending {
        Some(n) => n,
        None => match schedules::pending_count(ws, &d.slug).await {
            Ok(n) => n,
            Err(e) => return Err(Box::new(ws.internal_error(&e).await)),
        },
    };
    let (status_class, key) = if d.disabled {
        ("idle", "agents-status-disabled")
    } else if ws.app.invalid_key_for(&d.model, &key_infos).is_some() {
        ("bad", "agents-status-key-invalid")
    } else {
        ("ok", "agents-status-active")
    };
    let effective = ws.app.effective(&d.model, d.effort, &keys);
    let base = ws.url(&format!("/agents/{}", d.slug));
    let google = google_tab(ws).is_some();
    let github = super::github::github_tab(ws).is_some();
    Ok(AgentHead {
        name: d.name.clone(),
        slug: d.slug.to_string(),
        status_class,
        status: tr.t(key),
        // What runs use (platform-fixed-model D5).
        model: effective.model.to_owned(),
        effort: tr.t1(
            "agents-head-effort",
            "level",
            effort_label(effective.effort, tr),
        ),
        cost: tr.t1("agents-head-cost", "amount", view::usd(cost)),
        created: tr.t1("agents-meta-created", "date", view::date(r.created_at)),
        disabled: d.disabled,
        tab: tab.value(),
        tabs: AgentTab::ALL
            .iter()
            .filter(|t| google || **t != AgentTab::Google)
            .filter(|t| github || **t != AgentTab::Github)
            .map(|t| TabLink {
                href: format!("{base}{}", t.suffix()),
                label: tr.t(t.label_key()),
                current: *t == tab,
                count: match t {
                    AgentTab::Schedules => pending,
                    _ => 0,
                },
            })
            .collect(),
    })
}

#[derive(Template)]
#[template(path = "console/agent_settings.html")]
pub struct AgentSettingsPage {
    pub shell: Shell,
    pub ws_url: String,
    pub head: AgentHead,
    pub action: String,
    pub v: AgentValues,
    pub errors: FormErrors,
    pub models: Vec<ModelGroup>,
    pub efforts: Vec<EffortChoice>,
    pub lock: ModelLock,
    pub name_hint: String,
    pub instructions_hint: String,
}

#[derive(Template)]
#[template(path = "console/agent_tools.html")]
pub struct AgentToolsPage {
    pub shell: Shell,
    pub ws_url: String,
    pub head: AgentHead,
    pub action: String,
    pub v: AgentValues,
    pub errors: FormErrors,
    /// The platform disabled internet access (egress probe failed).
    pub egress_unavailable: bool,
    pub image: ImageToggleView,
}

/// The image generation switch of the tools tab (image-generation D9).
pub struct ImageToggleView {
    pub enabled: bool,
    pub available: bool,
    /// Why the switch is disabled (empty when available).
    pub reason: String,
    /// On, usable, but the agent has not authorized Google Drive.
    pub needs_drive: bool,
    pub google_url: String,
}

impl AgentToolsPage {
    pub fn egress(&self) -> bool {
        self.v.network == "egress"
    }
}

#[derive(Template)]
#[template(path = "console/agent_advanced.html")]
pub struct AgentAdvancedPage {
    pub shell: Shell,
    pub ws_url: String,
    pub head: AgentHead,
    pub action: String,
    pub v: AgentValues,
    pub errors: FormErrors,
    pub cpus_default: String,
    pub memory_default: String,
    pub pids_default: String,
    pub cpus_hint: String,
    pub memory_hint: String,
    pub pids_hint: String,
    pub progress: Vec<ProgressChoice>,
}

pub struct ProgressChoice {
    pub value: &'static str,
    pub title: String,
    pub hint: String,
    pub checked: bool,
}

const PROGRESS: [(ProgressDisplay, &str, &str); 4] = [
    (
        ProgressDisplay::Off,
        "agents-progress-off",
        "agents-progress-off-hint",
    ),
    (
        ProgressDisplay::Delete,
        "agents-progress-delete",
        "agents-progress-delete-hint",
    ),
    (
        ProgressDisplay::Collapse,
        "agents-progress-collapse",
        "agents-progress-collapse-hint",
    ),
    (
        ProgressDisplay::Keep,
        "agents-progress-keep",
        "agents-progress-keep-hint",
    ),
];

fn progress_choices(selected: &str, tr: Tr) -> Vec<ProgressChoice> {
    let sel = selected.parse::<ProgressDisplay>().unwrap_or_default();
    PROGRESS
        .iter()
        .map(|(p, title, hint)| ProgressChoice {
            value: p.as_str(),
            title: tr.t(title),
            hint: tr.t(hint),
            checked: *p == sel,
        })
        .collect()
}

#[derive(Template)]
#[template(path = "console/agent_schedules.html")]
pub struct AgentSchedulesPage {
    pub shell: Shell,
    pub ws_url: String,
    pub head: AgentHead,
    /// Always empty (the shared header shows the error summary).
    pub errors: FormErrors,
    pub s: SchedulesSection,
}

fn effort_choices(selected: &str, tr: Tr) -> Vec<EffortChoice> {
    let effort = parse_effort(selected).unwrap_or_default();
    EFFORTS
        .iter()
        .map(|(e, value, title, hint)| EffortChoice {
            value,
            title: tr.t(title),
            hint: tr.t(hint),
            checked: *e == effort,
        })
        .collect()
}

fn name_hint(tr: Tr) -> String {
    tr.n("agents-field-name-hint", "max", NAME_MAX)
}

fn instructions_hint(tr: Tr) -> String {
    tr.t1(
        "agents-field-instructions-hint",
        "max",
        view::grouped(INSTRUCTIONS_MAX as u64),
    )
}

/// Renders one tab of `r`'s page with the form values `v`.
async fn render_tab(
    ws: &Ws,
    status: StatusCode,
    tab: AgentTab,
    r: &AgentRecord,
    v: AgentValues,
    errors: FormErrors,
) -> Response {
    let tr = ws.tr();
    let deps = &ws.app.deps;
    // The schedules tab already loads the pending proposals.
    let section = if tab == AgentTab::Schedules {
        let Some(spec) = find(ws, r.definition.slug.as_str()) else {
            return ws.not_found().await;
        };
        match schedules::section(ws, &spec).await {
            Ok(s) => Some(s),
            Err(e) => return ws.internal_error(&e).await,
        }
    } else {
        None
    };
    let head = match agent_head(ws, r, tab, section.as_ref().map(|s| s.pending.len())).await {
        Ok(h) => h,
        Err(resp) => return *resp,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("agents", &st).await;
    let ws_url = ws.url("");
    let action = ws.url(&format!("/agents/{}", r.definition.slug));
    match (tab, section) {
        (AgentTab::Schedules, Some(s)) => render(
            status,
            &AgentSchedulesPage {
                shell,
                ws_url,
                head,
                errors,
                s,
            },
        ),
        (AgentTab::Tools, _) => {
            let image = match image_view(ws, r, v.image_generation).await {
                Ok(i) => i,
                Err(e) => return ws.internal_error(&e).await,
            };
            render(
                status,
                &AgentToolsPage {
                    shell,
                    ws_url,
                    head,
                    action,
                    v,
                    errors,
                    egress_unavailable: deps.egress.egress_status().is_unavailable(),
                    image,
                },
            )
        }
        (AgentTab::Advanced, _) => {
            let max = deps.tenants.max_resources;
            let default = deps.directory.config().default_resources;
            let hint =
                |d: String, m: String| tr.t2("agents-resource-default-max", "default", d, "max", m);
            render(
                status,
                &AgentAdvancedPage {
                    shell,
                    ws_url,
                    head,
                    action,
                    progress: progress_choices(&v.progress_display, tr),
                    v,
                    errors,
                    cpus_default: cpus_text(default.cpus),
                    memory_default: default.memory_mb.to_string(),
                    pids_default: default.pids.to_string(),
                    cpus_hint: hint(cpus_text(default.cpus), cpus_text(max.cpus)),
                    memory_hint: hint(default.memory_mb.to_string(), max.memory_mb.to_string()),
                    pids_hint: hint(default.pids.to_string(), max.pids.to_string()),
                },
            )
        }
        _ => {
            let keys = match ws.key_providers().await {
                Ok(k) => k,
                Err(e) => return ws.internal_error(&e).await,
            };
            render(
                status,
                &AgentSettingsPage {
                    shell,
                    ws_url,
                    head,
                    action,
                    models: model_groups(ws, &keys, &v.model, Some(&r.definition.model), tr),
                    efforts: effort_choices(&v.effort, tr),
                    lock: model_lock(ws, &r.definition, &keys, tr),
                    name_hint: name_hint(tr),
                    instructions_hint: instructions_hint(tr),
                    v,
                    errors,
                },
            )
        }
    }
}

// ----- create -------------------------------------------------------------------

#[derive(Template)]
#[template(path = "console/agent_new.html")]
pub struct AgentNewPage {
    pub shell: Shell,
    pub ws_url: String,
    pub v: AgentValues,
    pub errors: FormErrors,
    pub models: Vec<ModelGroup>,
    pub name_hint: String,
    pub instructions_hint: String,
}

/// The short create form (console-visual-redesign D11).
async fn render_new(ws: &Ws, status: StatusCode, v: AgentValues, errors: FormErrors) -> Response {
    let tr = ws.tr();
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let keys = match ws.key_providers().await {
        Ok(k) => k,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("agents", &st).await;
    render(
        status,
        &AgentNewPage {
            shell,
            ws_url: ws.url(""),
            models: model_groups(ws, &keys, &v.model, None, tr),
            name_hint: name_hint(tr),
            instructions_hint: instructions_hint(tr),
            v,
            errors,
        },
    )
}

#[derive(Deserialize)]
pub(crate) struct NewQuery {
    #[serde(default)]
    from: String,
}

/// `GET /console/w/{ws}/agents/new`: name, ID, model and instructions only.
pub(crate) async fn new_form(ws: Ws, Query(q): Query<NewQuery>) -> Response {
    let v = AgentValues {
        model: ws.app.platform_model().model.clone(),
        effort: "medium".into(),
        network: "none".into(),
        schedule_tools: true,
        chat_skill_edits: true,
        from: if q.from == "setup" {
            q.from
        } else {
            String::new()
        },
        ..Default::default()
    };
    render_new(&ws, StatusCode::OK, v, FormErrors::default()).await
}

/// `POST /console/w/{ws}/agents`. Fields the form did not send take the
/// defaults (medium effort, no network, no connectors, schedule tools on,
/// platform resources); a full form is still accepted.
pub(crate) async fn create(ws: Ws, RawForm(body): RawForm) -> Response {
    let v = AgentValues::parse(&body);
    let mut errors = FormErrors::default();
    let keys = match ws.key_providers().await {
        Ok(k) => k,
        Err(e) => return ws.internal_error(&e).await,
    };
    let Some(def) = validate(&ws, &v, None, &keys, &mut errors) else {
        return render_new(&ws, StatusCode::UNPROCESSABLE_ENTITY, v, errors).await;
    };
    match ws.app.deps.directory.create(ws.tenant.id, def).await {
        Ok(spec) => {
            if v.schedule_tools_sent
                && !v.schedule_tools
                && let Err(e) = ws.store().set_schedule_tools_enabled(spec.key, false).await
            {
                return ws.internal_error(&e).await;
            }
            if v.chat_skill_edits_sent
                && !v.chat_skill_edits
                && let Err(e) = ws
                    .store()
                    .set_chat_skill_edits_enabled(spec.key, false)
                    .await
            {
                return ws.internal_error(&e).await;
            }
            changed(&ws, spec.key).await;
            let flash = Flash::success(
                Message::new("agents-flash-created")
                    .text("name", &spec.name)
                    .text("slug", &spec.id),
            );
            let target = if v.from == "setup" {
                "/setup#bind".to_owned()
            } else {
                format!("/agents/{}", spec.id)
            };
            ws.redirect_with(&target, flash).await
        }
        Err(DirectoryError::Store(StoreError::SlugTaken(id))) => {
            errors.add(
                "slug",
                Message::new("agents-error-slug-taken").text("slug", &id),
            );
            render_new(&ws, StatusCode::UNPROCESSABLE_ENTITY, v, errors).await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}

// ----- edit (the tabs) ------------------------------------------------------------

pub(crate) async fn record(ws: &Ws, slug: &str) -> Result<Option<AgentRecord>, StoreError> {
    let Some(spec) = find(ws, slug) else {
        return Ok(None);
    };
    ws.store().agent_record(spec.key).await
}

async fn stored_progress_display(ws: &Ws, key: AgentKey) -> Result<ProgressDisplay, StoreError> {
    Ok(ws
        .store()
        .progress_display(key)
        .await?
        .unwrap_or(ProgressDisplay::Delete))
}

async fn stored_chat_skill_edits(ws: &Ws, key: AgentKey) -> Result<bool, StoreError> {
    Ok(ws
        .store()
        .chat_skill_edits_enabled(key)
        .await?
        .unwrap_or(true))
}

async fn stored_image_generation(ws: &Ws, key: AgentKey) -> Result<bool, StoreError> {
    Ok(ws
        .store()
        .image_generation_enabled(key)
        .await?
        .unwrap_or(false))
}

/// Whether image generation can be turned on in this workspace right now
/// (the rule shared with the runner, image-generation D9).
async fn image_availability(ws: &Ws) -> Result<Result<(), ImageUnavailable>, StoreError> {
    let deps = &ws.app.deps;
    let tenant_has_openai_key = ws.key_providers().await?.contains(&KeyProvider::OpenAi);
    Ok(image_generation_availability(
        deps.gdrive_enabled,
        deps.image_platform_key,
        tenant_has_openai_key,
    ))
}

async fn image_view(
    ws: &Ws,
    r: &AgentRecord,
    enabled: bool,
) -> Result<ImageToggleView, StoreError> {
    let tr = ws.tr();
    let availability = image_availability(ws).await?;
    let reason = match availability {
        Ok(()) => String::new(),
        Err(ImageUnavailable::NoPlatformDrive) => tr.t("agents-image-unavailable-no-drive"),
        Err(ImageUnavailable::NoCredential) => tr.t("agents-image-unavailable-no-key"),
    };
    let mut needs_drive = false;
    if enabled
        && availability.is_ok()
        && let Some(google) = google_tab(ws)
        && google.drive_available()
        && let Some(spec) = find(ws, r.definition.slug.as_str())
    {
        // A failing status read is not worth a broken tab: skip the hint.
        needs_drive = google
            .drive_state(&spec, &super::google::DriveListQuery::default())
            .await
            .is_ok_and(|s| !(s.enabled && s.connected));
    }
    Ok(ImageToggleView {
        enabled,
        available: availability.is_ok(),
        reason,
        needs_drive,
        google_url: ws.url(&format!("/agents/{}/google", r.definition.slug)),
    })
}

async fn stored_schedule_tools(ws: &Ws, key: AgentKey) -> Result<bool, StoreError> {
    Ok(ws
        .store()
        .schedule_tools_enabled(key)
        .await?
        .unwrap_or(true))
}

/// Shows `tab` of the agent `slug` with its stored values.
pub(crate) async fn show_tab(ws: &Ws, slug: &str, tab: AgentTab) -> Response {
    let r = match record(ws, slug).await {
        Ok(Some(r)) => r,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let tools = match stored_schedule_tools(ws, r.key).await {
        Ok(t) => t,
        Err(e) => return ws.internal_error(&e).await,
    };
    let progress = match stored_progress_display(ws, r.key).await {
        Ok(p) => p,
        Err(e) => return ws.internal_error(&e).await,
    };
    let chat_skill_edits = match stored_chat_skill_edits(ws, r.key).await {
        Ok(t) => t,
        Err(e) => return ws.internal_error(&e).await,
    };
    let image_generation = match stored_image_generation(ws, r.key).await {
        Ok(t) => t,
        Err(e) => return ws.internal_error(&e).await,
    };
    // A stored model the tenant may no longer choose is not an error: runs
    // use the platform model until a key is registered (platform-fixed-model
    // D5), and the tab says so.
    let v = AgentValues::from_record(&r, tools, chat_skill_edits, image_generation, progress);
    render_tab(ws, StatusCode::OK, tab, &r, v, FormErrors::default()).await
}

/// `GET /console/w/{ws}/agents/{agent}`: the settings tab.
pub(crate) async fn edit(ws: Ws, Path((_, slug)): Path<(String, String)>) -> Response {
    show_tab(&ws, &slug, AgentTab::Settings).await
}

/// `GET /console/w/{ws}/agents/{agent}/tools`.
pub(crate) async fn tools(ws: Ws, Path((_, slug)): Path<(String, String)>) -> Response {
    show_tab(&ws, &slug, AgentTab::Tools).await
}

/// `GET /console/w/{ws}/agents/{agent}/advanced`.
pub(crate) async fn advanced(ws: Ws, Path((_, slug)): Path<(String, String)>) -> Response {
    show_tab(&ws, &slug, AgentTab::Advanced).await
}

/// `POST /console/w/{ws}/agents/{agent}`. With `section` (`settings`,
/// `tools`, `advanced`) only that tab's fields change and the rest keep
/// their stored values (design D10); without it every field is taken from
/// the form, as before the tabs.
pub(crate) async fn save(
    ws: Ws,
    Path((_, slug)): Path<(String, String)>,
    RawForm(body): RawForm,
) -> Response {
    let r = match record(&ws, &slug).await {
        Ok(Some(r)) => r,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let posted = AgentValues::parse(&body);
    let section = AgentTab::section(&posted.section);
    let stored_tools = match stored_schedule_tools(&ws, r.key).await {
        Ok(t) => t,
        Err(e) => return ws.internal_error(&e).await,
    };
    let stored_progress = match stored_progress_display(&ws, r.key).await {
        Ok(p) => p,
        Err(e) => return ws.internal_error(&e).await,
    };
    let stored_chat_skill_edits = match stored_chat_skill_edits(&ws, r.key).await {
        Ok(t) => t,
        Err(e) => return ws.internal_error(&e).await,
    };
    let stored_image = match stored_image_generation(&ws, r.key).await {
        Ok(t) => t,
        Err(e) => return ws.internal_error(&e).await,
    };
    let v = match section {
        Some(tab) => AgentValues::from_record(
            &r,
            stored_tools,
            stored_chat_skill_edits,
            stored_image,
            stored_progress,
        )
        .overlay(tab, posted),
        None => {
            let mut v = posted;
            if !v.progress_display_sent {
                v.progress_display = stored_progress.as_str().to_owned();
            }
            if !v.schedule_tools_sent {
                v.schedule_tools = stored_tools;
            }
            if !v.chat_skill_edits_sent {
                v.chat_skill_edits = stored_chat_skill_edits;
            }
            if !v.image_generation_sent {
                v.image_generation = stored_image;
            }
            v
        }
    };
    let tab = section.unwrap_or(AgentTab::Settings);
    let mut errors = FormErrors::default();
    // Turning image generation on needs it to be available; turning it off
    // (or leaving it as stored) is always allowed.
    if v.image_generation_sent && v.image_generation && !stored_image {
        match image_availability(&ws).await {
            Ok(Ok(())) => {}
            Ok(Err(why)) => {
                let key = match why {
                    ImageUnavailable::NoPlatformDrive => "agents-image-unavailable-no-drive",
                    ImageUnavailable::NoCredential => "agents-image-unavailable-no-key",
                };
                errors.add("image_generation", Message::new(key));
                let mut v = v;
                v.image_generation = stored_image;
                return render_tab(
                    &ws,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    AgentTab::Tools,
                    &r,
                    v,
                    errors,
                )
                .await;
            }
            Err(e) => return ws.internal_error(&e).await,
        }
    }
    let keys = match ws.key_providers().await {
        Ok(k) => k,
        Err(e) => return ws.internal_error(&e).await,
    };
    let Some(def) = validate(&ws, &v, Some(&r), &keys, &mut errors) else {
        return render_tab(&ws, StatusCode::UNPROCESSABLE_ENTITY, tab, &r, v, errors).await;
    };
    match ws.app.deps.directory.update(ws.tenant.id, r.key, def).await {
        Ok(Some(spec)) => {
            if v.schedule_tools_sent
                && let Err(e) = ws
                    .store()
                    .set_schedule_tools_enabled(spec.key, v.schedule_tools)
                    .await
            {
                return ws.internal_error(&e).await;
            }
            if v.chat_skill_edits_sent
                && let Err(e) = ws
                    .store()
                    .set_chat_skill_edits_enabled(spec.key, v.chat_skill_edits)
                    .await
            {
                return ws.internal_error(&e).await;
            }
            if v.image_generation_sent
                && let Err(e) = ws
                    .store()
                    .set_image_generation_enabled(spec.key, v.image_generation)
                    .await
            {
                return ws.internal_error(&e).await;
            }
            if v.progress_display_sent
                && let Ok(p) = v.progress_display.parse::<ProgressDisplay>()
                && let Err(e) = ws.store().set_progress_display(spec.key, p).await
            {
                return ws.internal_error(&e).await;
            }
            changed(&ws, spec.key).await;
            ws.redirect_with(
                &format!("/agents/{}{}", spec.id, tab.suffix()),
                Flash::success(Message::new("agents-flash-saved")),
            )
            .await
        }
        Ok(None) => ws.not_found().await,
        Err(DirectoryError::Store(StoreError::SlugTaken(id))) => {
            errors.add(
                "slug",
                Message::new("agents-error-slug-taken").text("slug", &id),
            );
            render_tab(&ws, StatusCode::UNPROCESSABLE_ENTITY, tab, &r, v, errors).await
        }
        Err(e) => ws.internal_error(&e).await,
    }
}

#[derive(Deserialize)]
pub(crate) struct ToggleForm {
    /// A tab (`settings`, `tools`, `schedules`, `advanced`; `edit` is the
    /// settings tab) to return to instead of the list.
    #[serde(default)]
    back: String,
}

async fn set_disabled(ws: Ws, slug: &str, back: &str, disabled: bool) -> Response {
    let Some(spec) = find(&ws, slug) else {
        return ws.not_found().await;
    };
    match ws
        .app
        .deps
        .directory
        .set_disabled(ws.tenant.id, spec.key, disabled)
        .await
    {
        Ok(true) => {
            changed(&ws, spec.key).await;
            let key = if disabled {
                "agents-flash-disabled"
            } else {
                "agents-flash-enabled"
            };
            let target = match AgentTab::back(back) {
                Some(tab) => format!("/agents/{}{}", spec.id, tab.suffix()),
                None => "/agents".to_owned(),
            };
            ws.redirect_with(
                &target,
                Flash::success(Message::new(key).text("name", &spec.name)),
            )
            .await
        }
        Ok(false) => ws.not_found().await,
        Err(e) => ws.internal_error(&e).await,
    }
}

/// `POST /console/w/{ws}/agents/{agent}/disable`.
pub(crate) async fn disable(
    ws: Ws,
    Path((_, slug)): Path<(String, String)>,
    axum::Form(form): axum::Form<ToggleForm>,
) -> Response {
    set_disabled(ws, &slug, &form.back, true).await
}

/// `POST /console/w/{ws}/agents/{agent}/enable`.
pub(crate) async fn enable(
    ws: Ws,
    Path((_, slug)): Path<(String, String)>,
    axum::Form(form): axum::Form<ToggleForm>,
) -> Response {
    set_disabled(ws, &slug, &form.back, false).await
}

// ----- delete -------------------------------------------------------------------

#[derive(Template)]
#[template(path = "console/agent_delete.html")]
pub struct DeletePage {
    pub shell: Shell,
    pub ws_url: String,
    pub name: String,
    pub slug: String,
    pub bindings: usize,
    pub schedules: usize,
    pub errors: FormErrors,
    pub confirm: String,
}

async fn delete_view(
    ws: &Ws,
    spec: &AgentSpec,
    status: StatusCode,
    errors: FormErrors,
    confirm: String,
) -> Response {
    let ts = ws.store();
    let bindings = match ts.list_channel_bindings(spec.key).await {
        Ok(b) => b.len(),
        Err(e) => return ws.internal_error(&e).await,
    };
    let schedules = match ts.list_schedules(spec.key).await {
        Ok(s) => s.len(),
        Err(e) => return ws.internal_error(&e).await,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("agents", &st).await;
    render(
        status,
        &DeletePage {
            shell,
            ws_url: ws.url(""),
            name: spec.name.clone(),
            slug: spec.id.to_string(),
            bindings,
            schedules,
            errors,
            confirm,
        },
    )
}

/// `GET /console/w/{ws}/agents/{agent}/delete`.
pub(crate) async fn delete_page(ws: Ws, Path((_, slug)): Path<(String, String)>) -> Response {
    let Some(spec) = find(&ws, &slug) else {
        return ws.not_found().await;
    };
    delete_view(
        &ws,
        &spec,
        StatusCode::OK,
        FormErrors::default(),
        String::new(),
    )
    .await
}

#[derive(Deserialize)]
pub(crate) struct DeleteForm {
    #[serde(default)]
    confirm: String,
}

/// `POST /console/w/{ws}/agents/{agent}/delete`: deletes when the typed ID
/// matches exactly (surrounding spaces ignored).
pub(crate) async fn delete(
    ws: Ws,
    Path((_, slug)): Path<(String, String)>,
    axum::Form(form): axum::Form<DeleteForm>,
) -> Response {
    let Some(spec) = find(&ws, &slug) else {
        return ws.not_found().await;
    };
    if form.confirm.trim() != spec.id.as_str() {
        let mut errors = FormErrors::default();
        errors.add(
            "confirm",
            Message::new("agents-delete-error-mismatch").text("slug", &spec.id),
        );
        return delete_view(
            &ws,
            &spec,
            StatusCode::UNPROCESSABLE_ENTITY,
            errors,
            form.confirm,
        )
        .await;
    }
    match ws.app.deps.directory.delete(ws.tenant.id, spec.key).await {
        Ok(true) => {
            changed(&ws, spec.key).await;
            tracing::info!(tenant = %ws.tenant.id, agent = %spec.key, "console deleted agent");
            ws.redirect_with(
                "/agents",
                Flash::success(Message::new("agents-flash-deleted").text("name", &spec.name)),
            )
            .await
        }
        Ok(false) => ws.not_found().await,
        Err(e) => ws.internal_error(&e).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_in_dollars() {
        assert_eq!(price_dollars(15_000_000), "15");
        assert_eq!(price_dollars(3_500_000), "3.5");
        assert_eq!(price_dollars(800_000), "0.8");
        assert_eq!(price_dollars(1_250_000), "1.25");
    }

    #[test]
    fn form_parsing_ignores_connectors() {
        let v = AgentValues::parse(b"name=A+B&slug=w&connectors=other&connectors=gdrive&cpus=1.5");
        assert_eq!(v.name, "A B");
        // Connectors are set on the Google services tab only (connectors-to-console).
        let _ = &v;
        assert_eq!(v.cpus, "1.5");
    }

    #[test]
    fn cpus_shown_with_one_decimal() {
        assert_eq!(cpus_text(1.0), "1.0");
        assert_eq!(cpus_text(1.5), "1.5");
    }
}
