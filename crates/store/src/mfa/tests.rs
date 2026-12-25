use chrono::TimeZone;

use super::*;
use crate::Store;

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 21, 12, 0, 0).unwrap()
}

fn master() -> MasterKey {
    MasterKey::from_bytes(&[7u8; 32]).unwrap()
}

fn alice() -> PersonId {
    PersonId::from_stored("p_alice")
}

fn code(secret: &SecretString, at: DateTime<Utc>) -> String {
    totp::code_at(secret, totp::step_of(at)).unwrap()
}

/// A store where `alice` has 2FA on; returns the secret and recovery codes.
async fn enabled() -> (Store, SecretString, Vec<String>) {
    let store = Store::open_in_memory().await.unwrap();
    let mfa = store.mfa();
    let secret = mfa.start_setup(&master(), &alice(), t0()).await.unwrap();
    let ConfirmSetup::Enabled { recovery_codes } = mfa
        .confirm_setup(&master(), &alice(), &code(&secret, t0()), None, t0())
        .await
        .unwrap()
    else {
        panic!("setup not confirmed");
    };
    (store, secret, recovery_codes)
}

async fn session(store: &Store, id: &[u8], person: &str) {
    store
        .console()
        .create_session(id, person, "csrf", t0(), t0() + Duration::days(7))
        .await
        .unwrap();
}

async fn has_session(store: &Store, id: &[u8]) -> bool {
    store.console().session(id).await.unwrap().is_some()
}

// ----- codes ---------------------------------------------------------------

#[test]
fn code_input_shapes() {
    assert_eq!(
        CodeInput::parse(" 123 456 "),
        CodeInput::Totp("123456".into())
    );
    assert_eq!(
        CodeInput::parse("ABCDE-FG234"),
        CodeInput::Recovery("abcdefg234".into())
    );
    assert_eq!(
        CodeInput::parse("abcde fg234"),
        CodeInput::Recovery("abcdefg234".into())
    );
    for bad in [
        "",
        "12345",
        "1234567",
        "abcde-fg23",
        "abcde-fg231",
        "12345a",
    ] {
        assert_eq!(CodeInput::parse(bad), CodeInput::Invalid, "{bad:?}");
    }
    // Debug never shows the code.
    assert!(!format!("{:?}", CodeInput::parse("123456")).contains("123456"));
}

#[test]
fn recovery_codes_are_distinct_and_well_formed() {
    let codes = generate_recovery_codes();
    assert_eq!(codes.len(), RECOVERY_CODE_COUNT);
    for c in &codes {
        assert_eq!(c.len(), 11, "{c}");
        assert_eq!(&c[5..6], "-");
        assert!(matches!(CodeInput::parse(c), CodeInput::Recovery(_)));
    }
    let mut unique = codes.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), codes.len());
}

// ----- setup ---------------------------------------------------------------

#[tokio::test]
async fn setup_lifecycle() {
    let store = Store::open_in_memory().await.unwrap();
    let mfa = store.mfa();
    assert_eq!(mfa.status(&alice(), t0()).await.unwrap(), MfaStatus::Off);
    let secret = mfa.start_setup(&master(), &alice(), t0()).await.unwrap();
    assert_eq!(
        mfa.status(&alice(), t0()).await.unwrap(),
        MfaStatus::Pending { since: t0() }
    );
    assert!(!mfa.is_enabled(&alice()).await.unwrap());
    let shown = mfa
        .pending_secret(&master(), &alice(), t0())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(shown.expose(), secret.expose());

    let good = code(&secret, t0());
    let wrong = format!("{:06}", (good.parse::<u32>().unwrap() + 1) % 1_000_000);
    assert_eq!(
        mfa.confirm_setup(&master(), &alice(), &wrong, None, t0())
            .await
            .unwrap(),
        ConfirmSetup::WrongCode
    );
    // Still pending: the user can retry with the same secret.
    assert!(matches!(
        mfa.status(&alice(), t0()).await.unwrap(),
        MfaStatus::Pending { .. }
    ));
    let ConfirmSetup::Enabled { recovery_codes } = mfa
        .confirm_setup(&master(), &alice(), &good, None, t0())
        .await
        .unwrap()
    else {
        panic!("not enabled");
    };
    assert_eq!(recovery_codes.len(), RECOVERY_CODE_COUNT);
    assert!(mfa.is_enabled(&alice()).await.unwrap());
    assert_eq!(
        mfa.status(&alice(), t0()).await.unwrap(),
        MfaStatus::On {
            enabled_at: t0(),
            recovery_codes_left: 10
        }
    );
    // The secret is never shown again.
    assert!(
        mfa.pending_secret(&master(), &alice(), t0())
            .await
            .unwrap()
            .is_none()
    );
    // A second setup is refused while 2FA is on.
    assert!(matches!(
        mfa.start_setup(&master(), &alice(), t0()).await,
        Err(StoreError::Conflict(_))
    ));
    // Confirming again finds no setup.
    assert_eq!(
        mfa.confirm_setup(&master(), &alice(), &good, None, t0())
            .await
            .unwrap(),
        ConfirmSetup::NoSetup
    );
}

#[tokio::test]
async fn setup_lapses_after_fifteen_minutes() {
    let store = Store::open_in_memory().await.unwrap();
    let mfa = store.mfa();
    let secret = mfa.start_setup(&master(), &alice(), t0()).await.unwrap();
    let late = t0() + MFA_SETUP_TTL;
    assert_eq!(mfa.status(&alice(), late).await.unwrap(), MfaStatus::Off);
    assert!(
        mfa.pending_secret(&master(), &alice(), late)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        mfa.confirm_setup(&master(), &alice(), &code(&secret, late), None, late)
            .await
            .unwrap(),
        ConfirmSetup::NoSetup
    );
    // The purge deletes it; a new setup starts fresh.
    assert_eq!(mfa.purge(late).await.unwrap(), 1);
    let again = mfa.start_setup(&master(), &alice(), late).await.unwrap();
    assert_ne!(again.expose(), secret.expose());
}

#[tokio::test]
async fn secret_is_bound_to_its_person() {
    let store = Store::open_in_memory().await.unwrap();
    store
        .mfa()
        .start_setup(&master(), &alice(), t0())
        .await
        .unwrap();
    // Copy alice's ciphertext to bob.
    sqlx::query(
        "INSERT INTO person_totp (person_id, encrypted_secret, pending_since)
         SELECT 'p_bob', encrypted_secret, pending_since FROM person_totp WHERE person_id = 'p_alice'",
    )
    .execute(store.pool())
    .await
    .unwrap();
    let bob = PersonId::from_stored("p_bob");
    assert!(matches!(
        store.mfa().pending_secret(&master(), &bob, t0()).await,
        Err(StoreError::Crypto(_))
    ));
    // A wrong master key fails too.
    let other = MasterKey::from_bytes(&[8u8; 32]).unwrap();
    assert!(
        store
            .mfa()
            .pending_secret(&other, &alice(), t0())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn confirming_revokes_other_sessions_and_challenges() {
    let store = Store::open_in_memory().await.unwrap();
    session(&store, b"current", "p_alice").await;
    session(&store, b"laptop", "p_alice").await;
    session(&store, b"bob", "p_bob").await;
    let mfa = store.mfa();
    mfa.create_challenge(b"ch", &alice(), "c", IdentityKind::Line, t0())
        .await
        .unwrap();
    let secret = mfa.start_setup(&master(), &alice(), t0()).await.unwrap();
    let outcome = mfa
        .confirm_setup(
            &master(),
            &alice(),
            &code(&secret, t0()),
            Some(b"current"),
            t0(),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, ConfirmSetup::Enabled { .. }));
    assert!(has_session(&store, b"current").await);
    assert!(!has_session(&store, b"laptop").await);
    assert!(has_session(&store, b"bob").await);
    assert!(mfa.challenge(b"ch").await.unwrap().is_none());
}

// ----- verification ----------------------------------------------------------

#[tokio::test]
async fn a_totp_code_is_accepted_once() {
    let (store, secret, _) = enabled().await;
    let mfa = store.mfa();
    // The confirmation used the code of t0; the next step's code works.
    let at = t0() + Duration::seconds(30);
    let c = code(&secret, at);
    assert_eq!(
        mfa.verify_login(&master(), &alice(), &c, at).await.unwrap(),
        Guarded::Done(Via::Totp)
    );
    assert_eq!(
        mfa.verify_login(&master(), &alice(), &c, at + Duration::seconds(20))
            .await
            .unwrap(),
        Guarded::Failed { locked_until: None }
    );
    // The confirmation's own code cannot be replayed either.
    assert_eq!(
        mfa.verify_login(&master(), &alice(), &code(&secret, t0()), t0())
            .await
            .unwrap(),
        Guarded::Failed { locked_until: None }
    );
}

#[tokio::test]
async fn concurrent_uses_of_one_code_let_one_through() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("db.sqlite")).await.unwrap();
    let mfa = store.mfa();
    let secret = mfa.start_setup(&master(), &alice(), t0()).await.unwrap();
    mfa.confirm_setup(&master(), &alice(), &code(&secret, t0()), None, t0())
        .await
        .unwrap();
    let at = t0() + Duration::seconds(60);
    let c = code(&secret, at);
    let key = master();
    let person = alice();
    let (a, b) = tokio::join!(
        mfa.verify_login(&key, &person, &c, at),
        mfa.verify_login(&key, &person, &c, at)
    );
    let outcomes = [a.unwrap(), b.unwrap()];
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| **o == Guarded::Done(Via::Totp))
            .count(),
        1,
        "{outcomes:?}"
    );
}

#[tokio::test]
async fn five_failures_lock_even_the_right_code_out() {
    let (store, secret, _) = enabled().await;
    let mfa = store.mfa();
    let at = t0() + Duration::seconds(30);
    for i in 1..MFA_MAX_FAILURES {
        assert_eq!(
            mfa.verify_login(&master(), &alice(), "000000", at)
                .await
                .unwrap(),
            Guarded::Failed { locked_until: None },
            "failure {i}"
        );
    }
    let until = at + MFA_LOCKOUT;
    assert_eq!(
        mfa.verify_login(&master(), &alice(), "not a code", at)
            .await
            .unwrap(),
        Guarded::Failed {
            locked_until: Some(until)
        }
    );
    // Locked: the right code is not even checked.
    assert_eq!(
        mfa.verify_login(&master(), &alice(), &code(&secret, at), at)
            .await
            .unwrap(),
        Guarded::Locked(until)
    );
    // After the lockout the right code works and clears the count.
    assert_eq!(
        mfa.verify_login(&master(), &alice(), &code(&secret, until), until)
            .await
            .unwrap(),
        Guarded::Done(Via::Totp)
    );
}

#[tokio::test]
async fn success_resets_the_failure_count() {
    let (store, secret, _) = enabled().await;
    let mfa = store.mfa();
    let at = t0() + Duration::seconds(30);
    for _ in 1..MFA_MAX_FAILURES {
        mfa.verify_login(&master(), &alice(), "000000", at)
            .await
            .unwrap();
    }
    assert_eq!(
        mfa.verify_login(&master(), &alice(), &code(&secret, at), at)
            .await
            .unwrap(),
        Guarded::Done(Via::Totp)
    );
    assert_eq!(
        mfa.verify_login(&master(), &alice(), "000000", at)
            .await
            .unwrap(),
        Guarded::Failed { locked_until: None }
    );
}

#[tokio::test]
async fn recovery_codes_work_once_in_any_format() {
    let (store, _, codes) = enabled().await;
    let mfa = store.mfa();
    let typed = codes[3].to_uppercase().replace('-', " ");
    assert_eq!(
        mfa.verify_login(&master(), &alice(), &typed, t0())
            .await
            .unwrap(),
        Guarded::Done(Via::RecoveryCode { remaining: 9 })
    );
    assert_eq!(
        mfa.verify_login(&master(), &alice(), &codes[3], t0())
            .await
            .unwrap(),
        Guarded::Failed { locked_until: None }
    );
    assert_eq!(
        mfa.status(&alice(), t0()).await.unwrap(),
        MfaStatus::On {
            enabled_at: t0(),
            recovery_codes_left: 9
        }
    );
}

#[tokio::test]
async fn recovery_codes_are_stored_hashed_and_per_person() {
    let (store, _, codes) = enabled().await;
    let hashes: Vec<Vec<u8>> = sqlx::query_scalar("SELECT code_hash FROM person_recovery_codes")
        .fetch_all(store.pool())
        .await
        .unwrap();
    assert_eq!(hashes.len(), RECOVERY_CODE_COUNT);
    for c in &codes {
        let plain = c.replace('-', "");
        assert!(
            !hashes
                .iter()
                .any(|h| h.windows(plain.len()).any(|w| w == plain.as_bytes()))
        );
    }
    // Alice's code is not Bob's.
    let bob = PersonId::from_stored("p_bob");
    assert_eq!(
        store
            .mfa()
            .verify_login(&master(), &bob, &codes[0], t0())
            .await
            .unwrap(),
        Guarded::NotEnabled
    );
}

#[tokio::test]
async fn no_mfa_means_not_enabled() {
    let store = Store::open_in_memory().await.unwrap();
    let mfa = store.mfa();
    assert_eq!(
        mfa.verify_login(&master(), &alice(), "123456", t0())
            .await
            .unwrap(),
        Guarded::NotEnabled
    );
    // A setup in progress is not "on" either.
    mfa.start_setup(&master(), &alice(), t0()).await.unwrap();
    assert_eq!(
        mfa.verify_login(&master(), &alice(), "123456", t0())
            .await
            .unwrap(),
        Guarded::NotEnabled
    );
}

// ----- regenerate, disable, reset ---------------------------------------------

#[tokio::test]
async fn regenerating_needs_a_totp_code_and_replaces_all_codes() {
    let (store, secret, old) = enabled().await;
    let mfa = store.mfa();
    assert_eq!(
        mfa.regenerate_recovery_codes(&master(), &alice(), &old[0], t0())
            .await
            .unwrap(),
        Guarded::Failed { locked_until: None }
    );
    let at = t0() + Duration::seconds(30);
    let Guarded::Done(new) = mfa
        .regenerate_recovery_codes(&master(), &alice(), &code(&secret, at), at)
        .await
        .unwrap()
    else {
        panic!("not regenerated");
    };
    assert_eq!(new.len(), RECOVERY_CODE_COUNT);
    // Two old codes (more would add up to a lockout with the failure above).
    for c in &old[1..3] {
        assert!(!matches!(
            mfa.verify_login(&master(), &alice(), c, at).await.unwrap(),
            Guarded::Done(_)
        ));
    }
    assert_eq!(
        mfa.verify_login(&master(), &alice(), &new[0], at)
            .await
            .unwrap(),
        Guarded::Done(Via::RecoveryCode { remaining: 9 })
    );
}

#[tokio::test]
async fn disabling_needs_a_code_and_removes_everything() {
    let (store, _, codes) = enabled().await;
    session(&store, b"current", "p_alice").await;
    session(&store, b"phone", "p_alice").await;
    let mfa = store.mfa();
    assert!(mfa.disable_blockers(&alice()).await.unwrap().is_empty());
    assert_eq!(
        mfa.disable(&master(), &alice(), "000000", Some(b"current"), t0())
            .await
            .unwrap(),
        Guarded::Failed { locked_until: None }
    );
    assert!(mfa.is_enabled(&alice()).await.unwrap());
    assert!(has_session(&store, b"phone").await);
    assert!(matches!(
        mfa.disable(&master(), &alice(), &codes[0], Some(b"current"), t0())
            .await
            .unwrap(),
        Guarded::Done(_)
    ));
    assert_eq!(mfa.status(&alice(), t0()).await.unwrap(), MfaStatus::Off);
    let n: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM person_totp)
              + (SELECT COUNT(*) FROM person_recovery_codes)
              + (SELECT COUNT(*) FROM person_mfa_failures)",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(n, 0);
    assert!(has_session(&store, b"current").await);
    assert!(!has_session(&store, b"phone").await);
}

#[tokio::test]
async fn reset_removes_mfa_and_every_session() {
    let (store, _, _) = enabled().await;
    session(&store, b"a", "p_alice").await;
    session(&store, b"b", "p_alice").await;
    session(&store, b"bob", "p_bob").await;
    let mfa = store.mfa();
    mfa.create_challenge(b"ch", &alice(), "c", IdentityKind::Discord, t0())
        .await
        .unwrap();
    assert_eq!(
        mfa.reset(&alice()).await.unwrap(),
        ResetReport {
            had_mfa: true,
            sessions: 3,
            was_operator: false
        }
    );
    assert!(!mfa.is_enabled(&alice()).await.unwrap());
    assert!(!has_session(&store, b"a").await);
    assert!(!has_session(&store, b"b").await);
    assert!(has_session(&store, b"bob").await);
    assert_eq!(
        mfa.reset(&alice()).await.unwrap(),
        ResetReport {
            had_mfa: false,
            sessions: 0,
            was_operator: false
        }
    );
}

// ----- challenges --------------------------------------------------------------

#[tokio::test]
async fn challenges_round_trip_and_expire() {
    let store = Store::open_in_memory().await.unwrap();
    let mfa = store.mfa();
    mfa.create_challenge(b"one", &alice(), "csrf-1", IdentityKind::Line, t0())
        .await
        .unwrap();
    let c = mfa.challenge(b"one").await.unwrap().unwrap();
    assert_eq!(c.person_id, alice());
    assert_eq!(c.csrf_token, "csrf-1");
    assert_eq!(c.login_kind, IdentityKind::Line);
    assert_eq!(c.expires_at, t0() + MFA_CHALLENGE_TTL);
    assert!(!format!("{c:?}").contains("csrf-1"));

    // Creating another one later deletes the expired first one.
    let later = t0() + MFA_CHALLENGE_TTL;
    mfa.create_challenge(b"two", &alice(), "csrf-2", IdentityKind::Discord, later)
        .await
        .unwrap();
    assert!(mfa.challenge(b"one").await.unwrap().is_none());
    assert!(mfa.delete_challenge(b"two").await.unwrap());
    assert!(!mfa.delete_challenge(b"two").await.unwrap());

    mfa.create_challenge(b"three", &alice(), "c", IdentityKind::Line, t0())
        .await
        .unwrap();
    assert_eq!(mfa.purge(t0() + Duration::minutes(4)).await.unwrap(), 0);
    assert_eq!(mfa.purge(later).await.unwrap(), 1);
}

// ----- operators (console-operator-tools D4) -----------------------------------

#[tokio::test]
async fn an_operator_cannot_disable_2fa_and_reset_revokes_the_role() {
    let (store, secret, _) = enabled().await;
    let mfa = store.mfa();
    store.operators().grant(&alice(), t0()).await.unwrap();
    assert_eq!(
        mfa.disable_blockers(&alice()).await.unwrap(),
        vec![DisableBlocker::Operator]
    );
    // Even when the caller skipped the check (or the grant raced it).
    let at = t0() + Duration::seconds(30);
    assert!(matches!(
        mfa.disable(&master(), &alice(), &code(&secret, at), None, at)
            .await,
        Err(StoreError::Conflict(_))
    ));
    assert!(mfa.is_enabled(&alice()).await.unwrap());

    let report = mfa.reset(&alice()).await.unwrap();
    assert!(report.had_mfa && report.was_operator);
    assert!(!store.operators().is_operator(&alice()).await.unwrap());
    assert!(mfa.disable_blockers(&alice()).await.unwrap().is_empty());
}
