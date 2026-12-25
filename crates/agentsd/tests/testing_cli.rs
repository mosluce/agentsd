//! staging-e2e-session 3.x: `agentsd testing setup | session | revoke |
//! teardown` and `operator grant` refusing test accounts, black-box
//! through the binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agents_core::TenantRole;
use agents_store::{
    IdentityKind, IdentityProfile, PersonId, SecurityEventFilter, SecurityEventKind, Store,
};
use agents_web::console::security::sha256;
use chrono::Utc;

const REAL: &str = "100000000000000001";

fn config_text(testing: bool) -> String {
    let mut s = String::from(
        r#"data_dir = "data"
public_url = "https://agents.example.com"

[runtime_image]
image = "agents-tools:0.1.0"

[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
price.input_per_mtok_micros = 4000000
price.output_per_mtok_micros = 20000000
price.cache_write_per_mtok_micros = 5000000
price.cache_read_per_mtok_micros = 200000
"#,
    );
    if testing {
        s.push_str("\n[testing]\ncli_sessions = true\n");
    }
    s
}

fn run(config: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(config).args(args);
    cmd.env_remove("AGENTS_CONFIG").env("NO_COLOR", "1");
    cmd.output().unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The value of `KEY=` in CLI output.
fn var(out: &str, key: &str) -> Option<String> {
    out.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .map(str::to_owned)
}

async fn setup(testing: bool) -> (tempfile::TempDir, PathBuf, Store) {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("agents.toml");
    std::fs::write(&config, config_text(testing)).unwrap();
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let store = Store::open(dir.path().join("data").join("agents.db"))
        .await
        .unwrap();
    (dir, config, store)
}

async fn real_person(store: &Store) -> PersonId {
    store
        .accounts()
        .sign_in(
            &IdentityProfile {
                kind: IdentityKind::Discord,
                ext_id: REAL.into(),
                display_name: "Mei".into(),
                username: "mei".into(),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .person
}

async fn events(store: &Store, kind: SecurityEventKind) -> Vec<agents_store::SecurityEvent> {
    store
        .security_events()
        .query(&SecurityEventFilter {
            kind: Some(kind),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn every_subcommand_is_refused_when_disabled() {
    let (_dir, config, store) = setup(false).await;
    for args in [
        &["testing", "setup"][..],
        &["testing", "session", "--as", "t_e2e_owner"],
        &["testing", "revoke"],
        &["testing", "teardown"],
    ] {
        let out = run(&config, args);
        assert!(!out.status.success(), "{args:?}: {}", text(&out));
        assert!(text(&out).contains("cli_sessions = true"), "{}", text(&out));
    }
    let owner = PersonId::from_stored("t_e2e_owner");
    assert!(store.accounts().person(&owner).await.unwrap().is_none());
    assert!(store.operator().list_tenants().await.unwrap().is_empty());
}

#[tokio::test]
async fn setup_is_idempotent() {
    let (_dir, config, store) = setup(true).await;
    let first = run(&config, &["testing", "setup", "--quota-usd", "2"]);
    assert!(first.status.success(), "{}", text(&first));
    let second = run(&config, &["testing", "setup"]);
    assert!(second.status.success(), "{}", text(&second));
    let ws = var(&stdout(&first), "E2E_WORKSPACE").unwrap();
    assert_eq!(var(&stdout(&second), "E2E_WORKSPACE").unwrap(), ws);
    let tenants = store.operator().list_tenants().await.unwrap();
    assert_eq!(tenants.len(), 1);
    let ts = store.tenant(tenants[0].id);
    assert_eq!(
        ts.member("t_e2e_owner").await.unwrap().unwrap().role,
        TenantRole::Owner
    );
    assert_eq!(
        ts.member("t_e2e_admin").await.unwrap().unwrap().role,
        TenantRole::Admin
    );
    assert!(ts.member("t_e2e_outsider").await.unwrap().is_none());
    for id in ["t_e2e_owner", "t_e2e_admin", "t_e2e_outsider"] {
        let p = PersonId::from_stored(id);
        assert!(store.accounts().person(&p).await.unwrap().is_some(), "{id}");
        assert!(store.accounts().identities_of(&p).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn sessions_only_for_test_accounts() {
    let (_dir, config, store) = setup(true).await;
    assert!(run(&config, &["testing", "setup"]).status.success());
    real_person(&store).await;

    let out = run(&config, &["testing", "session", "--as", "t_e2e_owner"]);
    assert!(out.status.success(), "{}", text(&out));
    let cookie = var(&stdout(&out), "E2E_COOKIE_OWNER").expect("cookie");
    assert!(var(&stdout(&out), "E2E_WORKSPACE").is_some());
    let row = store
        .console()
        .session(&sha256(cookie.as_bytes()))
        .await
        .unwrap()
        .expect("session stored");
    assert_eq!(row.user_id, "t_e2e_owner");
    let ttl = row.expires_at - row.created_at;
    assert_eq!(ttl, chrono::Duration::hours(1));

    // Custom lifetime and its bounds.
    let out = run(
        &config,
        &[
            "testing",
            "session",
            "--as",
            "t_e2e_admin",
            "--ttl-secs",
            "60",
        ],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert!(var(&stdout(&out), "E2E_COOKIE_ADMIN").is_some());
    let out = run(
        &config,
        &[
            "testing",
            "session",
            "--as",
            "t_e2e_admin",
            "--ttl-secs",
            "90000",
        ],
    );
    assert!(!out.status.success());

    // Never for a real account, nor an unknown test account.
    for who in [REAL, "t_nobody"] {
        let out = run(&config, &["testing", "session", "--as", who]);
        assert!(!out.status.success(), "{who}: {}", text(&out));
    }

    // Recorded without the cookie.
    let issued = events(&store, SecurityEventKind::TestSessionIssued).await;
    assert_eq!(issued.len(), 2);
    assert_eq!(
        issued.last().unwrap().subject.as_deref(),
        Some("t_e2e_owner")
    );
    assert!(issued.iter().all(|e| e.tenant.is_none()));
    let dump = format!("{issued:?}");
    assert!(!dump.contains(&cookie));
}

#[tokio::test]
async fn revoke_and_teardown_spare_real_accounts() {
    let (_dir, config, store) = setup(true).await;
    assert!(run(&config, &["testing", "setup"]).status.success());
    let mei = real_person(&store).await;
    let real_ws = store
        .operator()
        .create_tenant("Real", mei.as_str())
        .await
        .unwrap()
        .id;
    let now = Utc::now();
    store
        .console()
        .create_session(
            b"real",
            mei.as_str(),
            "c",
            now,
            now + chrono::Duration::hours(1),
        )
        .await
        .unwrap();
    let out = run(&config, &["testing", "session", "--as", "t_e2e_owner"]);
    let cookie = var(&stdout(&out), "E2E_COOKIE_OWNER").unwrap();

    let out = run(&config, &["testing", "revoke"]);
    assert!(out.status.success(), "{}", text(&out));
    let c = store.console();
    assert!(
        c.session(&sha256(cookie.as_bytes()))
            .await
            .unwrap()
            .is_none()
    );
    assert!(c.session(b"real").await.unwrap().is_some());
    assert_eq!(
        events(&store, SecurityEventKind::TestSessionsRevoked)
            .await
            .len(),
        1
    );

    let out = run(&config, &["testing", "session", "--as", "t_e2e_admin"]);
    let admin_cookie = var(&stdout(&out), "E2E_COOKIE_ADMIN").unwrap();
    let out = run(&config, &["testing", "teardown"]);
    assert!(out.status.success(), "{}", text(&out));
    let tenants = store.operator().list_tenants().await.unwrap();
    assert_eq!(tenants.iter().map(|t| t.id).collect::<Vec<_>>(), [real_ws]);
    assert!(
        c.session(&sha256(admin_cookie.as_bytes()))
            .await
            .unwrap()
            .is_none()
    );
    assert!(c.session(b"real").await.unwrap().is_some());
    assert_eq!(
        events(&store, SecurityEventKind::TestEnvironmentRemoved)
            .await
            .len(),
        1
    );
    // Setup afterwards builds a fresh workspace.
    let out = run(&config, &["testing", "setup"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(store.operator().list_tenants().await.unwrap().len(), 2);
}

#[tokio::test]
async fn test_accounts_cannot_become_operators() {
    let (_dir, config, store) = setup(true).await;
    assert!(run(&config, &["testing", "setup"]).status.success());
    let out = run(&config, &["operator", "grant", "--account", "t_e2e_owner"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("test account"), "{}", text(&out));
    let owner = PersonId::from_stored("t_e2e_owner");
    assert!(!store.operators().is_operator(&owner).await.unwrap());
}
