//! Acceptance tests (multi-tenancy wave 3, track G1, round 2): the operator
//! CLI through the binary. Round 2 covers the end-to-end invite lifecycle
//! (printed code redeems exactly once), event streams per command, list
//! output after changes, usage by slug / period boundaries / deleted agents,
//! behaviour on a missing database, and help output.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantStatus};
use agents_store::{AgentDefinition, Store, StoreError, UsageRecord};

fn run(config: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(config).args(args);
    for k in [
        "AGENTS_CONFIG",
        "DISCORD_BOT_TOKEN",
        "DISCORD_CLIENT_SECRET",
        "AGENTS_MASTER_KEY",
        "ANTHROPIC_API_KEY",
        "AWS_PROFILE",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("NO_COLOR", "1");
    cmd.output().unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn config(dir: &Path) -> PathBuf {
    let p = dir.join("agents.toml");
    std::fs::write(&p, "data_dir = \"data\"\n").unwrap();
    p
}

async fn store(dir: &Path) -> Store {
    std::fs::create_dir_all(dir.join("data")).unwrap();
    Store::open(dir.join("data").join("agents.db"))
        .await
        .unwrap()
}

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.into(),
        model: "claude-test".into(),
        effort: Effort::Medium,
        network: NetworkMode::None,
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

fn usage(key: AgentKey, input: u64, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: key,
        conversation_id: None,
        run_id: RunId::new(),
        provider: "anthropic".into(),
        model: "m".into(),
        input_tokens: input,
        output_tokens: 7,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

fn code_of(s: &str) -> String {
    s.lines()
        .find_map(|l| l.strip_prefix("invite code: "))
        .expect("invite code line")
        .trim()
        .to_owned()
}

async fn kinds_for(st: &Store, t: agents_core::TenantId) -> Vec<String> {
    st.operator()
        .events_after(0, 1000)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.tenant_id == t)
        .map(|e| e.kind.to_string())
        .collect()
}

#[tokio::test]
async fn printed_invite_code_redeems_exactly_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let out = run(&path, &["invite", "create"]);
    assert!(out.status.success(), "{}", text(&out));
    let code = code_of(&text(&out));
    assert!(code.len() >= 20, "code too short: {}", code.len());
    let st = store(dir.path()).await;
    let t = st
        .operator()
        .redeem_invite(&code, "acme", "user-1")
        .await
        .unwrap();
    assert_eq!(t.name, "acme");
    let again = st.operator().redeem_invite(&code, "evil", "user-2").await;
    assert!(matches!(again, Err(StoreError::InvalidInvite)));
    // A second `invite create` yields a different code, not a reprint.
    let out2 = run(&path, &["invite", "create"]);
    assert_ne!(code_of(&text(&out2)), code);
}

#[tokio::test]
async fn invite_expiry_is_applied() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let before = chrono::Utc::now();
    let out = run(&path, &["invite", "create", "--expires-in", "2h"]);
    assert!(out.status.success(), "{}", text(&out));
    let st = store(dir.path()).await;
    let inv = st.operator().list_invites().await.unwrap();
    assert_eq!(inv.len(), 1);
    let exp = inv[0].expires_at.expect("expiry set");
    let delta = (exp - before).num_minutes();
    assert!((118..=122).contains(&delta), "delta {delta}");
    assert!(inv[0].used_at.is_none());

    // No --expires-in means no expiry.
    let out = run(&path, &["invite", "create"]);
    assert!(out.status.success());
    assert!(text(&out).contains("never"), "{}", text(&out));
    let inv = st.operator().list_invites().await.unwrap();
    assert!(inv[0].expires_at.is_none());
}

#[tokio::test]
async fn invalid_expiry_values_leave_no_invite_and_name_the_problem() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    for bad in ["0m", "-5m", "abc", "10", "5y", "1.5h"] {
        let out = run(&path, &["invite", "create", "--expires-in", bad]);
        assert!(!out.status.success(), "{bad}");
        assert!(text(&out).contains("duration"), "{bad}: {}", text(&out));
        assert!(!text(&out).contains("invite code"), "{bad}");
    }
    let st = store(dir.path()).await;
    assert!(st.operator().list_invites().await.unwrap().is_empty());
}

#[tokio::test]
async fn every_state_change_writes_its_event_kind_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    let t = st.operator().create_tenant("acme", "u").await.unwrap();
    let id = t.id.to_string();
    for args in [
        vec!["tenant", "suspend", &id],
        vec!["tenant", "resume", &id],
        vec!["tenant", "set-quota", &id, "25"],
        vec!["tenant", "set-concurrency", &id, "3"],
        vec!["tenant", "set-quota", &id, "default"],
        vec!["tenant", "set-concurrency", &id, "default"],
    ] {
        let out = run(&path, &args);
        assert!(out.status.success(), "{args:?}: {}", text(&out));
    }
    assert_eq!(
        kinds_for(&st, t.id).await,
        [
            "created",
            "suspended",
            "resumed",
            "quota_changed",
            "concurrency_changed",
            "quota_changed",
            "concurrency_changed"
        ]
    );
    let t2 = st.operator().tenant(t.id).await.unwrap().unwrap();
    assert_eq!(t2.status, TenantStatus::Active);
    let acct = st.billing().payer(t.id).await.unwrap().unwrap().account;
    assert_eq!(acct.monthly_quota_micros, None);
    assert_eq!(acct.max_concurrent_runs, None);
}

#[tokio::test]
async fn changes_target_only_the_named_tenant() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    let a = st.operator().create_tenant("a", "ua").await.unwrap();
    let b = st.operator().create_tenant("b", "ub").await.unwrap();
    assert!(
        run(&path, &["tenant", "suspend", &a.id.to_string()])
            .status
            .success()
    );
    assert!(
        run(&path, &["tenant", "set-quota", &a.id.to_string(), "5"])
            .status
            .success()
    );
    let b2 = st.operator().tenant(b.id).await.unwrap().unwrap();
    assert_eq!(b2.status, TenantStatus::Active);
    let acct = st.billing().payer(b.id).await.unwrap().unwrap().account;
    assert_eq!(acct.monthly_quota_micros, None);
    assert_eq!(kinds_for(&st, b.id).await, ["created"]);
}

#[tokio::test]
async fn unknown_and_malformed_tenant_ids_fail_cleanly_with_no_event() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    st.operator().create_tenant("a", "ua").await.unwrap();
    let before = st.operator().latest_event_id().await.unwrap();
    let unknown = agents_core::TenantId::random().to_string();
    for args in [
        vec!["tenant", "suspend", &unknown],
        vec!["tenant", "resume", &unknown],
        vec!["tenant", "set-quota", &unknown, "5"],
        vec!["tenant", "set-concurrency", &unknown, "2"],
        vec![
            "usage",
            "--tenant",
            &unknown,
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-02",
        ],
    ] {
        let out = run(&path, &args);
        let s = text(&out);
        assert!(!out.status.success(), "{args:?}");
        assert!(s.contains("unknown tenant"), "{args:?}: {s}");
        assert!(!s.contains("panicked"), "{s}");
    }
    for args in [
        vec!["tenant", "suspend", "not-a-uuid"],
        vec!["tenant", "set-quota", "123", "5"],
        vec!["tenant", "set-concurrency", "", "2"],
    ] {
        let out = run(&path, &args);
        assert!(!out.status.success(), "{args:?}");
        assert!(text(&out).contains("invalid tenant id"), "{}", text(&out));
    }
    assert_eq!(st.operator().latest_event_id().await.unwrap(), before);
}

#[tokio::test]
async fn deleting_tenant_cannot_be_suspended_or_resumed() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    let t = st.operator().create_tenant("gone", "u").await.unwrap();
    assert!(st.operator().mark_deleting(t.id).await.unwrap());
    let before = st.operator().latest_event_id().await.unwrap();
    for verb in ["suspend", "resume"] {
        let out = run(&path, &["tenant", verb, &t.id.to_string()]);
        assert!(!out.status.success(), "{verb}");
        assert!(text(&out).contains("deleted") || text(&out).contains("deleting"));
    }
    assert_eq!(st.operator().latest_event_id().await.unwrap(), before);
    assert_eq!(
        st.operator().tenant(t.id).await.unwrap().unwrap().status,
        TenantStatus::Deleting
    );
}

#[tokio::test]
async fn tenant_list_reflects_changes_and_is_sanitised() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    let a = st.operator().create_tenant("alpha", "ua").await.unwrap();
    let b = st
        .operator()
        .create_tenant("be\u{1b}[31mta\nINJECT", "ub")
        .await
        .unwrap();
    run(&path, &["tenant", "suspend", &a.id.to_string()]);
    run(&path, &["tenant", "set-quota", &a.id.to_string(), "12.5"]);
    run(
        &path,
        &["tenant", "set-concurrency", &a.id.to_string(), "4"],
    );
    let out = run(&path, &["tenant", "list"]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(!s.contains('\u{1b}'), "escape leaked");
    let line_a = s.lines().find(|l| l.contains(&a.id.to_string())).unwrap();
    assert!(line_a.contains("suspended"), "{line_a}");
    assert!(line_a.contains("12.500000"), "{line_a}");
    assert!(line_a.contains("alpha"));
    // The newline in tenant b's name must not produce a forged line.
    assert!(!s.lines().any(|l| l.starts_with("INJECT")), "{s}");
    let line_b = s.lines().find(|l| l.contains(&b.id.to_string())).unwrap();
    assert!(
        line_b.contains("active") && line_b.contains("default"),
        "{line_b}"
    );
    assert!(s.find(&a.id.to_string()) < s.find(&b.id.to_string()));
}

#[tokio::test]
async fn missing_database_is_an_error_and_is_not_created_by_read_commands() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let id = agents_core::TenantId::random().to_string();
    for args in [
        vec!["tenant", "list"],
        vec!["tenant", "suspend", &id],
        vec!["tenant", "set-quota", &id, "1"],
        vec![
            "usage",
            "--tenant",
            &id,
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-01",
        ],
    ] {
        let out = run(&path, &args);
        assert!(!out.status.success(), "{args:?}");
        assert!(!text(&out).contains("panicked"));
    }
    assert!(!dir.path().join("data").join("agents.db").exists());
}

#[tokio::test]
async fn usage_by_slug_key_and_period_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    let a = st.operator().create_tenant("a", "ua").await.unwrap();
    let ts = st.tenant(a.id);
    let ops = ts.create_agent(def("ops")).await.unwrap();
    let dev = ts.create_agent(def("dev")).await.unwrap();
    ts.record_usage(&usage(ops.key, 1000, 1_500_000))
        .await
        .unwrap();
    ts.record_usage(&usage(ops.key, 2000, 500_000))
        .await
        .unwrap();
    ts.record_usage(&usage(dev.key, 31337, 9_000_000))
        .await
        .unwrap();
    drop(st);
    let id = a.id.to_string();
    let today = chrono::Utc::now().date_naive();
    let t = today.to_string();
    let y = (today - chrono::Duration::days(1)).to_string();
    let tm = (today + chrono::Duration::days(1)).to_string();

    let out = run(&path, &["usage", "--tenant", &id, "--from", &t, "--to", &t]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains("model calls: 3"), "{s}");
    assert!(s.contains("cost (USD): 11.000000"), "{s}");
    assert!(s.contains("ops") && s.contains("dev"), "{s}");

    for sel in [ops.definition.slug.to_string(), ops.key.to_string()] {
        let out = run(
            &path,
            &[
                "usage", "--tenant", &id, "--agent", &sel, "--from", &t, "--to", &t,
            ],
        );
        let s = text(&out);
        assert!(out.status.success(), "{sel}: {s}");
        assert!(s.contains("model calls: 2"), "{s}");
        assert!(s.contains("input tokens: 3000"), "{s}");
        assert!(s.contains("cost (USD): 2.000000"), "{s}");
        assert!(!s.contains("31337"), "{s}");
    }

    for (from, to) in [(&y, &y), (&tm, &tm)] {
        let out = run(
            &path,
            &["usage", "--tenant", &id, "--from", from, "--to", to],
        );
        assert!(out.status.success(), "{}", text(&out));
        assert!(text(&out).contains("model calls: 0"), "{}", text(&out));
        assert!(text(&out).contains("cost (USD): 0.000000"));
    }
    let out = run(
        &path,
        &["usage", "--tenant", &id, "--from", &y, "--to", &tm],
    );
    assert!(text(&out).contains("model calls: 3"), "{}", text(&out));

    let out = run(
        &path,
        &[
            "usage", "--tenant", &id, "--agent", "nope", "--from", &t, "--to", &t,
        ],
    );
    assert!(!out.status.success());
    assert!(text(&out).contains("unknown agent"), "{}", text(&out));
    let out = run(&path, &["usage", "--tenant", &id, "--from", &t, "--to", &y]);
    assert!(!out.status.success());
    assert!(!text(&out).contains("panicked"));
}

#[tokio::test]
async fn usage_slug_is_tenant_scoped_and_survives_agent_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    let a = st.operator().create_tenant("a", "ua").await.unwrap();
    let b = st.operator().create_tenant("b", "ub").await.unwrap();
    let ka = st.tenant(a.id).create_agent(def("ops")).await.unwrap();
    let kb = st.tenant(b.id).create_agent(def("ops")).await.unwrap();
    st.tenant(a.id)
        .record_usage(&usage(ka.key, 111, 1_000_000))
        .await
        .unwrap();
    st.tenant(b.id)
        .record_usage(&usage(kb.key, 222222, 8_000_000))
        .await
        .unwrap();
    let t = chrono::Utc::now().date_naive().to_string();
    let aid = a.id.to_string();

    let out = run(
        &path,
        &[
            "usage", "--tenant", &aid, "--agent", "ops", "--from", &t, "--to", &t,
        ],
    );
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains("input tokens: 111"), "{s}");
    assert!(
        !s.contains("222222") && !s.contains(&kb.key.to_string()),
        "{s}"
    );

    // Delete tenant a's agent; its usage remains reportable by slug.
    st.tenant(a.id).delete_agent(ka.key).await.unwrap();
    let out = run(
        &path,
        &[
            "usage", "--tenant", &aid, "--agent", "ops", "--from", &t, "--to", &t,
        ],
    );
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains("input tokens: 111"), "{s}");
    assert!(!s.contains("222222"), "{s}");
}

#[test]
fn help_lists_operator_subcommands_and_missing_config_is_readable() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope.toml");
    for (args, needles) in [
        (vec!["--help"], vec!["invite", "tenant", "usage", "run"]),
        (
            vec!["tenant", "--help"],
            vec!["list", "suspend", "resume", "set-quota", "set-concurrency"],
        ),
        (vec!["invite", "create", "--help"], vec!["expires-in"]),
        (
            vec!["usage", "--help"],
            vec!["--tenant", "--agent", "--from", "--to"],
        ),
    ] {
        let out = run(&missing, &args);
        assert!(out.status.success(), "{args:?}: {}", text(&out));
        for n in needles {
            assert!(text(&out).contains(n), "{args:?} lacks {n}");
        }
    }
    let out = run(&missing, &["tenant", "list"]);
    assert!(!out.status.success());
    assert!(text(&out).contains("configuration"), "{}", text(&out));
}
