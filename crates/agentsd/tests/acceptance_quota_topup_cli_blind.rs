//! Blind acceptance tests for tenant-quota-topup: the operator CLI
//! (`agentsd tenant topup | topups | list`), black-box through the binary.
//! Derived from usage-metering "營運者管理加購的 CLI".

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agents_core::TenantId;
use agents_store::{QuotaEntryKind, Store};

const USD: u64 = 1_000_000;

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

async fn setup() -> (tempfile::TempDir, PathBuf, Store, TenantId, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = config(dir.path());
    let st = store(dir.path()).await;
    let t = st.operator().create_tenant("acme", "u").await.unwrap().id;
    let id = t.to_string();
    (dir, path, st, t, id)
}

/// "加購並查詢".
#[tokio::test]
async fn topup_then_list_shows_entry_note_and_balance() {
    let (_d, path, st, t, id) = setup().await;
    let out = run(
        &path,
        &["tenant", "topup", &id, "10", "--note", "11 月加購"],
    );
    assert!(out.status.success(), "{}", text(&out));
    let b = st.tenant(t).topup_balance().await.unwrap();
    assert_eq!(b.balance_micros, 10 * USD);

    let out = run(&path, &["tenant", "topups", &id]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains("11 月加購"), "{s}");
    assert!(s.contains("10.0"), "{s}");
    assert!(
        s.to_lowercase().contains("balance") || s.contains("餘額"),
        "{s}"
    );
}

/// "缺少備註": rejected, explains the note is needed, nothing written.
#[tokio::test]
async fn missing_note_is_rejected() {
    let (_d, path, st, t, id) = setup().await;
    let out = run(&path, &["tenant", "topup", &id, "10"]);
    let s = text(&out);
    assert!(!out.status.success(), "{s}");
    assert!(s.contains("note"), "{s}");
    for args in [
        vec!["tenant", "topup", &id, "10", "--note", ""],
        vec!["tenant", "topup", &id, "10", "--note", "   "],
    ] {
        let out = run(&path, &args);
        let s = text(&out);
        assert!(!out.status.success(), "{args:?}: {s}");
        assert!(s.contains("note"), "{args:?}: {s}");
        assert!(!s.contains("panicked"), "{s}");
    }
    assert!(st.tenant(t).quota_ledger().await.unwrap().is_empty());
}

/// "不存在的租戶": reports the tenant does not exist, writes nothing.
#[tokio::test]
async fn unknown_tenant_is_reported() {
    let (_d, path, st, _t, _id) = setup().await;
    let ghost = TenantId::random();
    let out = run(
        &path,
        &["tenant", "topup", &ghost.to_string(), "10", "--note", "x"],
    );
    let s = text(&out);
    assert!(!out.status.success(), "{s}");
    let l = s.to_lowercase();
    assert!(
        l.contains("not found")
            || l.contains("no such")
            || l.contains("does not exist")
            || l.contains("unknown"),
        "{s}"
    );
    assert!(st.tenant(ghost).quota_ledger().await.unwrap().is_empty());
}

/// "更正加購" through the CLI, and the listing shows both rows.
#[tokio::test]
async fn negative_amount_is_a_correction() {
    let (_d, path, st, t, id) = setup().await;
    assert!(
        run(&path, &["tenant", "topup", &id, "100", "--note", "order 1"])
            .status
            .success()
    );
    let out = run(
        &path,
        &["tenant", "topup", &id, "-90", "--note", "typo fix"],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        st.tenant(t).topup_balance().await.unwrap().balance_micros,
        10 * USD
    );
    let ledger = st.tenant(t).quota_ledger().await.unwrap();
    assert_eq!(ledger.len(), 2);
    assert_eq!(ledger[1].kind, QuotaEntryKind::Adjust);
    let s = text(&run(&path, &["tenant", "topups", &id]));
    assert!(s.contains("order 1") && s.contains("typo fix"), "{s}");
    assert!(s.contains("-90") || s.contains("−90"), "{s}");
}

/// "更正不能讓餘額為負" through the CLI.
#[tokio::test]
async fn correction_below_zero_is_rejected() {
    let (_d, path, st, t, id) = setup().await;
    assert!(
        run(&path, &["tenant", "topup", &id, "5", "--note", "a"])
            .status
            .success()
    );
    let out = run(&path, &["tenant", "topup", &id, "-10", "--note", "b"]);
    let s = text(&out);
    assert!(!out.status.success(), "{s}");
    assert!(!s.contains("panicked"), "{s}");
    assert_eq!(
        st.tenant(t).topup_balance().await.unwrap().balance_micros,
        5 * USD
    );
    assert_eq!(st.tenant(t).quota_ledger().await.unwrap().len(), 1);
}

#[tokio::test]
async fn invalid_amounts_are_rejected() {
    let (_d, path, st, t, id) = setup().await;
    for amt in ["abc", "", "$5", "0", "1e400"] {
        let out = run(&path, &["tenant", "topup", &id, amt, "--note", "x"]);
        let s = text(&out);
        assert!(!out.status.success(), "{amt:?}: {s}");
        assert!(!s.contains("panicked"), "{s}");
    }
    assert!(st.tenant(t).quota_ledger().await.unwrap().is_empty());
    // Fractions are accepted in USD.
    let out = run(&path, &["tenant", "topup", &id, "2.5", "--note", "x"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        st.tenant(t).topup_balance().await.unwrap().balance_micros,
        2_500_000
    );
}

/// "租戶列表 SHALL 顯示每個租戶的加購餘額".
#[tokio::test]
async fn tenant_list_shows_topup_balance() {
    let (_d, path, st, _t, id) = setup().await;
    // Another owner: its own billing account (billing-accounts).
    let other = st.operator().create_tenant("beta", "u2").await.unwrap().id;
    assert!(
        run(&path, &["tenant", "topup", &id, "7.25", "--note", "x"])
            .status
            .success()
    );
    let out = run(&path, &["tenant", "list"]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    let acme = s.lines().find(|l| l.contains(&id)).expect(&s);
    assert!(acme.contains("7.25"), "{s}");
    let beta = s
        .lines()
        .find(|l| l.contains(&other.to_string()))
        .expect(&s);
    assert!(!beta.contains("7.25"), "{s}");
}

/// Topups listing for an unknown tenant fails cleanly; for a tenant without
/// entries it succeeds and shows a zero balance.
#[tokio::test]
async fn topups_for_empty_and_unknown_tenants() {
    let (_d, path, _st, _t, id) = setup().await;
    let out = run(&path, &["tenant", "topups", &id]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(
        s.contains("0.0") || s.contains(" 0") || s.contains("no top-ups"),
        "{s}"
    );
    let out = run(
        &path,
        &["tenant", "topups", &TenantId::random().to_string()],
    );
    let s = text(&out);
    assert!(!out.status.success(), "{s}");
    assert!(!s.contains("panicked"), "{s}");
}
