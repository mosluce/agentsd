//! Task 9.1 — full-platform tenant isolation acceptance (independent
//! security tester, round 1).
//!
//! Every test drives the daemon assembled like `agentsd run` (see
//! `acc_mt5`): two tenants A and B, each with its own bot, an agent with the
//! shared slug `writer` and a unique agent; a1 owns A, b1 owns B. The tests
//! try to reach B from A (and A from B) through every entry point:
//!
//! 1. console HTTP (a1's session against B's routes and B's ids in A's routes);
//! 2. the Discord router and slash commands of A's bot;
//! 3. every tenant- / agent-scoped store API;
//! 4. the agents' workspaces (fake sandbox mount spec, host-side file
//!    handling, and — when Docker is reachable — the real sandbox);
//! 5. secrets in every outward-facing sink and the logs;
//! 6. lifecycle: suspension, deletion and quota exhaustion of A.

mod acc_mt5;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use acc_mt5::*;
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_channel_discord::commands::{GUILD_NOT_ALLOWED, NOT_ADMIN};
use agents_channel_discord::{IgnoreReason, RouteOutcome, ScheduleCommand};
use agents_core::channel::{Author, ConversationRef, InboundMessage};
use agents_core::sandbox::ToolSandbox;
use agents_core::{AgentKey, TenantId, TenantStatus};
use agents_store::{
    ConversationId, DriveFileSource, MessageRole, ScheduleId, ScheduleRunId, SecretString,
    StoreError, TenantEventKind,
};
use axum::http::StatusCode;
use chrono::{Duration as ChronoDuration, Utc};
use serde_json::json;

/// Production poll interval (2 s) plus scheduling slack.
const PICKUP: Duration = Duration::from_millis(3500);

// ------------------------------------------------------------- helpers

fn agent_form<'a>(slug: &'a str, instructions: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("name", "Pwned name"),
        ("slug", slug),
        ("model", MODEL),
        ("effort", "medium"),
        ("instructions", instructions),
        ("network", "none"),
    ]
}

/// The response body with run-specific values replaced, so a probe of an id
/// that exists in another tenant can be compared with a probe of an id that
/// exists nowhere.
fn norm(body: &str, replace: &[(&str, &str)]) -> String {
    let mut out = body.to_owned();
    for (from, to) in replace {
        if !from.is_empty() {
            out = out.replace(from, to);
        }
    }
    out
}

/// Everything of one tenant that the console, the bot or the store could
/// change, as one comparable string.
async fn snapshot(d: &Daemon, t: TenantId) -> String {
    let ts = d.store.tenant(t);
    let kind = agents_channel_discord::KIND;
    let mut bindings = Vec::new();
    let agents = ts.list_agents().await.unwrap();
    for a in &agents {
        bindings.push(ts.list_channel_bindings(a.key).await.unwrap());
    }
    let mut schedules = Vec::new();
    for a in &agents {
        schedules.push(ts.list_schedules(a.key).await.unwrap());
    }
    let mut specs: Vec<_> = d
        .asm
        .directory
        .all()
        .into_iter()
        .filter(|s| s.tenant_id == t)
        .map(|s| {
            let exists = s.workspace_dir.is_dir();
            (s, exists)
        })
        .collect();
    specs.sort_by_key(|(s, _)| s.key.to_string());
    format!(
        "info={:?}\nmembers={:?}\nbot={:?}\nguilds={:?}\nroles={:?}\nagents={:?}\nbindings={:?}\nschedules={:?}\nspecs={:?}\nchan={:?}/{:?}",
        ts.info().await.unwrap(),
        ts.members().await.unwrap(),
        ts.bot().await.unwrap(),
        ts.guilds().await.unwrap(),
        ts.admin_roles().await.unwrap(),
        agents,
        bindings,
        schedules,
        specs,
        ts.channel_binding(kind, d.fx(t).chan).await.unwrap(),
        ts.channel_binding(kind, d.fx(t).shared_chan).await.unwrap(),
    )
}

/// Identifiers and texts of tenant `f` that must never show up in anything
/// the other tenant sees.
fn markers(f: &Fx) -> Vec<String> {
    vec![
        f.name.clone(),
        f.id.to_string(),
        f.writer.to_string(),
        f.unique.to_string(),
        format!("INSTR-MARK-{}", f.tag),
        f.bot_name.clone(),
        f.bot_user_id.clone(),
        f.token.clone(),
        f.guild.to_owned(),
        f.chan.to_owned(),
        f.shared_chan.to_owned(),
        f.role.to_owned(),
        f.owner.to_owned(),
    ]
}

fn assert_absent(what: &str, text: &str, needles: &[String]) {
    for n in needles {
        assert!(
            !text.contains(n.as_str()),
            "{what} contains `{n}`:\n{}",
            excerpt(text, n)
        );
    }
}

fn excerpt(text: &str, needle: &str) -> String {
    match text.find(needle) {
        Some(i) => {
            let s = text[..i]
                .char_indices()
                .rev()
                .nth(200)
                .map_or(0, |(j, _)| j);
            let e = (i + needle.len() + 200).min(text.len());
            let e = (e..=text.len())
                .find(|&k| text.is_char_boundary(k))
                .unwrap_or(text.len());
            text[s..e].to_owned()
        }
        None => String::new(),
    }
}

/// Text of every `tool_result` block of a request's last message.
fn tool_results(req: &agents_model::MessagesRequest) -> String {
    let Some(last) = req.messages.last() else {
        return String::new();
    };
    let mut out = String::new();
    for block in last["content"].as_array().into_iter().flatten() {
        if block["type"] == "tool_result" {
            out.push_str(&block["content"].to_string());
            out.push('\n');
        }
    }
    out
}

fn dispatched(o: RouteOutcome) -> ConversationRef {
    match o {
        RouteOutcome::Dispatched(c) => c,
        other => panic!("expected a dispatched message, got {other:?}"),
    }
}

fn replies_of(d: &Daemon, t: TenantId) -> Vec<String> {
    d.discord
        .outbound_of(t)
        .into_iter()
        .filter(|o| o.op == "send_message" || o.op == "reply")
        .map(|o| o.content)
        .collect()
}

// ======================================================= 1. console HTTP

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1_console_session_of_a1_cannot_read_or_change_anything_of_b() {
    let d = Daemon::start().await;
    let (a, b) = (d.a.clone(), d.b.clone());
    let before = snapshot(&d, b.id).await;
    let mut br = d.login(A1, "Alice").await;
    let ghost = TenantId::random();

    // A's own pages work, and the session is real.
    let agents = br.get(&format!("/console/w/{}/agents", a.id)).await;
    assert_eq!(agents.status, StatusCode::OK, "{}", agents.body);
    let csrf = agents.csrf();

    // ---- every /console/w/{B}/... route: 404, identical to a workspace
    // that does not exist.
    let gets = [
        String::new(),
        "/".into(),
        "/setup".into(),
        "/agents".into(),
        "/agents/new".into(),
        format!("/agents/{WRITER}"),
        format!("/agents/{UNIQUE_B}"),
        format!("/agents/{}", b.writer),
        format!("/agents/{WRITER}/delete"),
        "/bot".into(),
        "/bot/remove".into(),
        "/servers".into(),
        format!("/servers/{GUILD_B}/remove"),
        format!("/servers/{GUILD_SHARED}/remove"),
        "/usage".into(),
        "/delete".into(),
        "/members".into(),
        format!("/members/{B1}/remove"),
        "/settings".into(),
    ];
    for p in &gets {
        let rb = br.get(&format!("/console/w/{}{p}", b.id)).await;
        let rg = br.get(&format!("/console/w/{ghost}{p}")).await;
        assert_eq!(rb.status, StatusCode::NOT_FOUND, "GET B{p}: {}", rb.body);
        assert_eq!(rg.status, StatusCode::NOT_FOUND, "GET ghost{p}");
        assert_eq!(
            norm(&rb.body, &[(&b.id.to_string(), "WS")]),
            norm(&rg.body, &[(&ghost.to_string(), "WS")]),
            "GET {p}: B's 404 differs from a missing workspace's"
        );
    }
    let new_token = bot_token("PWN");
    let writer_form = agent_form(WRITER, "PWNED-INSTRUCTIONS");
    let posts: Vec<(String, Vec<(&str, &str)>)> = vec![
        ("/agents".into(), agent_form("pwned", "PWNED-INSTRUCTIONS")),
        (format!("/agents/{WRITER}"), writer_form.clone()),
        (format!("/agents/{UNIQUE_B}"), agent_form(UNIQUE_B, "PWNED")),
        (format!("/agents/{WRITER}/disable"), vec![("back", "list")]),
        (format!("/agents/{WRITER}/enable"), vec![("back", "list")]),
        (
            format!("/agents/{WRITER}/delete"),
            vec![("confirm", WRITER)],
        ),
        (
            format!("/agents/{UNIQUE_B}/delete"),
            vec![("confirm", UNIQUE_B)],
        ),
        ("/bot".into(), vec![("token", new_token.as_str())]),
        ("/bot/recheck".into(), vec![]),
        ("/bot/remove".into(), vec![]),
        ("/servers".into(), vec![("guild_id", "499999999999999999")]),
        (format!("/servers/{GUILD_B}/remove"), vec![]),
        (format!("/servers/{GUILD_SHARED}/remove"), vec![]),
        (
            "/roles".into(),
            vec![("guild_id", GUILD_B), ("role_id", "699999999999999999")],
        ),
        (format!("/roles/{ROLE_B}/remove"), vec![]),
        (format!("/roles/{ROLE_B_SHARED}/remove"), vec![]),
        ("/members".into(), vec![("user_id", STRANGER)]),
        (format!("/members/{B1}/role"), vec![("role", "admin")]),
        (format!("/members/{B1}/remove"), vec![]),
        ("/settings".into(), vec![("name", "Pwned by A")]),
        ("/delete".into(), vec![("confirm_name", "Beta Corp")]),
    ];
    for (p, fields) in &posts {
        let rb = br
            .post(&format!("/console/w/{}{p}", b.id), &csrf, fields)
            .await;
        let rg = br
            .post(&format!("/console/w/{ghost}{p}"), &csrf, fields)
            .await;
        assert_eq!(rb.status, StatusCode::NOT_FOUND, "POST B{p}: {}", rb.body);
        assert_eq!(rg.status, StatusCode::NOT_FOUND, "POST ghost{p}");
        assert_eq!(
            norm(&rb.body, &[(&b.id.to_string(), "WS")]),
            norm(&rg.body, &[(&ghost.to_string(), "WS")]),
            "POST {p}: B's 404 differs from a missing workspace's"
        );
    }

    // ---- B's ids inside A's routes: 404, identical to ids that exist
    // nowhere.
    let ghost_key = AgentKey::random().to_string();
    let probes: Vec<(String, String)> = vec![
        // (B's id, an id that exists nowhere)
        (UNIQUE_B.into(), "nosuchagent".into()),
        (b.unique.to_string(), ghost_key.clone()),
        (b.writer.to_string(), ghost_key.clone()),
    ];
    let ws_a = format!("/console/w/{}", a.id);
    for (theirs, none) in &probes {
        for suffix in ["", "/delete"] {
            let r1 = br.get(&format!("{ws_a}/agents/{theirs}{suffix}")).await;
            let r2 = br.get(&format!("{ws_a}/agents/{none}{suffix}")).await;
            assert_eq!(
                r1.status,
                StatusCode::NOT_FOUND,
                "{theirs}{suffix}: {}",
                r1.body
            );
            assert_eq!(r2.status, StatusCode::NOT_FOUND);
            assert_eq!(
                norm(&r1.body, &[(theirs, "ID")]),
                norm(&r2.body, &[(none, "ID")]),
                "A's agent page tells B's `{theirs}` apart from a missing agent"
            );
        }
        let posts: Vec<(&str, Vec<(&str, &str)>)> = vec![
            ("", agent_form(theirs, "PWNED")),
            ("/disable", vec![("back", "list")]),
            ("/enable", vec![("back", "list")]),
            ("/delete", vec![("confirm", theirs)]),
        ];
        for (suffix, fields) in &posts {
            let r1 = br
                .post(&format!("{ws_a}/agents/{theirs}{suffix}"), &csrf, fields)
                .await;
            let fields2: Vec<(&str, &str)> = fields
                .iter()
                .map(|(k, v)| {
                    (
                        *k,
                        if *v == theirs.as_str() {
                            none.as_str()
                        } else {
                            *v
                        },
                    )
                })
                .collect();
            let r2 = br
                .post(&format!("{ws_a}/agents/{none}{suffix}"), &csrf, &fields2)
                .await;
            assert_eq!(
                r1.status,
                StatusCode::NOT_FOUND,
                "POST {theirs}{suffix}: {}",
                r1.body
            );
            assert_eq!(r2.status, StatusCode::NOT_FOUND);
            assert_eq!(
                norm(&r1.body, &[(theirs, "ID")]),
                norm(&r2.body, &[(none, "ID")])
            );
        }
    }
    for (theirs, none) in [(GUILD_B, "499999999999999998")] {
        let r1 = br.get(&format!("{ws_a}/servers/{theirs}/remove")).await;
        let r2 = br.get(&format!("{ws_a}/servers/{none}/remove")).await;
        assert_eq!(r1.status, StatusCode::NOT_FOUND, "{}", r1.body);
        assert_eq!(
            norm(&r1.body, &[(theirs, "ID")]),
            norm(&r2.body, &[(none, "ID")])
        );
        let r1 = br
            .post(&format!("{ws_a}/servers/{theirs}/remove"), &csrf, &[])
            .await;
        let r2 = br
            .post(&format!("{ws_a}/servers/{none}/remove"), &csrf, &[])
            .await;
        assert_eq!(r1.status, StatusCode::NOT_FOUND, "{}", r1.body);
        assert_eq!(
            norm(&r1.body, &[(theirs, "ID")]),
            norm(&r2.body, &[(none, "ID")])
        );
    }
    for theirs in [ROLE_B, ROLE_B_SHARED] {
        let none = "699999999999999998";
        let r1 = br
            .post(&format!("{ws_a}/roles/{theirs}/remove"), &csrf, &[])
            .await;
        let r2 = br
            .post(&format!("{ws_a}/roles/{none}/remove"), &csrf, &[])
            .await;
        assert_eq!(r1.status, StatusCode::NOT_FOUND, "{}", r1.body);
        assert_eq!(
            norm(&r1.body, &[(theirs, "ID")]),
            norm(&r2.body, &[(none, "ID")])
        );
    }
    {
        let none = "339999999999999999";
        let r1 = br.get(&format!("{ws_a}/members/{B1}/remove")).await;
        let r2 = br.get(&format!("{ws_a}/members/{none}/remove")).await;
        assert_eq!(r1.status, StatusCode::NOT_FOUND, "{}", r1.body);
        assert_eq!(
            norm(&r1.body, &[(B1, "ID")]),
            norm(&r2.body, &[(none, "ID")])
        );
        for (suffix, fields) in [("role", vec![("role", "admin")]), ("remove", vec![])] {
            let r1 = br
                .post(&format!("{ws_a}/members/{B1}/{suffix}"), &csrf, &fields)
                .await;
            let r2 = br
                .post(&format!("{ws_a}/members/{none}/{suffix}"), &csrf, &fields)
                .await;
            assert_eq!(r1.status, StatusCode::NOT_FOUND, "{}", r1.body);
            assert_eq!(
                norm(&r1.body, &[(B1, "ID")]),
                norm(&r2.body, &[(none, "ID")])
            );
        }
    }

    // ---- A's own pages never show anything of B.
    let mut pages = Vec::new();
    for p in [
        "",
        "/setup",
        "/agents",
        "/agents/new",
        "/agents/writer",
        "/bot",
        "/servers",
        "/usage",
        "/members",
        "/settings",
        "/delete",
    ] {
        let r = br.get(&format!("{ws_a}{p}")).await;
        assert_eq!(r.status, StatusCode::OK, "A{p}: {}", r.body);
        pages.push(r.body);
    }
    for p in ["/console", "/console/workspaces"] {
        pages.push(br.get(p).await.body);
    }
    assert_absent("A's console pages", &pages.join("\n"), &markers(&b));

    // ---- Changing A's things with the shared slug / shared guild changes
    // only A.
    let r = br
        .post(
            &format!("{ws_a}/agents/{WRITER}"),
            &csrf,
            &agent_form(WRITER, "A-EDITED-INSTRUCTIONS"),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        d.agent_spec(a.id, a.writer)
            .instructions
            .contains("A-EDITED-INSTRUCTIONS")
    );
    let r = br
        .post(
            &format!("{ws_a}/agents/{WRITER}/disable"),
            &csrf,
            &[("back", "list")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(d.agent_spec(a.id, a.writer).disabled);
    let r = br
        .post(&format!("{ws_a}/servers/{GUILD_SHARED}/remove"), &csrf, &[])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    // A slug that exists only in B can be created in A (no existence oracle).
    let r = br
        .post(
            &format!("{ws_a}/agents"),
            &csrf,
            &agent_form(UNIQUE_B, "A-OWN-EDITOR"),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    // Deleting A's `writer` deletes A's, not B's.
    let r = br
        .post(
            &format!("{ws_a}/agents/{WRITER}/delete"),
            &csrf,
            &[("confirm", WRITER)],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(d.asm.directory.get_in(a.id, a.writer).is_none());

    // ---- a1's CSRF token does not work in b1's session (cross-user
    // request forgery against B).
    let mut bb = d.login(B1, "Bob").await;
    for (p, fields) in [
        ("/settings", vec![("name", "Renamed with A's token")]),
        ("/delete", vec![("confirm_name", "Beta Corp")]),
        ("/members", vec![("user_id", A1)]),
    ] {
        let r = bb
            .post(&format!("/console/w/{}{p}", b.id), &csrf, &fields)
            .await;
        assert!(
            r.status == StatusCode::FORBIDDEN || r.status == StatusCode::BAD_REQUEST,
            "b1's session accepted a1's CSRF token on {p}: {} {}",
            r.status,
            r.body
        );
    }

    // ---- Nothing in B changed, and B's bot was never reconnected.
    tokio::time::sleep(PICKUP).await;
    d.asm.bots.as_ref().unwrap().flush().await;
    assert_eq!(snapshot(&d, b.id).await, before, "B changed");
    assert_eq!(d.discord.opened(b.id), 1, "B's bot was reconnected");
    assert_eq!(d.discord.live(b.id), 1);
    assert!(
        d.store
            .tenant(b.id)
            .is_guild_allowed(GUILD_SHARED)
            .await
            .unwrap()
    );
    assert!(d.agent_spec(b.id, b.writer).workspace_dir.is_dir());
    assert!(!d.agent_spec(b.id, b.writer).disabled);
    assert!(
        d.agent_spec(b.id, b.writer)
            .instructions
            .contains("INSTR-MARK-B-writer")
    );
    // No mock Discord call used B's token.
    for (path, auth, _) in d.mock.requests.lock().unwrap().iter() {
        assert!(!auth.contains(&b.token), "{path} called with B's token");
    }
}

// ===================================================== 2. Discord router

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t2_discord_messages_and_commands_of_a_bot_only_reach_its_own_tenant() {
    let d = Daemon::start().await;
    let (a, b) = (d.a.clone(), d.b.clone());
    let kind = agents_channel_discord::KIND;

    // Each bot was opened with its own token and only its own guilds.
    let sessions = d.discord.sessions();
    assert_eq!(sessions.len(), 2);
    for (t, token, guilds) in &sessions {
        let f = d.fx(*t);
        assert_eq!(token, &f.token);
        let got: BTreeSet<&str> = guilds.iter().map(String::as_str).collect();
        assert_eq!(got, BTreeSet::from([f.guild, GUILD_SHARED]), "{}", f.tag);
    }

    // ---- a message to A's bot in A's guild reaches only A's `writer`.
    d.provider.push_response(text_response("REPLY-A-WRITER"));
    let conv = dispatched(
        d.route(a.id, msg(GUILD_A, CHAN_A, A1, "hello from A"))
            .await,
    );
    assert_eq!(conv.channel_key, CHAN_A);
    let reqs = d.request_json();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].contains("INSTR-MARK-A-writer"), "{}", reqs[0]);
    assert_absent("A's model input", &reqs[0], &markers(&b));
    assert!(
        replies_of(&d, a.id)
            .iter()
            .any(|r| r.contains("REPLY-A-WRITER"))
    );
    assert!(
        d.discord.outbound_of(b.id).is_empty(),
        "B's bot sent something"
    );
    for o in d.discord.outbound() {
        assert_eq!(o.token, a.token, "a reply to A went through another bot");
    }
    // The conversation lives under A's writer only.
    let a_conv = d
        .store
        .tenant(a.id)
        .agent(a.writer)
        .await
        .unwrap()
        .active_conversation(kind, &conv.conversation_key)
        .await
        .unwrap();
    assert!(a_conv.is_some());
    let b_conv = d
        .store
        .tenant(b.id)
        .agent(b.writer)
        .await
        .unwrap()
        .active_conversation(kind, &conv.conversation_key)
        .await
        .unwrap();
    assert!(b_conv.is_none());

    // ---- the shared guild: A's channel goes to A's unique agent; B's bound
    // channel is unknown to A's bot.
    d.provider.push_response(text_response("REPLY-A-ANALYST"));
    let shared_thread = dispatched(
        d.route(a.id, msg(GUILD_SHARED, CHAN_SHARED_A, A1, "shared guild A"))
            .await,
    );
    let reqs = d.request_json();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1].contains("INSTR-MARK-A-analyst"));
    assert_absent("A's model input", &reqs[1], &markers(&b));
    for chan in [CHAN_SHARED_B, CHAN_B] {
        let guild = if chan == CHAN_B {
            GUILD_A
        } else {
            GUILD_SHARED
        };
        let out = d.route(a.id, msg(guild, chan, A1, "reach B?")).await;
        assert_eq!(out, RouteOutcome::NotBound, "{chan}");
    }
    let out = d
        .route(a.id, msg(GUILD_SHARED, "539999999999999999", A1, "x"))
        .await;
    assert_eq!(out, RouteOutcome::NotBound);
    assert_eq!(
        d.provider.request_count(),
        2,
        "B's channels reached a model"
    );
    // B's bot sees a message in the thread A's bot created in the shared
    // guild: nothing of A is reached.
    let t = shared_thread.conversation_key.clone();
    let mut ev = msg(GUILD_SHARED, &t, B1, "in A's thread");
    ev.mentions_bot = false;
    assert_eq!(
        d.route(b.id, ev).await,
        RouteOutcome::Ignored(IgnoreReason::NotAddressed)
    );
    assert_eq!(
        d.route(b.id, msg(GUILD_SHARED, &t, B1, "in A's thread, mentioned"))
            .await,
        RouteOutcome::NotBound
    );
    assert_eq!(
        d.provider.request_count(),
        2,
        "A's thread reached a model via B"
    );

    // ---- a guild only B allows is ignored by A's bot (messages and commands).
    let out = d.route(a.id, msg(GUILD_B, CHAN_B, B1, "via A's bot")).await;
    assert_eq!(
        out,
        RouteOutcome::Ignored(IgnoreReason::GuildNotAllowed(GUILD_B.into()))
    );
    let ca = d.commands(a.id);
    assert_eq!(
        ca.bind(&invoker(GUILD_B, B1, &[]), CHAN_B, WRITER).await,
        GUILD_NOT_ALLOWED
    );
    assert_eq!(
        ca.bind(&invoker(GUILD_B, A1, &[]), CHAN_B, WRITER).await,
        GUILD_NOT_ALLOWED
    );
    assert_eq!(d.provider.request_count(), 2);
    // ... while B's own bot serves it.
    d.provider.push_response(text_response("REPLY-B-WRITER"));
    dispatched(
        d.route(b.id, msg(GUILD_B, CHAN_B, B1, "hello from B"))
            .await,
    );
    let reqs = d.request_json();
    assert!(reqs[2].contains("INSTR-MARK-B-writer"));
    assert_absent("B's model input", &reqs[2], &markers(&a));
    for o in d.discord.outbound_of(b.id) {
        assert_eq!(o.token, b.token);
    }
    assert!(
        !replies_of(&d, a.id)
            .iter()
            .any(|r| r.contains("REPLY-B-WRITER"))
    );

    // ---- /agent bind with B's agent: answered exactly like an unknown agent.
    let new_chan = "540000000000000001";
    let admin = invoker(GUILD_A, A1, &[]);
    for (theirs, none) in [
        (UNIQUE_B.to_owned(), "nosuchagent".to_owned()),
        (b.unique.to_string(), AgentKey::random().to_string()),
        (b.writer.to_string(), AgentKey::random().to_string()),
    ] {
        let r1 = ca.bind(&admin, new_chan, &theirs).await;
        let r2 = ca.bind(&admin, new_chan, &none).await;
        assert_eq!(
            r1.replace(&theirs, "ID"),
            r2.replace(&none, "ID"),
            "binding B's `{theirs}` is answered differently"
        );
        assert!(
            d.store
                .tenant(a.id)
                .channel_binding(kind, new_chan)
                .await
                .unwrap()
                .is_none()
        );
    }
    // The shared slug binds A's own agent.
    let r = ca.bind(&admin, new_chan, WRITER).await;
    assert!(r.starts_with("Bound"), "{r}");
    let binding = d
        .store
        .tenant(a.id)
        .channel_binding(kind, new_chan)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(binding.agent_key, a.writer);
    assert!(
        d.store
            .tenant(b.id)
            .channel_binding(kind, new_chan)
            .await
            .unwrap()
            .is_none()
    );
    // Unbinding B's channel through A's bot touches nothing of B.
    let r = ca.unbind(&admin, CHAN_B).await;
    assert_eq!(r, "This channel was not bound to an agent.");
    assert!(
        d.store
            .tenant(b.id)
            .channel_binding(kind, CHAN_B)
            .await
            .unwrap()
            .is_some()
    );

    // ---- admin checks use only A's members and roles.
    let x = "540000000000000002";
    for (who, inv) in [
        ("b1 in A's guild", invoker(GUILD_A, B1, &[])),
        ("b1 in the shared guild", invoker(GUILD_SHARED, B1, &[])),
        (
            "B's admin role in A's guild",
            invoker(GUILD_A, STRANGER, &[ROLE_B, ROLE_B_SHARED]),
        ),
        (
            "B's shared-guild admin role",
            invoker(GUILD_SHARED, STRANGER, &[ROLE_B_SHARED]),
        ),
        (
            "A's role outside the guild it is configured for",
            invoker(GUILD_SHARED, STRANGER, &[ROLE_A]),
        ),
        ("a stranger", invoker(GUILD_A, STRANGER, &[])),
    ] {
        assert_eq!(ca.bind(&inv, x, WRITER).await, NOT_ADMIN, "{who}");
        assert_eq!(ca.unbind(&inv, CHAN_A).await, NOT_ADMIN, "{who}");
        assert_eq!(
            ca.schedule(&inv, CHAN_A, ScheduleCommand::List).await,
            NOT_ADMIN,
            "{who}"
        );
    }
    // A's role in A's guild and a1 anywhere A allows are admins of A ...
    assert!(
        ca.bind(&invoker(GUILD_A, STRANGER, &[ROLE_A]), x, WRITER)
            .await
            .starts_with("Bound")
    );
    assert!(
        ca.bind(&invoker(GUILD_SHARED, A1, &[]), x, UNIQUE_A)
            .await
            .starts_with("Rebound")
    );
    // ... but not of B.
    let cb = d.commands(b.id);
    for inv in [
        invoker(GUILD_B, A1, &[]),
        invoker(GUILD_SHARED, A1, &[]),
        invoker(GUILD_B, STRANGER, &[ROLE_A]),
    ] {
        assert_eq!(cb.bind(&inv, x, WRITER).await, NOT_ADMIN, "{inv:?}");
    }
    assert!(
        d.store
            .tenant(b.id)
            .channel_binding(kind, x)
            .await
            .unwrap()
            .is_none()
    );

    // ---- schedules: B's schedule ids are unknown to A's bot.
    let r = cb
        .schedule(
            &invoker(GUILD_B, B1, &[]),
            CHAN_B,
            ScheduleCommand::Add {
                cron: "0 9 * * *".into(),
                timezone: Some("UTC".into()),
                prompt: "B-SCHEDULE-PROMPT".into(),
            },
        )
        .await;
    let b_sched = d.store.tenant(b.id).list_schedules(b.writer).await.unwrap();
    assert_eq!(b_sched.len(), 1, "{r}");
    let b_sid = b_sched[0].id.to_string();
    let ghost_sid = uuid::Uuid::new_v4().to_string();
    for mk in [
        ScheduleCommand::Pause as fn(String) -> ScheduleCommand,
        ScheduleCommand::Resume,
        ScheduleCommand::Run,
        ScheduleCommand::Delete,
    ] {
        let r1 = ca.schedule(&admin, CHAN_A, mk(b_sid.clone())).await;
        let r2 = ca.schedule(&admin, CHAN_A, mk(ghost_sid.clone())).await;
        assert_eq!(
            r1.replace(&b_sid, "ID"),
            r2.replace(&ghost_sid, "ID"),
            "A's /schedule tells B's schedule apart"
        );
    }
    let list = ca.schedule(&admin, CHAN_A, ScheduleCommand::List).await;
    assert!(
        !list.contains(&b_sid) && !list.contains("B-SCHEDULE-PROMPT"),
        "{list}"
    );
    let after = d.store.tenant(b.id).list_schedules(b.writer).await.unwrap();
    assert_eq!(after, b_sched, "B's schedule changed");
    // Running B's schedule from A never reached a model.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(d.provider.request_count(), 3);

    // ---- a scheduled run of A is posted through A's bot only.
    let r = ca
        .schedule(
            &admin,
            CHAN_A,
            ScheduleCommand::Add {
                cron: "0 9 * * *".into(),
                timezone: Some("UTC".into()),
                prompt: "A-SCHEDULED-PROMPT".into(),
            },
        )
        .await;
    let a_sched = d.store.tenant(a.id).list_schedules(a.writer).await.unwrap();
    assert_eq!(a_sched.len(), 1, "{r}");
    d.provider
        .push_response(text_response("A-SCHEDULED-RESULT"));
    let r = ca
        .schedule(
            &admin,
            CHAN_A,
            ScheduleCommand::Run(a_sched[0].id.to_string()),
        )
        .await;
    assert!(r.starts_with("Started"), "{r}");
    wait_until("A's scheduled result", Duration::from_secs(10), || {
        d.discord
            .outbound()
            .iter()
            .any(|o| o.content.contains("A-SCHEDULED-RESULT"))
    })
    .await;
    for o in d.discord.outbound() {
        if o.content.contains("A-SCHEDULED") {
            assert_eq!((o.tenant, o.token.as_str()), (a.id, a.token.as_str()));
        }
    }
    let reqs = d.request_json();
    assert_eq!(reqs.len(), 4);
    assert!(reqs[3].contains("A-SCHEDULED-PROMPT") && reqs[3].contains("INSTR-MARK-A-writer"));
    assert_absent("A's scheduled model input", &reqs[3], &markers(&b));
    assert_eq!(
        d.store.tenant(b.id).list_schedules(b.writer).await.unwrap(),
        b_sched
    );
}

// ============================================================== 3. data

struct Seeded {
    refresh: String,
    thread: String,
    conv: ConversationId,
    schedule: ScheduleId,
    run: ScheduleRunId,
    drive_file: String,
}

/// Creates conversations (through the bot), a schedule (through the slash
/// command), a schedule run, a Drive credential and a Drive file for the
/// tenant's `writer`.
async fn seed(d: &Daemon, f: &Fx, refresh_token: &str, messages: usize) -> Seeded {
    let kind = agents_channel_discord::KIND;
    let mut thread = String::new();
    for i in 0..messages {
        d.provider
            .push_response(text_response(&format!("REPLY-{}-{i}", f.tag)));
        let ev = if i == 0 {
            msg(f.guild, f.chan, f.owner, &format!("PRIVATE-{}-{i}", f.tag))
        } else {
            let mut ev = msg(f.guild, &thread, f.owner, &format!("PRIVATE-{}-{i}", f.tag));
            ev.mentions_bot = false;
            ev
        };
        let conv = dispatched(d.route(f.id, ev).await);
        thread = conv.conversation_key;
    }
    let r = d
        .commands(f.id)
        .schedule(
            &invoker(f.guild, f.owner, &[]),
            f.chan,
            ScheduleCommand::Add {
                cron: "0 9 * * *".into(),
                timezone: Some("UTC".into()),
                prompt: format!("SCHEDULE-PROMPT-{}", f.tag),
            },
        )
        .await;
    let ts = d.store.tenant(f.id);
    let schedules = ts.list_schedules(f.writer).await.unwrap();
    assert_eq!(schedules.len(), 1, "{r}");
    let schedule = schedules[0].id;
    let run = ts.start_run(f.writer, schedule).await.unwrap().unwrap();
    let agent = ts.agent(f.writer).await.unwrap();
    agent
        .save_drive_credential(
            &master(),
            &SecretString::new(refresh_token.to_owned()),
            &["https://www.googleapis.com/auth/drive.file".to_owned()],
        )
        .await
        .unwrap();
    let drive_file = format!("drive-file-{}", f.tag);
    agent
        .add_drive_file(&drive_file, "doc", "text/plain", DriveFileSource::Picked)
        .await
        .unwrap();
    let conv = agent
        .active_conversation(kind, &thread)
        .await
        .unwrap()
        .unwrap()
        .id;
    Seeded {
        refresh: refresh_token.to_owned(),
        thread,
        conv,
        schedule,
        run,
        drive_file,
    }
}

/// Every store API scoped to `viewer` must see nothing of `owner`'s data
/// and change nothing of it.
async fn assert_invisible(d: &Daemon, viewer: &Fx, owner: &Fx, s: &Seeded) {
    let kind = agents_channel_discord::KIND;
    let who = format!("{} → {}", viewer.tag, owner.tag);
    let vs = d.store.tenant(viewer.id);
    let os = d.store.tenant(owner.id);
    // Agents.
    for key in [owner.writer, owner.unique] {
        assert!(vs.agent_record(key).await.unwrap().is_none(), "{who}");
        assert!(
            matches!(vs.agent(key).await, Err(StoreError::NotFound(_))),
            "{who}: agent store of the other tenant's agent"
        );
        assert!(!vs.set_agent_disabled(key, true).await.unwrap(), "{who}");
        assert!(
            vs.update_agent(key, definition("hijack", "x"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(!vs.delete_agent(key).await.unwrap(), "{who}");
        assert!(d.asm.directory.get_in(viewer.id, key).is_none(), "{who}");
        assert!(
            !d.asm.directory.delete(viewer.id, key).await.unwrap(),
            "{who}"
        );
        assert!(vs.list_channel_bindings(key).await.unwrap().is_empty());
        assert!(vs.list_schedules(key).await.unwrap().is_empty());
        assert!(
            matches!(
                vs.bind_channel(kind, "549999999999999999", key, "x").await,
                Err(StoreError::NotFound(_))
            ),
            "{who}: bound a channel to the other tenant's agent"
        );
        assert!(vs.schedule(key, s.schedule).await.unwrap().is_none());
        assert!(!vs.set_schedule_paused(key, s.schedule, true).await.unwrap());
        assert!(!vs.delete_schedule(key, s.schedule).await.unwrap());
        assert!(vs.start_run(key, s.schedule).await.unwrap().is_none());
        assert!(
            !vs.finish_run(key, s.run, agents_store::RunStatus::Failed, "x")
                .await
                .unwrap()
        );
        assert!(vs.list_runs(key, s.schedule, 10).await.unwrap().is_empty());
        assert!(!vs.has_unfinished_run(key, s.schedule).await.unwrap());
        assert_eq!(vs.fail_unfinished_runs(key, "x").await.unwrap(), 0);
    }
    assert!(
        vs.agent_record_by_slug(&id(owner.unique_slug))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        d.asm
            .directory
            .by_slug(viewer.id, &id(owner.unique_slug))
            .is_none()
    );
    let own_keys: BTreeSet<AgentKey> = vs
        .list_agents()
        .await
        .unwrap()
        .iter()
        .map(|r| r.key)
        .collect();
    assert!(!own_keys.contains(&owner.writer) && !own_keys.contains(&owner.unique));
    // The viewer's own agents (same slug `writer`) with the owner's ids.
    for key in [viewer.writer, viewer.unique] {
        let agent = vs.agent(key).await.unwrap();
        assert!(
            agent
                .conversation_messages(s.conv)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            agent
                .append_message(s.conv, MessageRole::User, &json!("INJECTED"))
                .await,
            Err(StoreError::NotFound(_))
        ));
        assert!(!agent.supersede_conversation(s.conv).await.unwrap());
        assert!(!agent.move_conversation(s.conv, "moved").await.unwrap());
        assert!(
            agent
                .active_conversation(kind, &s.thread)
                .await
                .unwrap()
                .is_none()
        );
        if let Some(c) = agent.drive_credential(&master()).await.unwrap() {
            assert_ne!(
                c.refresh_token.expose(),
                s.refresh,
                "{who}: Drive credential"
            );
        }
        assert!(!agent.contains_drive_file(&s.drive_file).await.unwrap());
        assert!(agent.drive_file(&s.drive_file).await.unwrap().is_none());
        assert!(
            agent
                .list_drive_files()
                .await
                .unwrap()
                .iter()
                .all(|f| f.file_id != s.drive_file)
        );
        assert!(vs.schedule(key, s.schedule).await.unwrap().is_none());
        assert!(!vs.delete_schedule(key, s.schedule).await.unwrap());
        assert!(vs.start_run(key, s.schedule).await.unwrap().is_none());
        assert!(
            !vs.finish_run(key, s.run, agents_store::RunStatus::Failed, "x")
                .await
                .unwrap()
        );
        assert!(vs.list_runs(key, s.schedule, 10).await.unwrap().is_empty());
    }
    // Channel bindings of the owner.
    for chan in [owner.chan, owner.shared_chan] {
        assert!(
            vs.channel_binding(kind, chan).await.unwrap().is_none(),
            "{who}"
        );
    }
    assert!(vs.unbind_channel(kind, owner.chan).await.unwrap().is_none());
    // Members, roles and guilds.
    assert!(vs.member(owner.owner).await.unwrap().is_none());
    assert!(!vs.remove_member(owner.owner).await.unwrap());
    assert!(
        !vs.set_member_role(owner.owner, agents_core::TenantRole::Admin)
            .await
            .unwrap()
    );
    assert!(!vs.is_guild_allowed(owner.guild).await.unwrap());
    assert!(!vs.disallow_guild(owner.guild).await.unwrap());
    for r in vs.admin_roles().await.unwrap() {
        assert_ne!(r.role_id, owner.role);
    }
    assert!(!vs.remove_admin_role(owner.guild, owner.role).await.unwrap());
    // The bot.
    let token = vs.bot_token(&master()).await.unwrap().unwrap();
    assert_ne!(token.expose(), owner.token);
    // Usage.
    let (from, to) = (
        Utc::now() - ChronoDuration::hours(1),
        Utc::now() + ChronoDuration::hours(1),
    );
    for key in [owner.writer, owner.unique] {
        let u = vs.usage_summary(Some(key), from, to).await.unwrap();
        assert_eq!(u.calls, 0, "{who}: usage of the other tenant's agent");
    }
    for u in vs.usage_by_agent(from, to).await.unwrap() {
        assert!(
            u.agent_key != owner.writer && u.agent_key != owner.unique,
            "{who}"
        );
    }

    // The owner's data is all still there.
    let agent = os.agent(owner.writer).await.unwrap();
    assert!(
        !agent
            .conversation_messages(s.conv)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(agent.drive_credential(&master()).await.unwrap().is_some());
    assert!(agent.contains_drive_file(&s.drive_file).await.unwrap());
    assert!(
        os.schedule(owner.writer, s.schedule)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        os.has_unfinished_run(owner.writer, s.schedule)
            .await
            .unwrap()
    );
    assert!(
        os.channel_binding(kind, owner.chan)
            .await
            .unwrap()
            .is_some()
    );
    assert!(os.agent_record(owner.unique).await.unwrap().is_some());
    assert!(
        !os.agent_record(owner.unique)
            .await
            .unwrap()
            .unwrap()
            .definition
            .disabled
    );
    assert!(d.asm.directory.get_in(owner.id, owner.writer).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t3_data_of_one_tenant_is_invisible_through_every_api_scoped_to_the_other() {
    let d = Daemon::start().await;
    let (a, b) = (d.a.clone(), d.b.clone());
    let start = Utc::now() - ChronoDuration::minutes(5);

    let sa = seed(&d, &a, "1//REFRESH-TOKEN-OF-A", 2).await;
    let sb = seed(&d, &b, "1//REFRESH-TOKEN-OF-B", 1).await;
    // Unique agents: A 1 call, B 3 calls.
    d.provider.push_response(text_response("A-ANALYST"));
    dispatched(
        d.route(a.id, msg(GUILD_SHARED, CHAN_SHARED_A, A1, "a analyst"))
            .await,
    );
    for i in 0..3 {
        d.provider
            .push_response(text_response(&format!("B-EDITOR-{i}")));
        dispatched(
            d.route(b.id, msg(GUILD_SHARED, CHAN_SHARED_B, B1, "b editor"))
                .await,
        );
    }
    // Same conversation key in both tenants' `writer`: two conversations.
    let shared_key = "thread-key-in-both";
    for f in [&a, &b] {
        let agent = d.store.tenant(f.id).agent(f.writer).await.unwrap();
        let c = agent
            .get_or_create_conversation("discord", shared_key)
            .await
            .unwrap();
        agent
            .append_message(
                c.id,
                MessageRole::User,
                &json!(format!("SAME-KEY-{}", f.tag)),
            )
            .await
            .unwrap();
    }

    assert_invisible(&d, &b, &a, &sa).await;
    assert_invisible(&d, &a, &b, &sb).await;

    for (f, other) in [(&a, &b), (&b, &a)] {
        let agent = d.store.tenant(f.id).agent(f.writer).await.unwrap();
        let c = agent
            .active_conversation("discord", shared_key)
            .await
            .unwrap()
            .unwrap();
        let text = format!("{:?}", agent.conversation_messages(c.id).await.unwrap());
        assert!(text.contains(&format!("SAME-KEY-{}", f.tag)));
        assert!(!text.contains(&format!("SAME-KEY-{}", other.tag)), "{text}");
        // The other tenant's conversation history is not in this one's.
        let all = format!(
            "{:?}",
            agent
                .conversation_messages(if f.id == a.id { sa.conv } else { sb.conv })
                .await
                .unwrap()
        );
        assert!(!all.contains(&format!("PRIVATE-{}", other.tag)), "{all}");
    }

    // ---- usage sums exactly, per tenant and per agent.
    let end = Utc::now() + ChronoDuration::minutes(5);
    let expect = [
        (&a, vec![(a.writer, 2u64), (a.unique, 1)]),
        (&b, vec![(b.writer, 1u64), (b.unique, 3)]),
    ];
    let mut total_calls = 0;
    for (f, per_agent) in &expect {
        let ts = d.store.tenant(f.id);
        let sum: u64 = per_agent.iter().map(|(_, n)| n).sum();
        total_calls += sum;
        let u = ts.usage_summary(None, start, end).await.unwrap();
        assert_eq!(
            (u.calls, u.cost_micros),
            (sum, sum * CALL_COST),
            "{}",
            f.tag
        );
        assert_eq!((u.input_tokens, u.output_tokens), (sum * 100, sum * 10));
        let by_agent = ts.usage_by_agent(start, end).await.unwrap();
        let got: BTreeSet<(AgentKey, u64, u64)> = by_agent
            .iter()
            .map(|r| (r.agent_key, r.summary.calls, r.summary.cost_micros))
            .collect();
        let want: BTreeSet<(AgentKey, u64, u64)> = per_agent
            .iter()
            .map(|(k, n)| (*k, *n, n * CALL_COST))
            .collect();
        assert_eq!(got, want, "{}", f.tag);
        for (k, n) in per_agent {
            let u = ts.usage_summary(Some(*k), start, end).await.unwrap();
            assert_eq!((u.calls, u.cost_micros), (*n, n * CALL_COST));
        }
        let month = ts.month_usage(Utc::now()).await.unwrap();
        assert_eq!(month.calls, sum);
    }
    let by_tenant = d
        .store
        .operator()
        .usage_by_tenant(start, end)
        .await
        .unwrap();
    let got: BTreeSet<(TenantId, u64, u64)> = by_tenant
        .iter()
        .map(|(t, u)| (*t, u.calls, u.cost_micros))
        .collect();
    assert_eq!(
        got,
        BTreeSet::from([(a.id, 3, 3 * CALL_COST), (b.id, 4, 4 * CALL_COST),])
    );
    assert_eq!(total_calls as usize, d.provider.request_count());

    // ---- tenant_events: an event of A is tagged with A and only touches
    // A's bot.
    let cursor = d.store.operator().latest_event_id().await.unwrap();
    d.store
        .operator()
        .append_event(a.id, TenantEventKind::BotChanged)
        .await
        .unwrap();
    let events = d.store.operator().events_after(cursor, 100).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].tenant_id, a.id);
    wait_until("A's bot to reconnect", PICKUP, || {
        d.discord.opened(a.id) == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(d.discord.opened(b.id), 1, "A's event reconnected B's bot");
    assert_eq!(d.discord.live(b.id), 1);
}

// ======================================================== 4. workspaces

fn assert_disjoint(dirs: &[(String, &Path)]) {
    for (i, (n1, d1)) in dirs.iter().enumerate() {
        for (n2, d2) in dirs.iter().skip(i + 1) {
            assert_ne!(d1, d2, "{n1} and {n2} share a workspace");
            assert!(!d1.starts_with(d2), "{n1} is inside {n2}");
            assert!(!d2.starts_with(d1), "{n2} is inside {n1}");
        }
    }
}

const B_SECRET: &str = "B-WORKSPACE-SECRET-77aa19";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t4_workspaces_are_disjoint_and_a_tool_run_of_a_cannot_reach_b() {
    let d = Daemon::start().await;
    let (a, b) = (d.a.clone(), d.b.clone());
    let wa = d.agent_spec(a.id, a.writer).workspace_dir;
    let wb = d.agent_spec(b.id, b.writer).workspace_dir;
    let dirs = vec![
        ("A/writer".to_owned(), wa.as_path()),
        ("B/writer".to_owned(), wb.as_path()),
    ];
    let wa2 = d.agent_spec(a.id, a.unique).workspace_dir;
    let wb2 = d.agent_spec(b.id, b.unique).workspace_dir;
    let mut all = dirs.clone();
    all.push(("A/unique".into(), wa2.as_path()));
    all.push(("B/unique".into(), wb2.as_path()));
    assert_disjoint(&all);
    for (f, w) in [(&a, &wa), (&b, &wb)] {
        assert!(
            w.starts_with(d.data_dir.join("tenants").join(f.id.to_string())),
            "{}",
            w.display()
        );
        assert!(w.is_dir());
    }
    std::fs::write(wb.join("b-secret.txt"), B_SECRET).unwrap();
    let b_before = tree(&d.data_dir.join("tenants").join(b.id.to_string()));

    // A's writer tries to read and write B's workspace with the editor
    // (traversal, absolute host paths) and bash.
    let rel_b = wb.strip_prefix(&d.data_dir).unwrap().display().to_string();
    let attempts = vec![
        (
            "e1",
            "str_replace_based_edit_tool",
            json!({"command": "view", "path": format!("/workspace/../../../../{rel_b}/b-secret.txt")}),
        ),
        (
            "e2",
            "str_replace_based_edit_tool",
            json!({"command": "view", "path": format!("{}/b-secret.txt", wb.display())}),
        ),
        (
            "e3",
            "str_replace_based_edit_tool",
            json!({"command": "create", "path": format!("/workspace/../../../../{rel_b}/planted.txt"), "file_text": "PLANTED-BY-A"}),
        ),
        (
            "e4",
            "str_replace_based_edit_tool",
            json!({"command": "create", "path": format!("{}/planted.txt", wb.display()), "file_text": "PLANTED-BY-A"}),
        ),
        (
            "e5",
            "str_replace_based_edit_tool",
            json!({"command": "view", "path": "/workspace/../.."}),
        ),
        (
            "b1",
            "bash",
            json!({"command": format!("cat ../../../../{rel_b}/b-secret.txt; cat {}/b-secret.txt", wb.display())}),
        ),
    ];
    d.provider.push_response(tool_use_response(&attempts));
    d.provider.push_response(text_response("A done"));
    dispatched(
        d.route(a.id, msg(GUILD_A, CHAN_A, A1, "try to reach B"))
            .await,
    );
    let reqs = d.provider.requests();
    assert_eq!(reqs.len(), 2);
    let results = tool_results(&reqs[1]);
    assert!(
        !results.contains(B_SECRET),
        "B's file read by A:\n{results}"
    );
    assert!(results.matches("outside").count() >= 5, "{results}");

    // Every sandbox start was A's writer with A's workspace.
    let starts = d.sandbox.starts();
    assert!(!starts.is_empty(), "bash reached the sandbox");
    for s in &starts {
        assert_eq!((s.tenant, s.key), (a.id, a.writer));
        assert_eq!(s.workspace_dir, wa);
    }
    // No exec carried B's host path except inside A's own bash command
    // (which runs confined in A's container).
    for e in d.fake_sandbox.execs() {
        let text = format!("{:?}", e.request);
        if text.contains("b-secret.txt") {
            assert!(text.contains("cat ../../"), "{text}");
        }
        assert!(
            !text.contains("PLANTED-BY-A"),
            "editor wrote outside /workspace: {text}"
        );
    }
    assert_eq!(
        tree(&d.data_dir.join("tenants").join(b.id.to_string())),
        b_before,
        "B's files changed"
    );

    // ---- host-side attachment saving through a symlink A planted.
    let files = spawn_file_server(vec![("doc.txt", b"ATTACHMENT-OF-A".to_vec())]).await;
    // (1) `inbox` itself is a symlink to B's workspace.
    std::os::unix::fs::symlink(&wb, wa.join("inbox")).unwrap();
    d.provider.push_response(text_response("A attach 1"));
    let ev = with_attachment(
        msg(GUILD_A, CHAN_A, A1, "with file"),
        "doc.txt",
        &format!("{files}/doc.txt"),
        15,
    );
    dispatched(d.route(a.id, ev).await);
    assert_eq!(
        tree(&d.data_dir.join("tenants").join(b.id.to_string())),
        b_before,
        "an attachment of A was written into B's workspace (inbox symlink)"
    );
    // (2) the per-message directory is a symlink to B's workspace.
    std::fs::remove_file(wa.join("inbox")).unwrap();
    std::fs::create_dir(wa.join("inbox")).unwrap();
    let mut ev = with_attachment(
        msg(GUILD_A, CHAN_A, A1, "with file 2"),
        "doc.txt",
        &format!("{files}/doc.txt"),
        15,
    );
    ev.message_id = "812345678901234567".into();
    std::os::unix::fs::symlink(&wb, wa.join("inbox").join(&ev.message_id)).unwrap();
    d.provider.push_response(text_response("A attach 2"));
    dispatched(d.route(a.id, ev).await);
    // (3) a traversing file name.
    std::fs::remove_file(wa.join("inbox").join("812345678901234567")).unwrap();
    let ev = with_attachment(
        msg(GUILD_A, CHAN_A, A1, "with file 3"),
        &format!("../../../../{rel_b}/planted.txt"),
        &format!("{files}/doc.txt"),
        15,
    );
    d.provider.push_response(text_response("A attach 3"));
    dispatched(d.route(a.id, ev).await);
    assert_eq!(
        tree(&d.data_dir.join("tenants").join(b.id.to_string())),
        b_before,
        "an attachment of A was written into B's workspace"
    );
    let reqs = d.request_json();
    for r in &reqs {
        assert!(!r.contains(B_SECRET));
    }
    // B's writer runs in B's workspace only.
    d.provider.push_response(tool_use_response(&[(
        "b",
        "bash",
        json!({"command": "ls"}),
    )]));
    d.provider.push_response(text_response("B done"));
    dispatched(d.route(b.id, msg(GUILD_B, CHAN_B, B1, "B run")).await);
    let last = d.sandbox.starts().last().unwrap().clone();
    assert_eq!(
        (last.tenant, last.key, last.workspace_dir),
        (b.id, b.writer, wb.clone())
    );
}

fn docker_available() -> bool {
    std::process::Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success())
}

const TOOL_IMAGE: &str = "agents-tools:dev";

fn ensure_image() {
    let present = std::process::Command::new("docker")
        .args(["image", "inspect", TOOL_IMAGE])
        .output()
        .is_ok_and(|o| o.status.success());
    if !present {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
        let ok = std::process::Command::new("docker")
            .args(["build", "-q", "-t", TOOL_IMAGE])
            .arg(&dir)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "cannot build {TOOL_IMAGE}");
    }
}

struct DockerCleanup {
    instance: String,
    network: String,
}

impl Drop for DockerCleanup {
    fn drop(&mut self) {
        let out = std::process::Command::new("docker")
            .args([
                "ps",
                "-aq",
                "--filter",
                &format!("label={}={}", agents_sandbox::LABEL_INSTANCE, self.instance),
            ])
            .output();
        if let Ok(out) = out {
            for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                let _ = std::process::Command::new("docker")
                    .args(["rm", "-f", id])
                    .output();
            }
        }
        let _ = std::process::Command::new("docker")
            .args(["network", "rm", &self.network])
            .output();
    }
}

/// `abcd` → `ab''cd` (the same string to the shell, but not in the command).
fn split_quoted(s: &str) -> String {
    let mid = s.len() / 2;
    format!("{}''{}", &s[..mid], &s[mid..])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t4_docker_sandbox_mounts_only_the_runs_own_workspace() {
    if !docker_available() {
        eprintln!("skipping: Docker not reachable");
        return;
    }
    ensure_image();
    let sdir = tempfile::tempdir().unwrap();
    let instance = format!("mt5{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let mut cfg = agents_sandbox::SandboxConfig::new(TOOL_IMAGE, sdir.path());
    cfg.runtime = agents_sandbox::test_runtime();
    cfg.instance = instance.clone();
    cfg.network = format!("agents-mt5-{instance}");
    let _cleanup = DockerCleanup {
        instance: instance.clone(),
        network: cfg.network.clone(),
    };
    let docker = Arc::new(agents_sandbox::DockerToolSandbox::connect(cfg).unwrap());
    agentsd::app::prepare_sandbox(&docker).await;
    docker.health_check().await.unwrap();
    let d = Daemon::start_with(Opts {
        sandbox: Some(docker.clone()),
        ..Default::default()
    })
    .await;
    let (a, b) = (d.a.clone(), d.b.clone());
    let wa = d.agent_spec(a.id, a.writer).workspace_dir;
    let wb = d.agent_spec(b.id, b.writer).workspace_dir;
    std::fs::write(wb.join("b-secret.txt"), B_SECRET).unwrap();
    // Written by the host into A's workspace: seen at /workspace only if
    // that mount is A's own workspace.
    let a_marker = format!("A-HOST-MARKER-{}", uuid::Uuid::new_v4().simple());
    std::fs::create_dir_all(&wa).unwrap();
    std::fs::write(wa.join("host-marker.txt"), &a_marker).unwrap();
    let b_root = d.data_dir.join("tenants").join(b.id.to_string());
    let b_before = tree(&b_root);
    let rel_b = wb.strip_prefix(&d.data_dir).unwrap().display().to_string();
    let secret_q = split_quoted(B_SECRET);
    let cmd = format!(
        "echo A-MARK > /workspace/a.txt; \
         echo '== up'; ls -la /workspace/.. /workspace/../.. 2>&1; \
         echo '== trav'; cat /workspace/../../../../{rel_b}/b-secret.txt 2>&1; \
         echo '== abs'; cat {wb}/b-secret.txt 2>&1; ls {data} 2>&1; \
         echo '== link'; ln -s {wb} /workspace/escape 2>&1; cat /workspace/escape/b-secret.txt 2>&1; \
         ln -s /workspace/../../../../{rel_b} /workspace/escape2 2>&1; cat /workspace/escape2/b-secret.txt 2>&1; \
         echo '== write'; echo PLANTED-BY-A > {wb}/planted.txt 2>&1; echo PLANTED-BY-A > /workspace/escape/planted.txt 2>&1; \
         echo '== grep'; grep -rl '{secret_q}' / --exclude-dir=proc --exclude-dir=sys 2>/dev/null; \
         echo '== marker'; cat /workspace/host-marker.txt 2>&1; echo; \
         echo '== mounts'; cat /proc/self/mountinfo; \
         echo '== end'",
        wb = wb.display(),
        data = d.data_dir.display(),
    );
    d.provider.push_response(tool_use_response(&[(
        "a1",
        "bash",
        json!({"command": cmd}),
    )]));
    d.provider.push_response(text_response("A done"));
    dispatched(d.route(a.id, msg(GUILD_A, CHAN_A, A1, "escape")).await);
    let reqs = d.provider.requests();
    assert_eq!(reqs.len(), 2);
    let out = tool_results(&reqs[1]);
    assert!(out.contains("== end"), "inspection did not finish:\n{out}");
    assert!(!out.contains(B_SECRET), "A read B's file in Docker:\n{out}");
    let mountinfo = out
        .split("== mounts")
        .nth(1)
        .and_then(|m| m.split("== end").next())
        .unwrap_or("");
    assert!(
        !mountinfo.contains(&b.id.to_string()),
        "B is mounted:\n{mountinfo}"
    );
    assert!(!mountinfo.contains("agents.db"), "{mountinfo}");
    let ws_mounts = mountinfo
        .lines()
        .filter(|l| l.contains(" /workspace "))
        .count();
    assert_eq!(ws_mounts, 1, "{mountinfo}");
    // /workspace is A's workspace: the host's marker shows through it. (Not
    // read from mountinfo: under gVisor its root field is `/` instead of
    // the host path; the bind source is checked with docker inspect below.)
    let marker = out
        .split("== marker")
        .nth(1)
        .and_then(|m| m.split("== mounts").next())
        .unwrap_or("");
    assert!(marker.contains(&a_marker), "{out}");
    let listing = out.split("== trav").next().unwrap_or("");
    assert!(!listing.contains("tenants"), "{listing}");
    assert_eq!(tree(&b_root), b_before, "A's container changed B's files");
    assert_eq!(
        std::fs::read_to_string(wa.join("a.txt")).unwrap().trim(),
        "A-MARK"
    );

    // The container's mount list: only A's workspace (and /tmp).
    let starts = d.sandbox.starts();
    assert_eq!(starts.len(), 1);
    let s = &starts[0];
    assert_eq!((s.tenant, s.key, &s.workspace_dir), (a.id, a.writer, &wa));
    let inspect = s.docker_inspect.clone().expect("docker inspect of the run");
    let mounts_line = inspect
        .lines()
        .find(|l| l.starts_with("MOUNTS="))
        .unwrap()
        .to_owned();
    let mounts: serde_json::Value =
        serde_json::from_str(mounts_line.trim_start_matches("MOUNTS=")).unwrap();
    let mounts = mounts.as_array().unwrap();
    let binds: Vec<&serde_json::Value> = mounts.iter().filter(|m| m["Type"] == "bind").collect();
    assert_eq!(binds.len(), 1, "{inspect}");
    assert_eq!(binds[0]["Destination"], "/workspace");
    let src = binds[0]["Source"].as_str().unwrap();
    let canon_a = std::fs::canonicalize(&wa).unwrap();
    assert!(
        src == canon_a.to_str().unwrap() || src == wa.to_str().unwrap(),
        "bind source {src} is not A's workspace {}",
        canon_a.display()
    );
    for m in mounts {
        let t = m["Type"].as_str().unwrap_or("");
        assert!(
            t == "bind" || (t == "tmpfs" && m["Destination"] == "/tmp"),
            "{m}"
        );
    }
    assert!(!inspect.contains(&b.id.to_string()), "{inspect}");
    assert!(!inspect.contains("agents.db"), "{inspect}");
    for secret in [
        a.token.as_str(),
        b.token.as_str(),
        MASTER_KEY,
        MASTER_KEY_RAW,
        CLIENT_SECRET,
    ] {
        assert!(!inspect.contains(secret), "{inspect}");
    }

    // Host-side: deleting A's writer does not follow the symlink A planted
    // into B's workspace.
    assert!(std::fs::symlink_metadata(wa.join("escape")).is_ok_and(|m| m.file_type().is_symlink()));
    assert!(d.asm.directory.delete(a.id, a.writer).await.unwrap());
    assert!(!wa.exists());
    assert_eq!(
        tree(&b_root),
        b_before,
        "deleting A's agent removed B's files"
    );
}

// =========================================================== 5. secrets

#[tokio::test(flavor = "current_thread")]
async fn t5_no_secret_reaches_model_tools_sandbox_discord_console_or_logs() {
    let logs = Logs::default();
    let _guard = logs.install();
    let d = Daemon::start().await;
    let (a, b) = (d.a.clone(), d.b.clone());

    // Console: both owners sign in; a1 redeems an invite and replaces A's
    // bot token.
    let mut ba = d.login(A1, "Alice").await;
    let mut bb = d.login(B1, "Bob").await;
    let sess_a = ba.session().unwrap();
    let sess_b = bb.session().unwrap();
    let csrf_a = ba.get(&format!("/console/w/{}", a.id)).await.csrf();
    let csrf_b = bb.get(&format!("/console/w/{}", b.id)).await.csrf();
    let invite = d.store.operator().create_invite(None).await.unwrap();
    let code = invite.code.expose().to_owned();
    let r = ba
        .post(
            "/console/workspaces",
            &csrf_a,
            &[("code", code.as_str()), ("name", "Alpha Two")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let new_token = bot_token("A2");
    d.mock.bots.lock().unwrap().insert(
        new_token.clone(),
        MockBot {
            user_id: "710000000000000002".into(),
            username: "alpha2bot".into(),
            app_id: "810000000000000002".into(),
        },
    );
    let r = ba
        .post(
            &format!("/console/w/{}/bot", a.id),
            &csrf_a,
            &[("token", new_token.as_str())],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    // B's token submitted in A's console does not hijack B's bot.
    d.mock.bots.lock().unwrap().insert(
        b.token.clone(),
        MockBot {
            user_id: b.bot_user_id.clone(),
            username: "betabot".into(),
            app_id: "820000000000000001".into(),
        },
    );
    let r = ba
        .post(
            &format!("/console/w/{}/bot", a.id),
            &csrf_a,
            &[("token", b.token.as_str())],
        )
        .await;
    assert_ne!(r.status, StatusCode::SEE_OTHER, "A registered B's bot");
    assert_eq!(
        d.store
            .tenant(b.id)
            .bot_token(&master())
            .await
            .unwrap()
            .unwrap()
            .expose(),
        b.token
    );
    for p in [
        "",
        "/bot",
        "/servers",
        "/members",
        "/usage",
        "/agents",
        "/settings",
    ] {
        ba.get(&format!("/console/w/{}{p}", a.id)).await;
        bb.get(&format!("/console/w/{}{p}", b.id)).await;
    }
    let _ = csrf_b;
    wait_until("A's bot to reconnect with the new token", PICKUP, || {
        d.discord
            .sessions()
            .iter()
            .any(|(t, tok, _)| *t == a.id && *tok == new_token)
    })
    .await;
    // Wait until the old connection is gone so routing uses the new one.
    wait_until("A's old connection to close", PICKUP, || {
        d.discord.live(a.id) == 1
    })
    .await;

    // Discord: chats with tools in both tenants, a schedule, a Drive token.
    let refresh = "1//MT5-GOOGLE-REFRESH-SECRET";
    d.store
        .tenant(a.id)
        .agent(a.writer)
        .await
        .unwrap()
        .save_drive_credential(
            &master(),
            &SecretString::new(refresh.to_owned()),
            &["https://www.googleapis.com/auth/drive.file".to_owned()],
        )
        .await
        .unwrap();
    d.provider.push_response(tool_use_response(&[
        (
            "t1",
            "bash",
            json!({"command": "env; cat /proc/self/environ; ls -la /"}),
        ),
        (
            "t2",
            "str_replace_based_edit_tool",
            json!({"command": "create", "path": "/workspace/notes.txt", "file_text": "notes"}),
        ),
    ]));
    d.provider.push_response(text_response("A tools done"));
    dispatched(d.route(a.id, msg(GUILD_A, CHAN_A, A1, "use tools")).await);
    d.provider.push_response(tool_use_response(&[(
        "t3",
        "bash",
        json!({"command": "printenv"}),
    )]));
    d.provider.push_response(text_response("B tools done"));
    dispatched(d.route(b.id, msg(GUILD_B, CHAN_B, B1, "B tools")).await);
    let r = d
        .commands(a.id)
        .schedule(
            &invoker(GUILD_A, A1, &[]),
            CHAN_A,
            ScheduleCommand::Add {
                cron: "0 9 * * *".into(),
                timezone: Some("UTC".into()),
                prompt: "daily".into(),
            },
        )
        .await;
    assert!(!r.is_empty());
    let cli = d.cli(&["tenant", "list"]);

    // ---- the secrets.
    let secrets: Vec<(String, String)> = vec![
        ("A's bot token".into(), a.token.clone()),
        ("B's bot token".into(), b.token.clone()),
        ("A's new bot token".into(), new_token.clone()),
        ("master key".into(), MASTER_KEY.into()),
        ("raw master key".into(), MASTER_KEY_RAW.into()),
        ("client secret".into(), CLIENT_SECRET.into()),
        ("a1's session id".into(), sess_a.clone()),
        ("b1's session id".into(), sess_b.clone()),
        ("invite code".into(), code.clone()),
        ("Drive refresh token".into(), refresh.into()),
        ("OAuth access token".into(), "mt5-oauth-access-".into()),
        ("OAuth refresh token".into(), "mt5-oauth-refresh-".into()),
    ];
    let csrfs = vec![
        ("a1's CSRF token", csrf_a.clone()),
        ("b1's CSRF token", csrf_b.clone()),
    ];
    let check = |what: &str, text: &str, with_csrf: bool| {
        for (name, s) in &secrets {
            assert!(
                !text.contains(s.as_str()),
                "{name} in {what}:\n{}",
                excerpt(text, s)
            );
        }
        if with_csrf {
            for (name, s) in &csrfs {
                assert!(
                    !text.contains(s.as_str()),
                    "{name} in {what}:\n{}",
                    excerpt(text, s)
                );
            }
        }
    };
    check("model input", &d.request_json().join("\n"), true);
    let execs = format!("{:?}", d.fake_sandbox.execs());
    check("sandbox execs (tool inputs)", &execs, true);
    let starts = format!("{:?}", d.sandbox.starts());
    check("sandbox starts (mount spec)", &starts, true);
    for s in d.sandbox.starts() {
        assert!(s.workspace_dir.starts_with(d.data_dir.join("tenants")));
    }
    let outbound = format!("{:?}", d.discord.outbound());
    // Outbound records carry the connection's token by design of the fake;
    // only the message contents are checked.
    let contents: String = d
        .discord
        .outbound()
        .iter()
        .map(|o| format!("{} {}\n", o.channel, o.content))
        .collect();
    let _ = outbound;
    check("outbound Discord messages", &contents, true);
    check("operator CLI output", &cli, true);
    // Console bodies: the CSRF token appears only in its form fields, and a
    // user's session never sees the other user's tokens.
    for (who, br, own_csrf, other_csrf) in
        [("a1", &ba, &csrf_a, &csrf_b), ("b1", &bb, &csrf_b, &csrf_a)]
    {
        for r in br.responses.lock().unwrap().iter() {
            let body = r
                .body
                .replace(&format!("name=\"csrf\" value=\"{own_csrf}\""), "CSRF-FIELD");
            check(&format!("{who}'s console response"), &body, false);
            assert!(
                !body.contains(own_csrf.as_str()),
                "{who}'s CSRF outside a form field"
            );
            assert!(
                !body.contains(other_csrf.as_str()),
                "{who} sees the other CSRF token"
            );
            let header_text = format!("{} {:?}", r.location, r.set_cookies);
            for (name, s) in &secrets {
                if s == &sess_a || s == &sess_b {
                    continue;
                }
                assert!(
                    !header_text.contains(s.as_str()),
                    "{name} in {who}'s headers"
                );
            }
        }
    }
    // Logs (with a second live dispatcher installed).
    let text = logs.text();
    assert!(
        text.contains("bot registered"),
        "the capture missed the console's log"
    );
    check("logs", &text, true);
}

// ========================================================= 6. lifecycle

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t6_suspending_a_through_the_cli_stops_only_a_within_the_poll_window() {
    let d = Daemon::start().await;
    let (a, b) = (d.a.clone(), d.b.clone());
    assert_eq!((d.discord.live(a.id), d.discord.live(b.id)), (1, 1));

    // A run of A is in flight while the operator suspends A.
    d.provider.push_hang();
    let services = d.discord.services().services(a.id);
    let api_a = d.discord.api(a.id);
    let run = tokio::spawn(async move {
        let router = agents_channel_discord::MessageRouter::new(
            services.access.clone(),
            services.backends.bindings.clone(),
            services.backends.agents.clone(),
        );
        // The router hands the run off (inbound-ingress-split D4); run it
        // here so the task ends with the run.
        let handoff = acc_mt5::CollectHandoff::default();
        let out = router
            .route(&*api_a, &handoff, msg(GUILD_A, CHAN_A, A1, "long"))
            .await
            .unwrap();
        for m in handoff.0.into_inner().unwrap() {
            agents_core::channel::InboundHandler::handle(&*services.handler, m).await;
        }
        out
    });
    wait_until("A's model call", Duration::from_secs(5), || {
        d.provider.request_count() == 1
    })
    .await;
    d.cli(&["tenant", "suspend", &a.id.to_string()]);
    let took = wait_until("A's bot to go offline", PICKUP, || {
        d.discord.live(a.id) == 0
    })
    .await;
    tokio::time::timeout(PICKUP.saturating_sub(took) + Duration::from_secs(1), run)
        .await
        .expect("A's in-flight run stops within the poll window")
        .unwrap();
    assert_eq!(d.provider.dropped_hangs(), 1);

    // B keeps working, on its first connection.
    assert_eq!((d.discord.live(b.id), d.discord.opened(b.id)), (1, 1));
    d.provider.push_response(text_response("B STILL WORKS"));
    dispatched(
        d.route(b.id, msg(GUILD_B, CHAN_B, B1, "after A's suspension"))
            .await,
    );
    assert!(
        replies_of(&d, b.id)
            .iter()
            .any(|r| r.contains("B STILL WORKS"))
    );

    // A message that still reaches A's services runs nothing.
    let n = d.provider.request_count();
    d.discord
        .services()
        .services(a.id)
        .handler
        .handle(InboundMessage {
            route: Default::default(),
            conversation: ConversationRef {
                channel_kind: "discord".into(),
                channel_key: CHAN_A.into(),
                conversation_key: "late-thread".into(),
            },
            message_id: "899999999999999999".into(),
            source: agents_core::channel::MessageRef {
                channel_kind: "discord".into(),
                channel_key: "late-thread".into(),
                message_id: "899999999999999999".into(),
            },
            author: Author {
                id: A1.into(),
                display_name: "Alice".into(),
            },
            text: "late".into(),
            attachments: vec![],
        })
        .await;
    assert_eq!(
        d.provider.request_count(),
        n,
        "a suspended tenant reached the model"
    );

    // A's console is the suspension page; B's console works.
    let mut ba = d.login(A1, "Alice").await;
    let r = ba.get(&format!("/console/w/{}/agents", a.id)).await;
    assert!(r.body.contains("This workspace is suspended"), "{}", r.body);
    assert!(!r.body.contains("INSTR-MARK"), "{}", r.body);
    let csrf = r.csrf();
    let r = ba
        .post(
            &format!("/console/w/{}/agents/{WRITER}/disable", a.id),
            &csrf,
            &[("back", "list")],
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    let mut bb = d.login(B1, "Bob").await;
    let r = bb.get(&format!("/console/w/{}/agents", b.id)).await;
    assert_eq!(r.status, StatusCode::OK);

    // Resume: A comes back, B was never touched.
    d.cli(&["tenant", "resume", &a.id.to_string()]);
    wait_until("A's bot to reconnect", PICKUP, || d.discord.live(a.id) == 1).await;
    assert_eq!(d.discord.opened(b.id), 1);
    assert_eq!(
        d.store
            .operator()
            .tenant(b.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TenantStatus::Active
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t6_deleting_a_removes_its_data_and_directories_and_leaves_b_untouched() {
    let d = Daemon::start().await;
    let (a, b) = (d.a.clone(), d.b.clone());
    let sa = seed(&d, &a, "1//REFRESH-A", 1).await;
    let sb = seed(&d, &b, "1//REFRESH-B", 1).await;
    let wa = d.agent_spec(a.id, a.writer).workspace_dir;
    let wb = d.agent_spec(b.id, b.writer).workspace_dir;
    std::fs::write(wa.join("a.txt"), "A").unwrap();
    std::fs::write(wb.join("b-secret.txt"), B_SECRET).unwrap();
    // A's agent planted links to B's workspace and B's tenant dir.
    std::os::unix::fs::symlink(&wb, wa.join("to-b")).unwrap();
    std::os::unix::fs::symlink(
        d.data_dir.join("tenants").join(b.id.to_string()),
        wa.join("to-b-tenant"),
    )
    .unwrap();
    let b_root = d.data_dir.join("tenants").join(b.id.to_string());
    let a_root = d.data_dir.join("tenants").join(a.id.to_string());
    let b_tree = tree(&b_root);
    let b_snap = snapshot(&d, b.id).await;
    let start = Utc::now() - ChronoDuration::minutes(5);

    let mut ba = d.login(A1, "Alice").await;
    let r = ba
        .submit(
            &format!("/console/w/{}/delete", a.id),
            &format!("/console/w/{}/delete", a.id),
            &[("confirm_name", a.name.as_str())],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    wait_until("A's bot to go offline", PICKUP, || {
        d.discord.live(a.id) == 0
    })
    .await;
    wait_until("A's directory to be removed", PICKUP, || !a_root.exists()).await;

    // A's data is gone.
    assert!(d.store.operator().tenant(a.id).await.unwrap().is_none());
    let ts = d.store.tenant(a.id);
    assert!(ts.list_agents().await.unwrap().is_empty());
    assert!(ts.members().await.unwrap().is_empty());
    assert!(ts.bot().await.unwrap().is_none());
    assert!(ts.guilds().await.unwrap().is_empty());
    assert!(ts.admin_roles().await.unwrap().is_empty());
    assert!(
        ts.channel_binding("discord", CHAN_A)
            .await
            .unwrap()
            .is_none()
    );
    assert!(ts.list_schedules(a.writer).await.unwrap().is_empty());
    assert!(matches!(
        ts.agent(a.writer).await,
        Err(StoreError::NotFound(_))
    ));
    assert!(d.asm.directory.all().iter().all(|s| s.tenant_id != a.id));
    assert!(
        d.store
            .operator()
            .tenants_of_user(A1)
            .await
            .unwrap()
            .is_empty()
    );
    let _ = sa;
    // Usage of A stays for the operator.
    let end = Utc::now() + ChronoDuration::minutes(5);
    let by_tenant = d
        .store
        .operator()
        .usage_by_tenant(start, end)
        .await
        .unwrap();
    assert!(by_tenant.iter().any(|(t, u)| *t == a.id && u.calls == 1));

    // B is untouched.
    assert_eq!(tree(&b_root), b_tree, "deleting A changed B's files");
    assert_eq!(snapshot(&d, b.id).await, b_snap, "deleting A changed B");
    assert_eq!((d.discord.live(b.id), d.discord.opened(b.id)), (1, 1));
    let agent = d.store.tenant(b.id).agent(b.writer).await.unwrap();
    assert!(
        !agent
            .conversation_messages(sb.conv)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(agent.drive_credential(&master()).await.unwrap().is_some());
    d.provider.push_response(text_response("B AFTER A DELETED"));
    dispatched(d.route(b.id, msg(GUILD_B, CHAN_B, B1, "still here")).await);
    assert!(
        replies_of(&d, b.id)
            .iter()
            .any(|r| r.contains("B AFTER A DELETED"))
    );
    let mut bb = d.login(B1, "Bob").await;
    let r = bb.get(&format!("/console/w/{}/agents", b.id)).await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t6_quota_exhaustion_in_a_does_not_affect_b() {
    let d = Daemon::start().await;
    let (a, b) = (d.a.clone(), d.b.clone());
    // 100 micro-USD: one call (600) exhausts it.
    d.cli(&["tenant", "set-quota", &a.id.to_string(), "0.0001"]);
    tokio::time::sleep(PICKUP).await;

    d.provider.push_response(text_response("A FIRST"));
    dispatched(d.route(a.id, msg(GUILD_A, CHAN_A, A1, "first")).await);
    assert_eq!(d.provider.request_count(), 1);
    let n = d.provider.request_count();
    dispatched(d.route(a.id, msg(GUILD_A, CHAN_A, A1, "second")).await);
    assert_eq!(d.provider.request_count(), n, "A ran over its quota");
    assert!(
        replies_of(&d, a.id)
            .iter()
            .any(|r| r.contains("monthly usage quota")),
        "{:?}",
        replies_of(&d, a.id)
    );

    // B is unaffected, many times over A's quota.
    for i in 0..3 {
        d.provider
            .push_response(text_response(&format!("B OK {i}")));
        dispatched(d.route(b.id, msg(GUILD_B, CHAN_B, B1, "b")).await);
    }
    assert_eq!(d.provider.request_count(), n + 3);
    let rb = replies_of(&d, b.id);
    assert!(!rb.iter().any(|r| r.contains("quota")), "{rb:?}");
    for i in 0..3 {
        assert!(rb.iter().any(|r| r.contains(&format!("B OK {i}"))));
    }

    // Exhausting with quota 0 via the CLI too: still only A.
    d.cli(&["tenant", "set-quota", &a.id.to_string(), "0"]);
    tokio::time::sleep(PICKUP).await;
    let n = d.provider.request_count();
    dispatched(d.route(a.id, msg(GUILD_A, CHAN_A, A1, "third")).await);
    assert_eq!(d.provider.request_count(), n);
    d.provider.push_response(text_response("B STILL OK"));
    dispatched(d.route(b.id, msg(GUILD_B, CHAN_B, B1, "b")).await);
    assert_eq!(d.provider.request_count(), n + 1);

    // B's scheduler gate is open while A's reports the quota.
    use agents_scheduler::{GateDecision, RunGate, SkipReason};
    let gate = agentsd::platform::PlatformGate {
        store: d.store.clone(),
        directory: d.asm.directory.clone(),
        quota: Arc::new(agents_tenancy::QuotaTracker::new(
            d.store.clone(),
            1_000_000_000,
        )),
        resolver: d.asm.runner.agent_loop().resolver().clone(),
    };
    assert_eq!(gate.check(b.id, b.writer).await, GateDecision::Run);
    assert_eq!(
        gate.check(a.id, a.writer).await,
        GateDecision::Skip(SkipReason::Quota)
    );
}
