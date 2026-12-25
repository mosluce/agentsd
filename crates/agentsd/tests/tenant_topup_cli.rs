//! tenant-quota-topup 3.1: `agentsd tenant topup | topups` and the
//! `tenant list` top-up column, black-box through the binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agents_store::{QuotaEntryKind, Store, TenantEventKind};

fn run(config: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(config).args(args);
    cmd.env_remove("AGENTS_CONFIG").env("NO_COLOR", "1");
    cmd.output().unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

async fn setup() -> (tempfile::TempDir, PathBuf, Store) {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("agents.toml");
    std::fs::write(&config, "data_dir = \"data\"\n").unwrap();
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let store = Store::open(dir.path().join("data").join("agents.db"))
        .await
        .unwrap();
    (dir, config, store)
}

/// usage-metering「加購並查詢」.
#[tokio::test]
async fn topup_then_list_shows_the_entry_and_balance() {
    let (_dir, config, st) = setup().await;
    let t = st.operator().create_tenant("acme", "u").await.unwrap();
    let id = t.id.to_string();
    let before = st.operator().latest_event_id().await.unwrap();

    let out = run(
        &config,
        &["tenant", "topup", &id, "10", "--note", "11 月加購"],
    );
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains("top-up of 10.000000 USD"), "{s}");
    assert!(s.contains("balance is now 10.000000 USD"), "{s}");

    let events = st.operator().events_after(before, 10).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, TenantEventKind::QuotaChanged);

    let out = run(&config, &["tenant", "topups", &id]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains("topup"), "{s}");
    assert!(s.contains("11 月加購"), "{s}");
    assert!(s.contains("balance: 10.000000 USD"), "{s}");

    let out = run(&config, &["tenant", "list"]);
    let s = text(&out);
    assert!(s.contains("TOPUP (USD)"), "{s}");
    assert!(s.contains("10.000000"), "{s}");
}

#[tokio::test]
async fn negative_amount_is_a_correction_that_cannot_go_below_zero() {
    let (_dir, config, st) = setup().await;
    let t = st.operator().create_tenant("acme", "u").await.unwrap();
    let id = t.id.to_string();
    run(&config, &["tenant", "topup", &id, "5", "--note", "start"]);

    // usage-metering「更正不能讓餘額為負」.
    let out = run(&config, &["tenant", "topup", &id, "-10", "--note", "oops"]);
    assert!(!out.status.success());
    assert!(text(&out).contains("below 0"), "{}", text(&out));
    assert_eq!(
        st.tenant(t.id)
            .topup_balance()
            .await
            .unwrap()
            .balance_micros,
        5_000_000
    );

    let out = run(&config, &["tenant", "topup", &id, "-2.5", "--note", "fix"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("correction of -2.500000 USD"));
    let ledger = st.tenant(t.id).quota_ledger().await.unwrap();
    assert_eq!(ledger.last().unwrap().kind, QuotaEntryKind::Adjust);
    assert_eq!(
        st.tenant(t.id)
            .topup_balance()
            .await
            .unwrap()
            .balance_micros,
        2_500_000
    );
}

/// usage-metering「缺少備註」「不存在的租戶」 and other refusals: nothing
/// is written.
#[tokio::test]
async fn invalid_requests_write_nothing() {
    let (_dir, config, st) = setup().await;
    let t = st.operator().create_tenant("acme", "u").await.unwrap();
    let id = t.id.to_string();
    let unknown = "00000000-0000-4000-8000-000000000000";
    let before = st.operator().latest_event_id().await.unwrap();
    for (args, needle) in [
        (vec!["tenant", "topup", &id, "10"], "--note"),
        (
            vec!["tenant", "topup", &id, "10", "--note", "  "],
            "note is required",
        ),
        (
            vec!["tenant", "topup", &id, "0", "--note", "x"],
            "must not be 0",
        ),
        (
            vec!["tenant", "topup", &id, "abc", "--note", "x"],
            "invalid amount",
        ),
        (
            vec!["tenant", "topup", &id, "1e400", "--note", "x"],
            "invalid amount",
        ),
        (
            vec!["tenant", "topup", unknown, "10", "--note", "x"],
            "unknown tenant",
        ),
        (
            vec!["tenant", "topup", "nope", "10", "--note", "x"],
            "invalid tenant id",
        ),
        (vec!["tenant", "topups", unknown], "unknown tenant"),
    ] {
        let out = run(&config, &args);
        let s = text(&out);
        assert!(!out.status.success(), "{args:?}: {s}");
        assert!(!s.contains("panicked"), "{s}");
        assert!(s.contains(needle), "{args:?}: expected `{needle}` in {s}");
    }
    assert_eq!(st.operator().latest_event_id().await.unwrap(), before);
    assert!(st.tenant(t.id).quota_ledger().await.unwrap().is_empty());

    let out = run(&config, &["tenant", "topups", &id]);
    assert!(text(&out).contains("has no top-ups"));
}
