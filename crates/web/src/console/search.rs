//! Console search (console-search change): a registry of the workspace's
//! settings pages, matched by name or alias in every console language.
//!
//! The search page (`GET .../search?q=`) works without JavaScript; the
//! Cmd/Ctrl+K dialog (`static/search.js`) asks `GET .../search.json?q=` for
//! the same results, so both always agree.

use askama::Template;
use axum::extract::RawQuery;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use unicode_normalization::UnicodeNormalization;

use super::i18n::{Lang, Tr};
use super::session::ReqCtx;
use super::view::{Shell, render};
use super::workspace::Ws;

/// Most results shown for one query.
pub const MAX_RESULTS: usize = 20;

/// Longest query considered (characters); the rest is ignored.
const MAX_QUERY_CHARS: usize = 100;

/// Where an entry lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// A page (or a section of a page) of the workspace.
    Workspace,
    /// A tab of every agent of the workspace; `{agent}` in the path is the
    /// agent's id.
    Agent,
    /// A page of the signed-in user rather than of a workspace; the path is
    /// absolute (starts with `/console/`).
    Account,
}

/// One searchable settings page.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    /// Stable id of the entry (unique; used by tests and by later changes
    /// that look entries up).
    pub key: &'static str,
    pub scope: Scope,
    /// Path below `/console/w/{ws}`; may end with a `#fragment`.
    pub path: &'static str,
    /// Message id of the entry's name.
    pub label: &'static str,
    /// Message id of the comma-separated aliases.
    pub aliases: &'static str,
    /// Message id of the location shown under the name.
    pub location: &'static str,
}

const fn ws(
    key: &'static str,
    path: &'static str,
    label: &'static str,
    aliases: &'static str,
    location: &'static str,
) -> Entry {
    Entry {
        key,
        scope: Scope::Workspace,
        path,
        label,
        aliases,
        location,
    }
}

const fn agent(
    key: &'static str,
    path: &'static str,
    label: &'static str,
    aliases: &'static str,
) -> Entry {
    Entry {
        key,
        scope: Scope::Agent,
        path,
        label,
        aliases,
        location: "nav-agents",
    }
}

/// Every searchable page, in display order for equally good matches.
/// Confirmation pages (delete, remove) are deliberately not listed.
pub const ENTRIES: &[Entry] = &[
    ws(
        "overview",
        "",
        "nav-overview",
        "search-alias-overview",
        "search-location-workspace",
    ),
    ws(
        "setup",
        "/setup",
        "nav-setup",
        "search-alias-setup",
        "search-location-workspace",
    ),
    ws(
        "agents",
        "/agents",
        "nav-agents",
        "search-alias-agents",
        "search-location-workspace",
    ),
    ws(
        "agent-new",
        "/agents/new",
        "search-item-agent-new",
        "search-alias-agent-new",
        "nav-agents",
    ),
    ws(
        "bot",
        "/bot",
        "nav-bot",
        "search-alias-bot",
        "search-location-workspace",
    ),
    ws(
        "servers",
        "/servers",
        "nav-servers",
        "search-alias-servers",
        "search-location-workspace",
    ),
    ws(
        "roles",
        "/servers#roles-h",
        "roles-title",
        "search-alias-roles",
        "nav-servers",
    ),
    ws(
        "usage",
        "/usage",
        "nav-usage",
        "search-alias-usage",
        "search-location-workspace",
    ),
    ws(
        "members",
        "/members",
        "nav-members",
        "search-alias-members",
        "search-location-workspace",
    ),
    ws(
        "settings",
        "/settings",
        "nav-settings",
        "search-alias-settings",
        "search-location-workspace",
    ),
    ws(
        "model-keys",
        "/settings#model-keys",
        "settings-keys-title",
        "search-alias-model-keys",
        "nav-settings",
    ),
    ws(
        "default-agent",
        "/settings#default-agent",
        "settings-dm-title",
        "search-alias-default-agent",
        "nav-settings",
    ),
    // Only for a `shared` mode workspace (shared-discord-bot; see `run`).
    ws(
        "discord-install",
        "/servers#install",
        "search-item-discord-install",
        "search-alias-discord-install",
        "nav-servers",
    ),
    // Only for users with two or more `shared` mode workspaces they own.
    Entry {
        key: "dm-workspace",
        scope: Scope::Account,
        path: "/console/workspaces#dm-workspace",
        label: "workspaces-dm-title",
        aliases: "search-alias-dm-workspace",
        location: "search-location-account",
    },
    // The signed-in person's two-step verification (console-totp-2fa).
    Entry {
        key: "account-mfa",
        scope: Scope::Account,
        path: "/console/account#mfa",
        label: "account-mfa-title",
        aliases: "search-alias-account-mfa",
        location: "search-location-account",
    },
    // The signed-in person's billing account (billing-accounts).
    Entry {
        key: "account-billing",
        scope: Scope::Account,
        path: "/console/account/billing",
        label: "billing-title",
        aliases: "search-alias-billing",
        location: "search-location-account",
    },
    agent(
        "agent-settings",
        "/agents/{agent}",
        "agents-tab-settings",
        "search-alias-agent-settings",
    ),
    agent(
        "agent-tools",
        "/agents/{agent}/tools",
        "agents-tab-tools",
        "search-alias-agent-tools",
    ),
    // Only when the platform offers Google Drive or Calendar (see `run`).
    agent(
        "agent-google",
        "/agents/{agent}/google",
        "agents-tab-google",
        "search-alias-agent-google",
    ),
    // Only when `[github]` is configured (see `run`).
    agent(
        "agent-github",
        "/agents/{agent}/github",
        "agents-tab-github",
        "search-alias-agent-github",
    ),
    agent(
        "agent-schedules",
        "/agents/{agent}/schedules",
        "agents-tab-schedules",
        "search-alias-agent-schedules",
    ),
    agent(
        "agent-skills",
        "/agents/{agent}/skills",
        "agents-tab-skills",
        "search-alias-agent-skills",
    ),
    agent(
        "agent-advanced",
        "/agents/{agent}/advanced",
        "agents-tab-advanced",
        "search-alias-agent-advanced",
    ),
];

/// An agent of the workspace, as far as search needs it.
#[derive(Debug, Clone)]
pub struct AgentRef {
    pub id: String,
    pub name: String,
}

/// One search result, translated for the current language.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Hit {
    pub label: String,
    pub location: String,
    pub href: String,
}

/// Results of one query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Results {
    pub hits: Vec<Hit>,
    /// More entries matched than [`MAX_RESULTS`].
    pub truncated: bool,
}

/// NFKC plus lowercase, with runs of whitespace collapsed to one space.
pub fn normalize(s: &str) -> String {
    let folded: String = s.nfkc().collect::<String>().to_lowercase();
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The query's keywords (normalized, empty for a blank query).
fn keywords(query: &str) -> (String, Vec<String>) {
    let bounded: String = query.chars().take(MAX_QUERY_CHARS).collect();
    let q = normalize(&bounded);
    let words = q
        .split(' ')
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect();
    (q, words)
}

/// The entry's name in every language, normalized.
fn names(entry: &Entry) -> Vec<String> {
    Lang::ALL
        .into_iter()
        .map(|l| normalize(&Tr::new(l).t(entry.label)))
        .collect()
}

/// The entry's aliases in every language, normalized.
fn aliases(entry: &Entry) -> Vec<String> {
    Lang::ALL
        .into_iter()
        .flat_map(|l| {
            Tr::new(l)
                .t(entry.aliases)
                .split([',', '、', '，'])
                .map(normalize)
                .filter(|a| !a.is_empty())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// How well `q` matches: 2 exact name, 1 name prefix, 0 other.
fn rank(q: &str, names: &[String], agent: Option<&AgentRef>) -> u8 {
    let mut variants: Vec<String> = names.to_vec();
    if let Some(a) = agent {
        let agent_name = normalize(&a.name);
        for n in names {
            variants.push(format!("{agent_name} {n}"));
            variants.push(format!("{n} {agent_name}"));
        }
    }
    if variants.iter().any(|v| v == q) {
        2
    } else if variants.iter().any(|v| v.starts_with(q)) {
        1
    } else {
        0
    }
}

/// Searches `entries` (agent entries expanded for `agents`) for `query`,
/// translated into `tr`'s language. `ws_url` is `/console/w/{ws}`.
pub fn search(
    entries: &[Entry],
    agents: &[AgentRef],
    query: &str,
    tr: Tr,
    ws_url: &str,
) -> Results {
    let (q, words) = keywords(query);
    if words.is_empty() {
        return Results::default();
    }
    // (rank, entry index, agent sort name, hit)
    let mut found: Vec<(u8, usize, String, Hit)> = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let names = names(entry);
        let aliases = aliases(entry);
        let base: Vec<&String> = names.iter().chain(aliases.iter()).collect();
        let label = tr.t(entry.label);
        let location = tr.t(entry.location);
        match entry.scope {
            Scope::Workspace | Scope::Account => {
                if words
                    .iter()
                    .all(|w| base.iter().any(|t| t.contains(w.as_str())))
                {
                    found.push((
                        rank(&q, &names, None),
                        i,
                        String::new(),
                        Hit {
                            label: label.clone(),
                            location: location.clone(),
                            href: if entry.scope == Scope::Account {
                                entry.path.to_owned()
                            } else {
                                format!("{ws_url}{}", entry.path)
                            },
                        },
                    ));
                }
            }
            Scope::Agent => {
                for a in agents {
                    let agent_name = normalize(&a.name);
                    let agent_id = normalize(&a.id);
                    let matches = words.iter().all(|w| {
                        base.iter().any(|t| t.contains(w.as_str()))
                            || agent_name.contains(w.as_str())
                            || agent_id.contains(w.as_str())
                    });
                    if matches {
                        found.push((
                            rank(&q, &names, Some(a)),
                            i,
                            agent_name.clone(),
                            Hit {
                                label: tr.t2("search-item-agent", "tab", &label, "agent", &a.name),
                                location: location.clone(),
                                href: format!("{ws_url}{}", entry.path.replace("{agent}", &a.id)),
                            },
                        ));
                    }
                }
            }
        }
    }
    found.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    let truncated = found.len() > MAX_RESULTS;
    Results {
        hits: found
            .into_iter()
            .take(MAX_RESULTS)
            .map(|(_, _, _, h)| h)
            .collect(),
        truncated,
    }
}

// ----- handlers -----------------------------------------------------------------

/// The `q` parameter of a raw query string (lenient: malformed is empty).
fn query_param(raw: Option<&str>) -> String {
    raw.and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "q")
            .map(|(_, v)| v.into_owned())
    })
    .unwrap_or_default()
}

fn agents_of(ws: &Ws) -> Vec<AgentRef> {
    ws.app
        .deps
        .directory
        .list(ws.tenant.id)
        .into_iter()
        .map(|a| AgentRef {
            id: a.id.to_string(),
            name: a.name.clone(),
        })
        .collect()
}

/// Entries that exist only in some situations.
#[derive(Debug, Clone, Copy, Default)]
struct Conditional {
    /// The workspace is shown in `shared` mode: "Join Discord".
    shared: bool,
    /// The user has the direct-message workspace selector.
    dm_workspace: bool,
}

async fn conditional(ws: &Ws) -> Result<Conditional, agents_store::StoreError> {
    let shared = super::workspace::shared_state(&ws.app, ws.tenant.id)
        .await?
        .is_some();
    let dm_workspace = super::workspaces::dm_choice(&ws.app, &ws.session.user_id, &ws.memberships)
        .await?
        .is_some();
    Ok(Conditional {
        shared,
        dm_workspace,
    })
}

fn run(ws: &Ws, q: &str, cond: Conditional) -> Results {
    // The "Google services" tab exists only when the platform offers Google
    // Drive or Google Calendar (connectors-to-console).
    let google = super::agents::google_tab(ws).is_some();
    let github = super::github::github_tab(ws).is_some();
    let entries: Vec<Entry> = ENTRIES
        .iter()
        .filter(|e| match e.key {
            "agent-google" => google,
            "agent-github" => github,
            "discord-install" => cond.shared,
            "dm-workspace" => cond.dm_workspace,
            _ => true,
        })
        .copied()
        .collect();
    search(&entries, &agents_of(ws), q, ws.tr(), &ws.url(""))
}

#[derive(Template)]
#[template(path = "console/search.html")]
struct SearchPage {
    shell: Shell,
    q: String,
    results: Results,
    /// Other workspaces of the user (id, name), offered when nothing matched.
    others: Vec<(String, String)>,
}

/// `GET /console/w/{ws}/search?q=`.
pub(crate) async fn page(ws: Ws, RawQuery(query): RawQuery) -> Response {
    let q = query_param(query.as_deref());
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let cond = match conditional(&ws).await {
        Ok(c) => c,
        Err(e) => return ws.internal_error(&e).await,
    };
    let results = run(&ws, &q, cond);
    let shell = ws.shell("search", &st).await;
    let others = shell
        .ws
        .as_ref()
        .map(|w| w.others.clone())
        .unwrap_or_default();
    render(
        StatusCode::OK,
        &SearchPage {
            shell,
            q,
            results,
            others,
        },
    )
}

#[derive(Serialize)]
struct JsonResults {
    hits: Vec<Hit>,
    truncated: bool,
}

/// `GET /console/w/{ws}/search.json?q=`: the same results as the page, for
/// the Cmd/Ctrl+K dialog. Not signed in → 401 (no login redirect).
pub(crate) async fn json(
    ctx: ReqCtx,
    ws: Result<Ws, Response>,
    RawQuery(query): RawQuery,
) -> Response {
    if ctx.session().is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let ws = match ws {
        Ok(ws) => ws,
        Err(resp) => return resp,
    };
    let cond = match conditional(&ws).await {
        Ok(c) => c,
        Err(e) => return ws.internal_error(&e).await,
    };
    let results = run(&ws, &query_param(query.as_deref()), cond);
    (
        [(header::CACHE_CONTROL, "no-store")],
        axum::Json(JsonResults {
            hits: results.hits,
            truncated: results.truncated,
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS: &str = "/console/w/t1";

    fn agents() -> Vec<AgentRef> {
        vec![
            AgentRef {
                id: "marketing".into(),
                name: "行銷助理".into(),
            },
            AgentRef {
                id: "support".into(),
                name: "客服助理".into(),
            },
        ]
    }

    fn hrefs(r: &Results) -> Vec<&str> {
        r.hits.iter().map(|h| h.href.as_str()).collect()
    }

    fn find(q: &str, lang: Lang) -> Results {
        search(ENTRIES, &agents(), q, Tr::new(lang), WS)
    }

    #[test]
    fn every_entry_is_named_in_every_language() {
        for l in Lang::ALL {
            let tr = Tr::new(l);
            for e in ENTRIES {
                for key in [e.label, e.aliases, e.location] {
                    let text = tr.t(key);
                    assert!(!text.is_empty() && text != key, "{key} in {}", l.code());
                }
            }
        }
    }

    #[test]
    fn entries_have_unique_keys_and_relative_paths() {
        let mut keys: Vec<&str> = ENTRIES.iter().map(|e| e.key).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), ENTRIES.len());
        for e in ENTRIES {
            assert!(e.path.is_empty() || e.path.starts_with('/'), "{}", e.key);
            assert_eq!(
                e.scope == Scope::Account,
                e.path.starts_with("/console/"),
                "{}",
                e.key
            );
            assert!(
                !e.path.contains("delete") && !e.path.contains("remove"),
                "{}",
                e.key
            );
            assert_eq!(
                e.scope == Scope::Agent,
                e.path.contains("{agent}"),
                "{}",
                e.key
            );
        }
    }

    #[test]
    fn blank_query_finds_nothing() {
        for q in ["", "   ", "\t"] {
            assert_eq!(find(q, Lang::En), Results::default(), "{q:?}");
        }
    }

    #[test]
    fn agent_tab_by_agent_and_tab_name() {
        let r = find("行銷助理 排程", Lang::ZhHant);
        assert_eq!(hrefs(&r), vec!["/console/w/t1/agents/marketing/schedules"]);
        assert_eq!(r.hits[0].label, "排程 - 行銷助理");
    }

    #[test]
    fn every_keyword_must_match() {
        let r = find("行銷 設定", Lang::ZhHant);
        assert!(
            hrefs(&r).contains(&"/console/w/t1/agents/marketing"),
            "{r:?}"
        );
        assert!(!hrefs(&r).iter().any(|h| h.contains("/support")), "{r:?}");
    }

    #[test]
    fn case_and_width_do_not_matter() {
        let upper = find("API Key", Lang::En);
        assert!(hrefs(&upper).contains(&"/console/w/t1/settings#model-keys"));
        assert_eq!(find("api key", Lang::En), upper);
        assert_eq!(find("ＡＰＩ　ＫＥＹ", Lang::En), upper);
    }

    #[test]
    fn names_of_other_languages_match_and_show_in_the_current_one() {
        let r = find("排程", Lang::En);
        assert!(r.hits.len() >= 2, "{r:?}");
        assert!(
            r.hits.iter().any(|h| h.label == "Schedules - 行銷助理"),
            "{r:?}"
        );
        let r = find("スケジュール", Lang::ZhHant);
        assert!(r.hits.iter().any(|h| h.label == "排程 - 客服助理"), "{r:?}");
    }

    #[test]
    fn aliases_match() {
        let r = find("bot token", Lang::En);
        assert!(hrefs(&r).contains(&"/console/w/t1/bot"), "{r:?}");
    }

    #[test]
    fn agent_id_matches() {
        let r = find("support advanced", Lang::En);
        assert_eq!(hrefs(&r), vec!["/console/w/t1/agents/support/advanced"]);
    }

    #[test]
    fn exact_name_ranks_first() {
        let r = find("usage", Lang::En);
        assert_eq!(r.hits[0].href, "/console/w/t1/usage", "{r:?}");
        let r = find("settings", Lang::En);
        assert_eq!(r.hits[0].href, "/console/w/t1/settings", "{r:?}");
    }

    #[test]
    fn no_confirmation_pages() {
        for q in ["delete", "remove", "刪除", "移除"] {
            let r = find(q, Lang::En);
            assert!(
                r.hits
                    .iter()
                    .all(|h| !h.href.contains("/delete") && !h.href.contains("/remove")),
                "{q}: {r:?}"
            );
        }
    }

    #[test]
    fn results_are_capped() {
        let many: Vec<AgentRef> = (0..30)
            .map(|i| AgentRef {
                id: format!("a{i}"),
                name: format!("Agent {i}"),
            })
            .collect();
        let r = search(ENTRIES, &many, "agent", Tr::new(Lang::En), WS);
        assert_eq!(r.hits.len(), MAX_RESULTS);
        assert!(r.truncated);
    }

    // shared-discord-bot 3.6: "加入 Discord" and "私訊工作區" are searchable
    // by name and alias in every language.
    #[test]
    fn join_discord_entry_by_name_and_alias() {
        for (q, lang) in [
            ("加入 Discord", Lang::ZhHant),
            ("join discord", Lang::En),
            ("一鍵安裝", Lang::En),
            ("invite bot", Lang::En),
            ("Discord に追加", Lang::Ja),
        ] {
            let r = find(q, lang);
            assert!(
                hrefs(&r).contains(&"/console/w/t1/servers#install"),
                "{q}: {r:?}"
            );
        }
        let r = find("加入 Discord", Lang::ZhHant);
        assert_eq!(r.hits[0].href, "/console/w/t1/servers#install", "{r:?}");
        assert_eq!(r.hits[0].label, "加入 Discord");
    }

    #[test]
    fn dm_workspace_entry_is_absolute() {
        for (q, lang) in [
            ("私訊工作區", Lang::ZhHant),
            ("DM workspace", Lang::En),
            ("direct message", Lang::En),
            ("私訊", Lang::Ja),
        ] {
            let r = find(q, lang);
            assert!(
                hrefs(&r).contains(&"/console/workspaces#dm-workspace"),
                "{q}: {r:?}"
            );
        }
        let r = find("私訊工作區", Lang::ZhHant);
        assert_eq!(r.hits[0].label, "私訊工作區");
        assert_eq!(
            r.hits[0].location,
            Tr::new(Lang::ZhHant).t("search-location-account")
        );
    }

    #[test]
    fn two_step_verification_is_found_on_the_account_page() {
        for (q, lang) in [
            ("兩步", Lang::ZhHant),
            ("兩步驟驗證", Lang::ZhHant),
            ("復原碼", Lang::ZhHant),
            ("2FA", Lang::En),
            ("two-step", Lang::En),
            ("authenticator", Lang::En),
            ("2 段階", Lang::Ja),
            ("TOTP", Lang::Ja),
        ] {
            let r = find(q, lang);
            assert!(hrefs(&r).contains(&"/console/account#mfa"), "{q}: {r:?}");
        }
        let r = find("兩步驟驗證", Lang::ZhHant);
        assert_eq!(r.hits[0].label, "兩步驟驗證");
        assert_eq!(
            r.hits[0].location,
            Tr::new(Lang::ZhHant).t("search-location-account")
        );
    }

    #[test]
    fn unknown_agent_finds_nothing() {
        assert!(find("nobody-here", Lang::En).hits.is_empty());
    }
}
