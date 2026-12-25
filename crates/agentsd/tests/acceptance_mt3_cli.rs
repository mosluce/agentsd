//! Acceptance tests (multi-tenancy wave 3, track G1, round 1): the operator
//! CLI (`agentsd invite | tenant | usage`), black-box through the binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agents_core::{AgentKey, RunId, TenantStatus};
use agents_store::{Store, UsageRecord};

const SECRETS: &[(&str, &str)] = &[
    ("DISCORD_BOT_TOKEN", "SECRET-BOT-TOKEN-AAAA1111"),
    ("DISCORD_CLIENT_SECRET", "SECRET-CLIENT-SECRET-BBBB2222"),
    (
        "AGENTS_MASTER_KEY",
        "Q0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0M=",
    ),
    ("ANTHROPIC_API_KEY", "sk-ant-SECRET-CCCC3333"),
];

fn run_in(cwd: Option<&Path>, config: &Path, args: &[&str], with_secrets: bool) -> Output {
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
    cmd.env("NO_COLOR", "1").env("RUST_LOG", "trace");
    if with_secrets {
        for (k, v) in SECRETS {
            cmd.env(k, v);
        }
    }
    if let Some(c) = cwd {
        cmd.current_dir(c);
    }
    cmd.output().unwrap()
}

fn run(config: &Path, args: &[&str]) -> Output {
    run_in(None, config, args, false)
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

fn no_panic(s: &str) {
    assert!(!s.contains("panicked"), "{s}");
}

#[tokio::test]
async fn invite_create_hides_secrets_and_survives_trace_logging() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let out = run_in(None, &path, &["invite", "create"], true);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    let code = s
        .lines()
        .find_map(|l| l.strip_prefix("invite code: "))
        .expect("code line")
        .to_owned();
    // With RUST_LOG=trace the code still shows exactly once in all output.
    assert_eq!(s.matches(&code).count(), 1, "{s}");
    for (_, v) in SECRETS {
        assert!(!s.contains(v), "secret leaked: {s}");
    }
    // The code is not written anywhere under the data dir (db, wal, logs).
    for entry in std::fs::read_dir(dir.path().join("data")).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        assert!(!bytes.windows(code.len()).any(|w| w == code.as_bytes()));
    }
    let st = store(dir.path()).await;
    assert_eq!(st.operator().list_invites().await.unwrap().len(), 1);
}

#[tokio::test]
async fn invite_create_rejects_huge_or_odd_durations_without_panic() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    for bad in [
        "99999999999999999999d",
        "9223372036854775807w",
        "1H",
        " ",
        "1 d",
        "1d1h",
    ] {
        let out = run(&path, &["invite", "create", "--expires-in", bad]);
        let s = text(&out);
        assert!(!out.status.success(), "{bad}: {s}");
        no_panic(&s);
        assert!(s.contains("duration"), "{bad}: {s}");
    }
    // No invite was created by the failed attempts.
    let st = store(dir.path()).await;
    assert!(st.operator().list_invites().await.unwrap().is_empty());
}

#[tokio::test]
async fn parallel_invite_creation_yields_distinct_codes() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    // First run creates the database; then race several creators.
    assert!(run(&path, &["invite", "create"]).status.success());
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let p = path.clone();
            std::thread::spawn(move || run(&p, &["invite", "create"]))
        })
        .collect();
    let mut codes = std::collections::HashSet::new();
    for h in handles {
        let out = h.join().unwrap();
        let s = text(&out);
        assert!(out.status.success(), "{s}");
        let code = s
            .lines()
            .find_map(|l| l.strip_prefix("invite code: "))
            .unwrap();
        assert!(codes.insert(code.to_owned()), "duplicate code");
    }
    let st = store(dir.path()).await;
    assert_eq!(st.operator().list_invites().await.unwrap().len(), 7);
}

#[tokio::test]
async fn concurrent_suspend_writes_a_single_event() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    let t = st.operator().create_tenant("acme", "u").await.unwrap();
    let id = t.id.to_string();
    let handles: Vec<_> = (0..5)
        .map(|_| {
            let (p, id) = (path.clone(), id.clone());
            std::thread::spawn(move || run(&p, &["tenant", "suspend", &id]))
        })
        .collect();
    for h in handles {
        let out = h.join().unwrap();
        let s = text(&out);
        assert!(out.status.success(), "{s}");
        no_panic(&s);
    }
    let kinds: Vec<String> = st
        .operator()
        .events_after(0, 100)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.tenant_id == t.id)
        .map(|e| e.kind.to_string())
        .collect();
    assert_eq!(kinds, ["created", "suspended"], "{kinds:?}");
}

#[tokio::test]
async fn resume_of_active_tenant_is_a_noop_without_event() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    let t = st.operator().create_tenant("acme", "u").await.unwrap();
    let before = st.operator().latest_event_id().await.unwrap();
    let out = run(&path, &["tenant", "resume", &t.id.to_string()]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("already active"), "{}", text(&out));
    assert_eq!(st.operator().latest_event_id().await.unwrap(), before);
}

#[tokio::test]
async fn tenant_values_edge_cases() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    let t = st.operator().create_tenant("acme", "u").await.unwrap();
    let id = t.id.to_string();
    let before = st.operator().latest_event_id().await.unwrap();
    for (args, needle) in [
        (vec!["tenant", "set-quota", &id, "1e400"], "invalid"),
        (vec!["tenant", "set-quota", &id, "1e30"], "too large"),
        (vec!["tenant", "set-quota", &id, ""], "invalid quota"),
        (vec!["tenant", "set-quota", &id, "$5"], "invalid quota"),
        (vec!["tenant", "set-quota", &id, "-0.0000001"], "negative"),
        (
            vec!["tenant", "set-concurrency", &id, "99999999999"],
            "invalid concurrency",
        ),
        (
            vec!["tenant", "set-concurrency", &id, ""],
            "invalid concurrency",
        ),
        (
            vec!["tenant", "set-concurrency", &id, "+-1"],
            "invalid concurrency",
        ),
    ] {
        let out = run(&path, &args);
        let s = text(&out);
        assert!(!out.status.success(), "{args:?}: {s}");
        no_panic(&s);
        assert!(s.contains(needle), "{args:?}: expected `{needle}` in {s}");
    }
    assert_eq!(st.operator().latest_event_id().await.unwrap(), before);

    // Zero quota is a legitimate "no spending" setting.
    let out = run(&path, &["tenant", "set-quota", &id, "0"]);
    assert!(out.status.success(), "{}", text(&out));
    let t2 = st.billing().payer(t.id).await.unwrap().unwrap().account;
    assert_eq!(t2.monthly_quota_micros, Some(0));
    let out = run(&path, &["tenant", "set-quota", &id, "0.1234567"]);
    assert!(out.status.success(), "{}", text(&out));
    let t2 = st.billing().payer(t.id).await.unwrap().unwrap().account;
    assert_eq!(t2.monthly_quota_micros, Some(123_457));
}

#[tokio::test]
async fn uppercase_tenant_id_is_accepted_or_rejected_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    let t = st.operator().create_tenant("acme", "u").await.unwrap();
    let upper = t.id.to_string().to_uppercase();
    let out = run(&path, &["tenant", "suspend", &upper]);
    let s = text(&out);
    no_panic(&s);
    if out.status.success() {
        assert_eq!(
            st.operator().tenant(t.id).await.unwrap().unwrap().status,
            TenantStatus::Suspended
        );
    } else {
        assert!(s.contains("tenant"), "{s}");
    }
}

#[tokio::test]
async fn cli_works_from_any_cwd_and_ignores_unrelated_invalid_config_sections() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.toml");
    std::fs::write(
        &path,
        "data_dir = \"data\"\n[discord]\nbogus = true\n[[agent]]\nid = \"BAD SLUG!!\"\n",
    )
    .unwrap();
    let st = store(dir.path()).await;
    st.operator().create_tenant("acme", "u").await.unwrap();
    drop(st);
    let elsewhere = tempfile::tempdir().unwrap();
    let out = run_in(Some(elsewhere.path()), &path, &["tenant", "list"], false);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains("acme"), "{s}");
    assert!(!elsewhere.path().join("data").exists());
}

#[tokio::test]
async fn tenant_list_on_empty_database_and_missing_data_dir_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    drop(store(dir.path()).await);
    let out = run(&path, &["tenant", "list"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("no tenants"));

    let bad = dir.path().join("nodir.toml");
    std::fs::write(&bad, "# nothing\n").unwrap();
    let out = run(&bad, &["tenant", "list"]);
    assert!(!out.status.success());
    assert!(text(&out).contains("data_dir"), "{}", text(&out));
    no_panic(&text(&out));
}

#[tokio::test]
async fn usage_never_crosses_tenants_even_with_foreign_agent_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    let a = st.operator().create_tenant("a", "ua").await.unwrap();
    let b = st.operator().create_tenant("b", "ub").await.unwrap();
    let key_b = AgentKey::random();
    let rec = UsageRecord {
        agent_key: key_b,
        conversation_id: None,
        run_id: RunId::new(),
        provider: "anthropic".into(),
        model: "m".into(),
        input_tokens: 4242,
        output_tokens: 1,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: 31_415_926,
    };
    st.tenant(b.id).record_usage(&rec).await.unwrap();
    drop(st);
    let today = chrono::Utc::now().date_naive().to_string();
    let out = run(
        &path,
        &[
            "usage",
            "--tenant",
            &a.id.to_string(),
            "--agent",
            &key_b.to_string(),
            "--from",
            &today,
            "--to",
            &today,
        ],
    );
    let s = text(&out);
    assert!(!s.contains("31.415926") && !s.contains("4242"), "{s}");
    assert!(!s.contains(&b.id.to_string()), "{s}");
}

#[tokio::test]
async fn usage_range_and_argument_edge_cases_do_not_panic() {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    let a = st.operator().create_tenant("a", "ua").await.unwrap();
    drop(st);
    let id = a.id.to_string();
    let out = run(
        &path,
        &[
            "usage",
            "--tenant",
            &id,
            "--from",
            "2028-02-29",
            "--to",
            "2028-02-29",
        ],
    );
    assert!(out.status.success(), "{}", text(&out));
    let out = run(
        &path,
        &[
            "usage",
            "--tenant",
            &id,
            "--from",
            "2027-02-29",
            "--to",
            "2027-03-01",
        ],
    );
    assert!(!out.status.success());
    no_panic(&text(&out));
    let out = run(&path, &["usage", "--tenant", &id]);
    assert!(!out.status.success());
    no_panic(&text(&out));
    let out = run(
        &path,
        &[
            "usage",
            "--tenant",
            &id,
            "--from",
            "2026-01-01",
            "--to",
            "+262142-12-31",
        ],
    );
    no_panic(&text(&out));
}
