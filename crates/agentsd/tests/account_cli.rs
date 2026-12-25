//! console-totp-2fa 5.2: `agentsd account show | reset-2fa`, black-box
//! through the binary (console-two-factor「營運者以 CLI 查看與重設帳號 2FA」).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agents_store::mfa::totp;
use agents_store::{
    ConfirmSetup, IdentityKind, IdentityProfile, MasterKey, PersonId, SecretString,
    SecurityEventFilter, SecurityEventKind, Store,
};
use chrono::Utc;

const DISCORD: &str = "100000000000000001";
const LINE: &str = "U11111111111111111111111111111111";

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

fn key() -> MasterKey {
    MasterKey::from_bytes(&[5u8; 32]).unwrap()
}

/// A database with one person (Discord + LINE) who has 2FA on and two
/// console sessions; returns the secret and the recovery codes.
async fn setup() -> (
    tempfile::TempDir,
    PathBuf,
    Store,
    PersonId,
    SecretString,
    Vec<String>,
) {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("agents.toml");
    std::fs::write(&config, "data_dir = \"data\"\n").unwrap();
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let store = Store::open(dir.path().join("data").join("agents.db"))
        .await
        .unwrap();
    let now = Utc::now();
    let accounts = store.accounts();
    let person = accounts
        .sign_in(
            &IdentityProfile {
                kind: IdentityKind::Discord,
                ext_id: DISCORD.into(),
                display_name: "Mei".into(),
                username: "mei".into(),
            },
            now,
        )
        .await
        .unwrap()
        .person;
    accounts
        .bind_identity(
            &person,
            &IdentityProfile {
                kind: IdentityKind::Line,
                ext_id: LINE.into(),
                display_name: "Mei LINE".into(),
                username: String::new(),
            },
            now,
        )
        .await
        .unwrap();
    let mfa = store.mfa();
    let secret = mfa.start_setup(&key(), &person, now).await.unwrap();
    let code = totp::code_at(&secret, totp::step_of(now)).unwrap();
    let ConfirmSetup::Enabled { recovery_codes } = mfa
        .confirm_setup(&key(), &person, &code, None, now)
        .await
        .unwrap()
    else {
        panic!("2FA not enabled");
    };
    for id in [b"laptop".as_slice(), b"phone".as_slice()] {
        store
            .console()
            .create_session(
                id,
                person.as_str(),
                "csrf",
                now,
                now + chrono::Duration::days(7),
            )
            .await
            .unwrap();
    }
    (dir, config, store, person, secret, recovery_codes)
}

fn assert_no_secrets(s: &str, secret: &SecretString, codes: &[String]) {
    assert!(!s.contains(secret.expose()), "{s}");
    for c in codes {
        assert!(!s.contains(c.as_str()), "{s}");
    }
}

#[tokio::test]
async fn show_finds_the_account_by_any_identity() {
    let (_dir, config, _store, person, secret, codes) = setup().await;
    for args in [
        vec!["account", "show", "--discord", DISCORD],
        vec!["account", "show", "--line", LINE],
        vec!["account", "show", "--account", person.as_str()],
    ] {
        let out = run(&config, &args);
        let s = text(&out);
        assert!(out.status.success(), "{args:?}: {s}");
        assert!(s.contains(&format!("account:    {person}")), "{s}");
        assert!(s.contains("name:       Mei"), "{s}");
        assert!(s.contains(&format!("discord:    {DISCORD} (Mei")), "{s}");
        assert!(s.contains(&format!("line:       {LINE} (Mei LINE")), "{s}");
        assert!(s.contains("2fa:        on since "), "{s}");
        assert!(s.contains("10 recovery codes left"), "{s}");
        assert_no_secrets(&s, &secret, &codes);
    }
}

/// 未確認: without --yes nothing changes.
#[tokio::test]
async fn reset_without_yes_is_a_dry_run() {
    let (_dir, config, store, person, secret, codes) = setup().await;
    let out = run(&config, &["account", "reset-2fa", "--discord", DISCORD]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains("dry run, nothing changed"), "{s}");
    assert!(s.contains("(Mei)"), "{s}");
    assert!(s.contains("on since"), "{s}");
    assert_no_secrets(&s, &secret, &codes);
    assert!(store.mfa().is_enabled(&person).await.unwrap());
    assert!(store.console().session(b"laptop").await.unwrap().is_some());
}

/// 遺失裝置與復原碼: after the reset, OAuth alone signs in again.
#[tokio::test]
async fn reset_removes_2fa_and_ends_every_session() {
    let (_dir, config, store, person, secret, codes) = setup().await;
    let out = run(&config, &["account", "reset-2fa", "--line", LINE, "--yes"]);
    let s = text(&out);
    assert!(out.status.success(), "{s}");
    assert!(s.contains("reset; 2 console sessions ended"), "{s}");
    assert_no_secrets(&s, &secret, &codes);
    assert!(!store.mfa().is_enabled(&person).await.unwrap());
    assert!(store.console().session(b"laptop").await.unwrap().is_none());
    assert!(store.console().session(b"phone").await.unwrap().is_none());

    let events = store
        .security_events()
        .query(&SecurityEventFilter {
            kind: Some(SecurityEventKind::MfaReset),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].actor_user_id.as_deref(), Some("cli"));
    assert_eq!(events[0].subject.as_deref(), Some(person.as_str()));
    assert_eq!(events[0].client_ip, None);
    assert_eq!(events[0].tenant, None);

    // Nothing left to reset; show says off.
    let out = run(
        &config,
        &["account", "reset-2fa", "--discord", DISCORD, "--yes"],
    );
    assert!(out.status.success());
    assert!(text(&out).contains("nothing to reset"), "{}", text(&out));
    let out = run(&config, &["account", "show", "--discord", DISCORD]);
    assert!(text(&out).contains("2fa:        off"), "{}", text(&out));
}

/// 找不到帳號.
#[tokio::test]
async fn an_unknown_identity_fails() {
    let (_dir, config, _store, _person, _secret, _codes) = setup().await;
    let unknown = "U99999999999999999999999999999999";
    for args in [
        vec!["account", "show", "--line", unknown],
        vec!["account", "reset-2fa", "--line", unknown, "--yes"],
        vec!["account", "show", "--account", "p_nobody"],
    ] {
        let out = run(&config, &args);
        assert!(!out.status.success(), "{args:?}");
        assert!(text(&out).contains("no account with"), "{}", text(&out));
    }
    // Exactly one selector is required.
    let out = run(&config, &["account", "show"]);
    assert!(!out.status.success());
}
