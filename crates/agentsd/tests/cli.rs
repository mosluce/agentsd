//! The `agentsd` binary: the operator CLI (`usage`, `invite`, `tenant`; tasks
//! 9.3 and multi-tenancy 8.1) and the startup checks
//! of `agentsd run` (tasks 2.1 / 2.2): an invalid configuration or missing
//! provider credentials stop the start before anything is created, naming
//! the problem and never echoing a secret.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::path::Path;
use std::process::{Command, Output};

use agents_core::RunId;
use agents_store::{Store, UsageRecord};
use common::*;

const MASTER_KEY: &str = "Q0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0M=";
const DISCORD_TOKEN: &str = "SECRET-DISCORD-TOKEN-0123456789";
const API_KEY: &str = "sk-ant-api03-SECRET-KEY-0123456789";

fn agentsd(config: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(config).args(args);
    for k in [
        "AGENTS_CONFIG",
        "DISCORD_BOT_TOKEN",
        "AGENTS_MASTER_KEY",
        "AGENTS_LINK_SIGNING_KEY",
        "GOOGLE_CLIENT_SECRET",
        "ANTHROPIC_API_KEY",
        "AWS_BEARER_TOKEN_BEDROCK",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("NO_COLOR", "1").env("RUST_LOG", "info");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn record(agent: &str, input: u64, output: u64, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agents_store::testing::key_of(&id(agent)),
        conversation_id: None,
        run_id: RunId::new(),
        provider: "anthropic".into(),
        model: MODEL.into(),
        input_tokens: input,
        output_tokens: output,
        cache_creation_tokens: 7,
        cache_read_tokens: 3,
        cost_micros: cost,
    }
}

fn write_config(dir: &Path, agents: &str) -> std::path::PathBuf {
    let path = dir.join("agents.toml");
    std::fs::write(&path, config_text(dir, "", agents)).unwrap();
    path
}

/// A configuration file with only `data_dir`: the operator CLI must not need
/// `[console]` or any secret.
fn minimal_config(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("agents.toml");
    std::fs::write(&path, "data_dir = \"data\"\n").unwrap();
    path
}

async fn open_minimal(dir: &Path) -> Store {
    std::fs::create_dir_all(dir.join("data")).unwrap();
    Store::open(dir.join("data").join("agents.db"))
        .await
        .unwrap()
}

async fn event_kinds(store: &Store, tenant: agents_core::TenantId) -> Vec<String> {
    store
        .operator()
        .events_after(0, 1000)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.tenant_id == tenant)
        .map(|e| e.kind.to_string())
        .collect()
}

#[tokio::test]
async fn usage_reports_one_tenant_and_optionally_one_agent() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(
        dir.path(),
        &format!("{}{}", agent_toml("agent-a", ""), agent_toml("agent-b", "")),
    );
    let store = Store::open(dir.path().join("agents.db")).await.unwrap();
    let boot = agents_core::testing::TEST_TENANT_ID;
    store.operator().ensure_tenant(boot, "boot").await.unwrap();
    // Register the agents so usage rows carry their slug.
    store.test_agent_store(&id("agent-a")).await;
    store.test_agent_store(&id("agent-b")).await;
    store
        .record_usage(&record("agent-a", 1000, 500, 14_000))
        .await
        .unwrap();
    store
        .record_usage(&record("agent-a", 2000, 0, 8_000))
        .await
        .unwrap();
    store
        .record_usage(&record("agent-b", 10, 20, 5_000))
        .await
        .unwrap();
    // Another tenant's usage must never show up.
    let other = store
        .operator()
        .create_tenant("other", "user-1")
        .await
        .unwrap();
    store
        .tenant(other.id)
        .record_usage(&UsageRecord {
            agent_key: agents_core::AgentKey::random(),
            ..record("agent-a", 999_999, 888_888, 77_777_777)
        })
        .await
        .unwrap();
    drop(store);

    let today = chrono::Utc::now().date_naive().to_string();
    let boot_id = boot.to_string();
    let out = agentsd(
        &path,
        &[
            "usage", "--tenant", &boot_id, "--agent", "agent-a", "--from", &today, "--to", &today,
        ],
        &[],
    );
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    for line in [
        "tenant: 00000000-0000-4000-8000-000000000001 (boot)",
        "agent: agent-a",
        "model calls: 2",
        "input tokens: 3000",
        "output tokens: 500",
        "cache write tokens: 14",
        "cache read tokens: 6",
        "cost (USD): 0.022000",
    ] {
        assert!(s.contains(line), "missing `{line}` in:\n{s}");
    }
    for leaked in ["999999", "888888", "77.777777", "agent-b"] {
        assert!(!s.contains(leaked), "`{leaked}` leaked into:\n{s}");
    }

    // Whole tenant: totals plus a per-agent breakdown, still without the
    // other tenant.
    let out = agentsd(
        &path,
        &[
            "usage", "--tenant", &boot_id, "--from", &today, "--to", &today,
        ],
        &[],
    );
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains("model calls: 3") && s.contains("cost (USD): 0.027000"));
    assert!(s.contains("by agent:") && s.contains("agent-a") && s.contains("agent-b"));
    assert!(!s.contains("999999"), "{s}");

    // The other tenant sees only its own usage, and its agent is unknown by
    // slug when it never existed there.
    let other_id = other.id.to_string();
    let out = agentsd(
        &path,
        &[
            "usage", "--tenant", &other_id, "--from", &today, "--to", &today,
        ],
        &[],
    );
    let s = text(&out);
    assert!(
        s.contains("model calls: 1") && s.contains("cost (USD): 77.777777"),
        "{s}"
    );
    let out = agentsd(
        &path,
        &[
            "usage", "--tenant", &other_id, "--agent", "agent-b", "--from", &today, "--to", &today,
        ],
        &[],
    );
    assert!(!out.status.success());
    assert!(
        text(&out).contains("unknown agent `agent-b`"),
        "{}",
        text(&out)
    );

    // A range that excludes today has no usage.
    let out = agentsd(
        &path,
        &[
            "usage",
            "--tenant",
            &boot_id,
            "--from",
            "2020-01-01",
            "--to",
            "2020-01-31",
        ],
        &[],
    );
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(
        s.contains("model calls: 0") && s.contains("cost (USD): 0.000000"),
        "{s}"
    );
}

#[tokio::test]
async fn usage_rejects_bad_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = minimal_config(dir.path());
    let store = open_minimal(dir.path()).await;
    let t = store.operator().create_tenant("acme", "u").await.unwrap();
    drop(store);
    let id = t.id.to_string();
    let unknown = "11111111-1111-4111-8111-111111111111";
    let run = |args: &[&str]| {
        let out = agentsd(&path, args, &[]);
        assert!(!out.status.success(), "{}", text(&out));
        text(&out)
    };
    let s = run(&[
        "usage",
        "--tenant",
        unknown,
        "--from",
        "2026-11-01",
        "--to",
        "2026-11-02",
    ]);
    assert!(s.contains(&format!("unknown tenant `{unknown}`")), "{s}");
    let s = run(&[
        "usage",
        "--tenant",
        "nope",
        "--from",
        "2026-11-01",
        "--to",
        "2026-11-02",
    ]);
    assert!(s.contains("invalid tenant id `nope`"), "{s}");
    let s = run(&[
        "usage",
        "--tenant",
        &id,
        "--from",
        "2026-11-05",
        "--to",
        "2026-11-02",
    ]);
    assert!(s.contains("is before --from"), "{s}");
    let s = run(&[
        "usage",
        "--tenant",
        &id,
        "--from",
        "11/01",
        "--to",
        "2026-11-02",
    ]);
    assert!(s.contains("--from"), "{s}");
}

#[tokio::test]
async fn invite_create_prints_the_code_once_and_stores_only_its_hash() {
    let dir = tempfile::tempdir().unwrap();
    let path = minimal_config(dir.path());
    // No database yet: creating an invite creates it (a fresh install can
    // issue the first invite before the daemon ever ran).
    let out = agentsd(&path, &["invite", "create"], &[]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    let code = s
        .lines()
        .find_map(|l| l.strip_prefix("invite code: "))
        .expect("code line")
        .to_owned();
    assert_eq!(code.len(), 43, "{s}");
    assert!(
        s.contains("expires: never") && s.contains("only once"),
        "{s}"
    );
    // stdout carries it exactly once; stderr (logs) never.
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).matches(&code).count(),
        1
    );
    assert!(!String::from_utf8_lossy(&out.stderr).contains(&code));

    // The database holds the invite but not the plaintext code.
    let store = open_minimal(dir.path()).await;
    let invites = store.operator().list_invites().await.unwrap();
    assert_eq!(invites.len(), 1);
    assert!(invites[0].expires_at.is_none() && invites[0].used_at.is_none());
    let raw = std::fs::read(dir.path().join("data").join("agents.db")).unwrap();
    assert!(
        !raw.windows(code.len()).any(|w| w == code.as_bytes()),
        "plaintext code must not be stored"
    );
    // The printed code redeems exactly once.
    let t = store
        .operator()
        .redeem_invite(&code, "acme", "user-9")
        .await
        .unwrap();
    assert_eq!(t.name, "acme");
    assert!(
        store
            .operator()
            .redeem_invite(&code, "again", "user-10")
            .await
            .is_err()
    );
    drop(store);

    // --expires-in sets an expiry; every run prints a different code.
    let out = agentsd(&path, &["invite", "create", "--expires-in", "2h"], &[]);
    let s2 = text(&out);
    assert!(out.status.success(), "{s2}");
    assert!(s2.contains("expires (UTC): "), "{s2}");
    assert!(!s2.contains(&code));
    let store = open_minimal(dir.path()).await;
    let newest = &store.operator().list_invites().await.unwrap()[0];
    let left = newest.expires_at.unwrap() - chrono::Utc::now();
    assert!(
        left > chrono::Duration::minutes(110) && left <= chrono::Duration::hours(2),
        "{left}"
    );

    for bad in ["soon", "0h", "-1d", "5", "1.5h"] {
        let out = agentsd(&path, &["invite", "create", "--expires-in", bad], &[]);
        assert!(!out.status.success(), "{bad}");
        assert!(text(&out).contains("invalid duration"), "{}", text(&out));
    }
    assert_eq!(store.operator().list_invites().await.unwrap().len(), 2);
}

#[tokio::test]
async fn tenant_commands_change_state_and_write_events() {
    let dir = tempfile::tempdir().unwrap();
    let path = minimal_config(dir.path());
    let store = open_minimal(dir.path()).await;
    let a = store
        .operator()
        .create_tenant("Acme Studio", "u1")
        .await
        .unwrap();
    let b = store.operator().create_tenant("Beta", "u2").await.unwrap();
    let (ida, idb) = (a.id.to_string(), b.id.to_string());

    // No agents, bot or token anywhere in the configuration.
    let out = agentsd(&path, &["tenant", "list"], &[]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.lines().next().unwrap().starts_with("ID"), "{s}");
    let line_a = s.lines().find(|l| l.contains(&ida)).unwrap();
    assert!(
        line_a.contains("active") && line_a.contains("default") && line_a.ends_with("Acme Studio"),
        "{s}"
    );
    assert!(s.contains(&idb));

    // suspend / resume (+ idempotent repeat without a second event).
    let out = agentsd(&path, &["tenant", "suspend", &ida], &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("is now suspended"));
    let out = agentsd(&path, &["tenant", "suspend", &ida], &[]);
    assert!(out.status.success() && text(&out).contains("already suspended"));
    assert_eq!(event_kinds(&store, a.id).await, ["created", "suspended"]);
    assert!(
        text(&agentsd(&path, &["tenant", "list"], &[]))
            .lines()
            .any(|l| l.contains(&ida) && l.contains("suspended"))
    );
    let out = agentsd(&path, &["tenant", "resume", &ida], &[]);
    assert!(text(&out).contains("is now active"), "{}", text(&out));
    assert_eq!(
        event_kinds(&store, a.id).await,
        ["created", "suspended", "resumed"]
    );

    // quota / concurrency.
    let out = agentsd(&path, &["tenant", "set-quota", &ida, "12.5"], &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("12.500000 USD"));
    let out = agentsd(&path, &["tenant", "set-concurrency", &ida, "3"], &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(limits(&store, a.id).await, (Some(12_500_000), Some(3)));
    let kinds = event_kinds(&store, a.id).await;
    assert_eq!(
        kinds[3..],
        ["quota_changed", "concurrency_changed"],
        "{kinds:?}"
    );
    let list = text(&agentsd(&path, &["tenant", "list"], &[]));
    let line_a = list.lines().find(|l| l.contains(&ida)).unwrap();
    assert!(
        line_a.contains("12.500000") && line_a.contains(" 3 "),
        "{list}"
    );

    // `default` clears the override.
    let out = agentsd(&path, &["tenant", "set-quota", &ida, "default"], &[]);
    assert!(out.status.success(), "{}", text(&out));
    let out = agentsd(&path, &["tenant", "set-concurrency", &ida, "default"], &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(limits(&store, a.id).await, (None, None));

    // The other tenant was never touched.
    assert_eq!(event_kinds(&store, b.id).await, ["created"]);
    assert_eq!(
        store.operator().tenant(b.id).await.unwrap().unwrap().status,
        agents_core::TenantStatus::Active
    );
}

#[tokio::test]
async fn tenant_commands_reject_unknown_tenants_and_bad_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = minimal_config(dir.path());
    let store = open_minimal(dir.path()).await;
    let t = store.operator().create_tenant("acme", "u").await.unwrap();
    let id = t.id.to_string();
    let before = store.operator().latest_event_id().await.unwrap();
    let unknown = "11111111-1111-4111-8111-111111111111";

    let fail = |args: &[&str], needle: &str| {
        let out = agentsd(&path, args, &[]);
        let s = text(&out);
        assert!(!out.status.success(), "{args:?} should fail: {s}");
        assert!(s.contains(needle), "{args:?}: expected `{needle}` in {s}");
    };
    for cmd in ["suspend", "resume"] {
        fail(&["tenant", cmd, unknown], "unknown tenant");
        fail(&["tenant", cmd, "not-a-uuid"], "invalid tenant id");
    }
    fail(&["tenant", "set-quota", unknown, "5"], "unknown tenant");
    fail(
        &["tenant", "set-concurrency", unknown, "5"],
        "unknown tenant",
    );
    fail(&["tenant", "set-quota", &id, "abc"], "invalid quota");
    fail(&["tenant", "set-quota", &id, "-5"], "must not be negative");
    fail(&["tenant", "set-quota", &id, "NaN"], "invalid quota");
    fail(&["tenant", "set-quota", &id, "inf"], "invalid quota");
    fail(&["tenant", "set-concurrency", &id, "0"], "at least 1");
    fail(
        &["tenant", "set-concurrency", &id, "-2"],
        "invalid concurrency",
    );
    fail(
        &["tenant", "set-concurrency", &id, "1.5"],
        "invalid concurrency",
    );

    // Nothing was written by the failed commands.
    assert_eq!(store.operator().latest_event_id().await.unwrap(), before);
    assert_eq!(limits(&store, t.id).await, (None, None));

    // A tenant that is being deleted cannot be suspended.
    store.operator().mark_deleting(t.id).await.unwrap();
    fail(&["tenant", "suspend", &id], "being deleted");
}

#[test]
fn tenant_commands_need_an_existing_database_but_not_the_full_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = minimal_config(dir.path());
    let out = agentsd(&path, &["tenant", "list"], &[]);
    assert!(!out.status.success());
    assert!(
        text(&out).contains("the platform has not run yet"),
        "{}",
        text(&out)
    );
    assert!(!dir.path().join("data").exists(), "nothing is created");

    let out = agentsd(&dir.path().join("missing.toml"), &["tenant", "list"], &[]);
    assert!(!out.status.success());
    assert!(text(&out).contains("cannot read configuration file"));

    let bad = dir.path().join("nodata.toml");
    std::fs::write(&bad, "public_url = \"https://x\"\n").unwrap();
    let out = agentsd(&bad, &["tenant", "list"], &[]);
    assert!(!out.status.success());
    assert!(text(&out).contains("`data_dir` is required"));
}

/// security-hardening 6.2: `agentsd admin security-events`.
#[tokio::test]
async fn admin_security_events_filters_and_includes_tenantless_rows() {
    use agents_store::{EventDetail, LoginFailure, NewSecurityEvent, SecurityEventKind};
    let dir = tempfile::tempdir().unwrap();
    let path = minimal_config(dir.path());
    let store = open_minimal(dir.path()).await;
    let ta = agents_core::TenantId::from_u128(0xa);
    let tb = agents_core::TenantId::from_u128(0xb);
    let now = chrono::Utc::now();
    let events = store.security_events();
    let ip = |s: &str| Some(s.parse().unwrap());
    let rows = [
        (
            NewSecurityEvent::new(SecurityEventKind::LoginFailed)
                .ip(ip("198.51.100.7"))
                .detail(EventDetail {
                    login_failure: Some(LoginFailure::StateInvalid),
                    ..Default::default()
                }),
            chrono::Duration::hours(1),
        ),
        (
            NewSecurityEvent::new(SecurityEventKind::MemberAdded)
                .tenant(ta)
                .actor("owner-1")
                .subject("user-2")
                .ip(ip("198.51.100.7")),
            chrono::Duration::hours(2),
        ),
        (
            NewSecurityEvent::new(SecurityEventKind::Logout)
                .tenant(tb)
                .actor("user-3")
                .ip(ip("203.0.113.9")),
            chrono::Duration::hours(3),
        ),
        // Outside the default 24 hours.
        (
            NewSecurityEvent::new(SecurityEventKind::LoginFailed).ip(ip("198.51.100.7")),
            chrono::Duration::days(3),
        ),
    ];
    for (e, ago) in &rows {
        events.record(e, now - *ago).await.unwrap();
    }
    let run = |args: &[&str]| {
        let mut all = vec!["admin", "security-events"];
        all.extend_from_slice(args);
        let out = agentsd(&path, &all, &[]);
        assert!(out.status.success(), "{}", text(&out));
        String::from_utf8(out.stdout).unwrap()
    };
    let json = |args: &[&str]| -> Vec<serde_json::Value> {
        let mut all = args.to_vec();
        all.push("--json");
        serde_json::from_str(&run(&all)).unwrap()
    };

    // Default: last 24 hours, all tenants and tenant-less rows, newest first.
    let all = json(&[]);
    let kinds: Vec<&str> = all.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["login_failed", "member_added", "logout"]);
    let first = &all[0];
    assert!(first["tenant"].is_null());
    assert_eq!(first["ip"], "198.51.100.7");
    assert_eq!(
        first["detail"],
        serde_json::json!({"reason": "state_invalid"})
    );
    assert!(first["at"].as_str().unwrap().ends_with('Z'));
    assert!(first["id"].is_i64());
    assert_eq!(all[1]["tenant"], ta.to_string());
    assert_eq!(all[1]["actor"], "owner-1");
    assert_eq!(all[1]["subject"], "user-2");
    assert_eq!(all[1]["detail"], serde_json::json!({}));

    // --since widens the range.
    assert_eq!(json(&["--since", "7d"]).len(), 4);
    assert_eq!(json(&["--since", "90m"]).len(), 1);
    // --ip: every row of that IP, with and without a tenant.
    let by_ip = json(&["--ip", "198.51.100.7"]);
    assert_eq!(by_ip.len(), 2);
    assert!(by_ip.iter().all(|e| e["ip"] == "198.51.100.7"));
    // --tenant only that tenant's rows.
    let by_tenant = json(&["--tenant", &tb.to_string()]);
    assert_eq!(by_tenant.len(), 1);
    assert_eq!(by_tenant[0]["kind"], "logout");
    // --kind, combined with --since.
    assert_eq!(json(&["--kind", "login_failed", "--since", "7d"]).len(), 2);
    // --limit.
    assert_eq!(json(&["--limit", "1", "--since", "7d"]).len(), 1);

    // Table output.
    let table = run(&[]);
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(lines.len(), 4, "{table}");
    assert!(lines[0].starts_with("TIME (UTC)"), "{table}");
    assert!(
        lines[1].contains("login_failed") && lines[1].contains(" - "),
        "{table}"
    );
    assert!(
        lines[1].contains(r#"{"reason":"state_invalid"}"#),
        "{table}"
    );
    assert!(lines[2].contains(&ta.to_string()) && lines[2].contains("owner-1"));
    assert_eq!(run(&["--kind", "invite_locked"]), "no security events\n");
    assert_eq!(json(&["--kind", "invite_locked"]).len(), 0);
}

#[tokio::test]
async fn admin_security_events_rejects_bad_filters() {
    let dir = tempfile::tempdir().unwrap();
    let path = minimal_config(dir.path());
    let _store = open_minimal(dir.path()).await;
    let fail = |args: &[&str], want: &str| {
        let mut all = vec!["admin", "security-events"];
        all.extend_from_slice(args);
        let out = agentsd(&path, &all, &[]);
        assert!(!out.status.success(), "{args:?}");
        assert!(text(&out).contains(want), "{args:?}: {}", text(&out));
    };
    fail(
        &["--kind", "nope"],
        "valid kinds: login_succeeded, login_failed",
    );
    fail(&["--kind", "nope"], "rate_limited");
    fail(&["--since", "yesterday"], "invalid duration");
    fail(&["--tenant", "acme"], "expected a UUID");
    fail(&["--ip", "1.2.3"], "invalid IP address");
    fail(&["--limit", "0"], "--limit");
}

#[test]
fn run_refuses_a_public_listen_address() {
    let mut env = base_env();
    env.push(("ANTHROPIC_API_KEY", API_KEY));
    let s = rejected("\n[server]\nlisten = \"0.0.0.0:8080\"\n", |t| t, &env);
    assert!(s.contains("not a loopback address"), "{s}");
    assert!(s.contains("allow_public_listen = true"), "{s}");
}

fn base_env() -> Vec<(&'static str, &'static str)> {
    vec![
        ("DISCORD_BOT_TOKEN", DISCORD_TOKEN),
        ("AGENTS_MASTER_KEY", MASTER_KEY),
        ("AGENTS_LINK_SIGNING_KEY", "SECRET-LINK-KEY"),
    ]
}

/// Runs `agentsd run` with a configuration (plus the raw `extra` TOML) that
/// must be rejected; returns the output after checking that it failed,
/// created nothing and leaked nothing.
fn rejected(extra: &str, header_edit: impl Fn(String) -> String, env: &[(&str, &str)]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let path = dir.path().join("agents.toml");
    std::fs::write(
        &path,
        header_edit(format!("{}{extra}", config_text(&data, "", ""))),
    )
    .unwrap();
    let out = agentsd(&path, &["run"], env);
    let s = text(&out);
    assert!(!out.status.success(), "must refuse to start:\n{s}");
    assert!(!data.exists(), "nothing created:\n{s}");
    for secret in [API_KEY, DISCORD_TOKEN, "SECRET-LINK-KEY", MASTER_KEY] {
        assert!(!s.contains(secret), "secret leaked:\n{s}");
    }
    s
}

/// The config text without its `[model_provider]` table (and its price).
fn without_provider_table(t: String) -> String {
    let start = t.find("[model_provider]").expect("fixture has the table");
    let price_end = start
        + t[start..]
            .find("cache_read_per_mtok_micros")
            .expect("price lines");
    let end = price_end + t[price_end..].find('\n').unwrap() + 1;
    format!("{}{}", &t[..start], &t[end..])
}

#[test]
fn run_refuses_old_agent_and_discord_blocks_and_missing_model_provider() {
    // Multi-tenancy 2.1: agents and bots are managed in the web console.
    let mut env = base_env();
    env.push(("ANTHROPIC_API_KEY", API_KEY));

    let s = rejected(&agent_toml("ops", ""), |t| t, &env);
    assert!(s.contains("[[agent]]") && s.contains("web console"), "{s}");
    let s = rejected(
        &format!("\n[discord]\nallowed_guilds = [\"{DISCORD_TOKEN}\"]\n"),
        |t| t,
        &env,
    );
    assert!(s.contains("[discord]") && s.contains("web console"), "{s}");

    let s = rejected("", without_provider_table, &env);
    assert!(s.contains("model_provider"), "{s}");
}

#[test]
fn run_with_console_requires_its_client_secret() {
    let mut env = base_env();
    env.push(("ANTHROPIC_API_KEY", API_KEY));
    let s = rejected("\n[console]\nclient_id = \"123\"\n", |t| t, &env);
    assert!(s.contains("DISCORD_CLIENT_SECRET"), "{s}");
}

#[test]
fn run_refuses_missing_provider_credentials_naming_them() {
    let s = rejected("", |t| t, &base_env());
    assert!(s.contains("ANTHROPIC_API_KEY"), "{s}");

    let bedrock_bearer = |t: String| {
        t.replace(
            "[model_provider]\nkind = \"anthropic\"\n",
            "[model_provider]\nkind = \"bedrock\"\nregion = \"us-east-1\"\nauth = \"bearer\"\n",
        )
        .replace("provider = \"anthropic\"", "provider = \"bedrock\"")
    };
    let mut env = base_env();
    env.push(("ANTHROPIC_API_KEY", API_KEY));
    let s = rejected("", bedrock_bearer, &env);
    assert!(s.contains("AWS_BEARER_TOKEN_BEDROCK"), "{s}");
}

#[test]
fn run_refuses_bedrock_sigv4_without_aws_credentials() {
    let sigv4 = |t: String| {
        t.replace(
            "[model_provider]\nkind = \"anthropic\"\n",
            "[model_provider]\nkind = \"bedrock\"\nregion = \"us-east-1\"\n",
        )
        .replace("provider = \"anthropic\"", "provider = \"bedrock\"")
    };
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().display().to_string();
    let mut env = base_env();
    // No AWS environment credentials, an empty home (no ~/.aws), and no
    // instance metadata service.
    env.extend([
        ("HOME", home.as_str()),
        ("AWS_CONFIG_FILE", "/nonexistent/aws-config"),
        (
            "AWS_SHARED_CREDENTIALS_FILE",
            "/nonexistent/aws-credentials",
        ),
        ("AWS_EC2_METADATA_DISABLED", "true"),
    ]);
    let s = rejected("", sigv4, &env);
    assert!(s.to_lowercase().contains("credentials"), "{s}");
    assert!(s.contains("sigv4"), "{s}");
}

/// The quota and concurrency overrides of the account paying for `tenant`
/// (billing-accounts).
async fn limits(
    store: &agents_store::Store,
    tenant: agents_core::TenantId,
) -> (Option<u64>, Option<u32>) {
    let a = store
        .billing()
        .payer(tenant)
        .await
        .unwrap()
        .unwrap()
        .account;
    (a.monthly_quota_micros, a.max_concurrent_runs)
}
