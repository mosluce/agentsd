//! console-operator-tools 2.4: `agentsd operator grant | revoke | list`,
//! the operator parts of `account show | reset-2fa` and `invite create
//! --note`, black-box through the binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agents_store::mfa::totp;
use agents_store::{
    ConfirmSetup, IdentityKind, IdentityProfile, MasterKey, PersonId, RevokeReason,
    SecurityEventFilter, SecurityEventKind, Store,
};
use chrono::Utc;

const DISCORD: &str = "100000000000000001";
const OTHER: &str = "100000000000000002";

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

async fn person(store: &Store, discord: &str, name: &str) -> PersonId {
    store
        .accounts()
        .sign_in(
            &IdentityProfile {
                kind: IdentityKind::Discord,
                ext_id: discord.into(),
                display_name: name.into(),
                username: name.to_lowercase(),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .person
}

async fn enable_mfa(store: &Store, person: &PersonId) {
    let key = MasterKey::from_bytes(&[5u8; 32]).unwrap();
    let now = Utc::now();
    let secret = store.mfa().start_setup(&key, person, now).await.unwrap();
    let code = totp::code_at(&secret, totp::step_of(now)).unwrap();
    let out = store
        .mfa()
        .confirm_setup(&key, person, &code, None, now)
        .await
        .unwrap();
    assert!(matches!(out, ConfirmSetup::Enabled { .. }));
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

/// 未啟用 2FA.
#[tokio::test]
async fn grant_needs_two_step_verification() {
    let (_dir, config, store) = setup().await;
    let p = person(&store, DISCORD, "Mei").await;
    let out = run(&config, &["operator", "grant", "--discord", DISCORD]);
    let s = text(&out);
    assert!(!out.status.success(), "{s}");
    assert!(s.contains("no two-step verification"), "{s}");
    assert!(!store.operators().is_operator(&p).await.unwrap());
    assert!(
        events(&store, SecurityEventKind::OperatorGranted)
            .await
            .is_empty()
    );
}

/// 開通營運者 / 撤銷 / list / account show.
#[tokio::test]
async fn grant_list_show_and_revoke() {
    let (_dir, config, store) = setup().await;
    let p = person(&store, DISCORD, "Mei").await;
    enable_mfa(&store, &p).await;

    let out = run(&config, &["operator", "grant", "--discord", DISCORD]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains("is now a platform operator"), "{s}");
    assert!(store.operators().is_operator(&p).await.unwrap());
    let granted = events(&store, SecurityEventKind::OperatorGranted).await;
    assert_eq!(granted.len(), 1);
    assert_eq!(granted[0].actor_user_id.as_deref(), Some("cli"));
    assert_eq!(granted[0].subject.as_deref(), Some(p.as_str()));
    assert_eq!(granted[0].tenant, None);

    let out = run(&config, &["operator", "grant", "--account", p.as_str()]);
    assert!(out.status.success());
    assert!(text(&out).contains("already a platform operator"));
    assert_eq!(
        events(&store, SecurityEventKind::OperatorGranted)
            .await
            .len(),
        1
    );

    let out = run(&config, &["operator", "list"]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains(p.as_str()) && s.contains("Mei"), "{s}");
    assert!(s.contains(&format!("discord:{DISCORD}")), "{s}");

    let out = run(&config, &["account", "show", "--discord", DISCORD]);
    assert!(
        text(&out).contains("operator:   yes (since "),
        "{}",
        text(&out)
    );

    let out = run(&config, &["operator", "revoke", "--discord", DISCORD]);
    assert!(out.status.success());
    assert!(text(&out).contains("no longer a platform operator"));
    assert!(!store.operators().is_operator(&p).await.unwrap());
    let revoked = events(&store, SecurityEventKind::OperatorRevoked).await;
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0].detail.revoke_reason, None);

    let out = run(&config, &["operator", "revoke", "--discord", DISCORD]);
    assert!(out.status.success());
    assert!(text(&out).contains("is not a platform operator"));
    let out = run(&config, &["operator", "list"]);
    assert!(text(&out).contains("no platform operators"));
    let out = run(&config, &["account", "show", "--discord", DISCORD]);
    assert!(text(&out).contains("operator:   no"));

    // An unknown account fails like `account show`.
    let out = run(&config, &["operator", "grant", "--discord", OTHER]);
    assert!(!out.status.success());
    assert!(text(&out).contains("no account with"));
}

/// console-two-factor「重設營運者的 2FA」.
#[tokio::test]
async fn resetting_an_operators_2fa_revokes_the_role() {
    let (_dir, config, store) = setup().await;
    let p = person(&store, DISCORD, "Mei").await;
    enable_mfa(&store, &p).await;
    store.operators().grant(&p, Utc::now()).await.unwrap();

    let out = run(&config, &["account", "reset-2fa", "--discord", DISCORD]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains("also revokes the operator role"), "{s}");
    assert!(store.operators().is_operator(&p).await.unwrap(), "dry run");

    let out = run(
        &config,
        &["account", "reset-2fa", "--discord", DISCORD, "--yes"],
    );
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains("operator role was revoked"), "{s}");
    assert!(s.contains("agentsd operator grant"), "{s}");
    assert!(!store.operators().is_operator(&p).await.unwrap());
    let revoked = events(&store, SecurityEventKind::OperatorRevoked).await;
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0].actor_user_id.as_deref(), Some("cli"));
    assert_eq!(
        revoked[0].detail.revoke_reason,
        Some(RevokeReason::MfaReset)
    );
}

#[tokio::test]
async fn invite_create_records_the_note_and_the_cli_as_creator() {
    let (_dir, config, store) = setup().await;
    let out = run(&config, &["invite", "create", "--note", "給 A 公司"]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    let invites = store.operator().list_invites().await.unwrap();
    assert_eq!(invites.len(), 1);
    assert_eq!(invites[0].note.as_deref(), Some("給 A 公司"));
    assert_eq!(invites[0].created_by.as_deref(), Some("cli"));
    let created = events(&store, SecurityEventKind::InviteCreated).await;
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].subject, Some(invites[0].id.to_string()));
    let code = s
        .lines()
        .find_map(|l| l.strip_prefix("invite code: "))
        .unwrap();
    assert!(!format!("{created:?}").contains(code));

    let long = "x".repeat(101);
    let out = run(&config, &["invite", "create", "--note", &long]);
    assert!(!out.status.success());
    assert_eq!(store.operator().list_invites().await.unwrap().len(), 1);
}
