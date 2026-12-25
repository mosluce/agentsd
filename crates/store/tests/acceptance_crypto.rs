//! Acceptance tests for task 3.3 / spec google-drive-connector
//! "Google 憑證不暴露給 CLI": refresh tokens are encrypted with the operator's
//! master key (AES-256-GCM), round-trip correctly, fail cleanly under a wrong
//! key, and never appear in plaintext in the database file.

mod common;
use common::{Legacy, key_of};

use std::path::Path;

use agents_core::AgentId;
use agents_store::{CryptoError, MasterKey, SecretString, StoreError};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

const TOKEN: &str = "1//0gPLAINTEXT-refresh-token-must-not-leak";

fn key_b64(byte: u8) -> String {
    STANDARD.encode([byte; 32])
}

fn key(byte: u8) -> MasterKey {
    MasterKey::from_base64(&key_b64(byte)).unwrap()
}

fn agent() -> AgentId {
    AgentId::new("agent-a").unwrap()
}

fn scopes() -> Vec<String> {
    vec!["https://www.googleapis.com/auth/drive.file".into()]
}

async fn raw(path: &Path) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Bytes of the database file and its WAL/SHM side files.
fn db_bytes(path: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let p = format!("{}{suffix}", path.display());
        if let Ok(b) = std::fs::read(p) {
            out.extend(b);
        }
    }
    out
}

#[test]
fn master_key_requires_exactly_32_bytes() {
    for len in [0usize, 1, 16, 31, 33, 64] {
        let encoded = STANDARD.encode(vec![1u8; len]);
        let err = MasterKey::from_base64(&encoded).unwrap_err();
        assert_eq!(err, CryptoError::KeyLength(len), "len {len}");
        // The error is clear about the requirement.
        assert!(err.to_string().contains("32"), "{err}");
    }
    assert!(MasterKey::from_base64(&key_b64(3)).is_ok());
}

#[test]
fn master_key_rejects_non_base64() {
    for bad in ["", "%%%%", "not a key"] {
        assert!(MasterKey::from_base64(bad).is_err(), "{bad:?} accepted");
    }
    // Hex of 32 bytes is not a valid 32-byte base64 key.
    let hex = "00".repeat(32);
    assert!(MasterKey::from_base64(&hex).is_err());
}

#[test]
fn master_key_debug_does_not_print_key_material() {
    let b64 = key_b64(0xAB);
    let dbg = format!("{:?}", MasterKey::from_base64(&b64).unwrap());
    assert!(!dbg.contains(&b64));
    assert!(!dbg.to_lowercase().contains("abab"));
}

#[test]
fn encrypt_decrypt_round_trip_and_layout() {
    let k = key(1);
    for plaintext in [
        &b""[..],
        b"x",
        TOKEN.as_bytes(),
        "多位元組 token ✓".as_bytes(),
    ] {
        let blob = k.encrypt(plaintext, b"aad").unwrap();
        // nonce (96 bit) || ciphertext || 128-bit tag
        assert_eq!(blob.len(), 12 + plaintext.len() + 16);
        assert_eq!(k.decrypt(&blob, b"aad").unwrap(), plaintext);
    }
}

#[test]
fn wrong_key_and_garbage_fail_without_panic() {
    let blob = key(1).encrypt(TOKEN.as_bytes(), b"").unwrap();
    assert_eq!(key(2).decrypt(&blob, b""), Err(CryptoError::Decrypt));
    assert_eq!(key(1).decrypt(&[], b""), Err(CryptoError::Decrypt));
    assert_eq!(key(1).decrypt(&[0u8; 12], b""), Err(CryptoError::Decrypt));
    assert_eq!(key(1).decrypt(&[0u8; 28], b""), Err(CryptoError::Decrypt));
    let mut flipped = blob.clone();
    flipped[0] ^= 0x01; // tamper with the nonce
    assert_eq!(key(1).decrypt(&flipped, b""), Err(CryptoError::Decrypt));
}

#[test]
fn secret_string_debug_is_redacted() {
    let s = SecretString::new(TOKEN);
    assert!(!format!("{s:?}").contains(TOKEN));
    assert_eq!(s.expose(), TOKEN);
}

#[tokio::test]
async fn store_round_trip_preserves_token_and_scopes() {
    let store = Legacy::open_in_memory().await.unwrap();
    let a = agent();
    let k = key(5);
    let sc = vec![
        "https://www.googleapis.com/auth/drive.file".to_owned(),
        "openid".to_owned(),
    ];
    store
        .save_drive_credential(&a, &k, &SecretString::new("ünïcode-tök"), &sc)
        .await
        .unwrap();
    let cred = store.drive_credential(&a, &k).await.unwrap().unwrap();
    assert_eq!(cred.refresh_token.expose(), "ünïcode-tök");
    assert_eq!(cred.scopes, sc);
    // Debug of the loaded credential does not reveal the token.
    assert!(!format!("{cred:?}").contains("ünïcode-tök"));
}

#[tokio::test]
async fn wrong_master_key_after_reopen_is_a_crypto_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("k.db");
    let a = agent();
    {
        let store = Legacy::open(&path).await.unwrap();
        store
            .save_drive_credential(&a, &key(1), &SecretString::new(TOKEN), &scopes())
            .await
            .unwrap();
    }
    let store = Legacy::open(&path).await.unwrap();
    // Existence is known without the key...
    assert!(store.has_drive_credential(&a).await.unwrap());
    // ...but a different master key cannot decrypt it.
    assert!(matches!(
        store.drive_credential(&a, &key(2)).await,
        Err(StoreError::Crypto(CryptoError::Decrypt))
    ));
    // The right key still works after reopening.
    assert_eq!(
        store
            .drive_credential(&a, &key(1))
            .await
            .unwrap()
            .unwrap()
            .refresh_token
            .expose(),
        TOKEN
    );
}

/// Only ciphertext is persisted: neither the row (inspected through an
/// independent connection) nor the raw database files contain the token.
#[tokio::test]
async fn database_file_contains_no_plaintext_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("secret.db");
    let a = agent();
    let k = key(7);
    let store = Legacy::open(&path).await.unwrap();
    store
        .save_drive_credential(&a, &k, &SecretString::new(TOKEN), &scopes())
        .await
        .unwrap();

    let pool = raw(&path).await;
    let blob: Vec<u8> = sqlx::query_scalar(
        "SELECT encrypted_refresh_token FROM drive_credentials WHERE agent_key = ?",
    )
    .bind(key_of(&a).to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!contains(&blob, TOKEN.as_bytes()));
    assert_eq!(blob.len(), 12 + TOKEN.len() + 16);
    // The stored blob is exactly what the master key decrypts back (nonce
    // prefix layout), not some other encoding of the token.
    assert!(
        k.decrypt(&blob, b"").is_ok()
            || k.decrypt(
                &blob,
                format!(
                    "drive_credentials:{}:{}",
                    agents_core::testing::TEST_TENANT_ID,
                    key_of(&a)
                )
                .as_bytes()
            )
            .is_ok()
    );

    // No column of any table holds the plaintext.
    let dump: Vec<String> = sqlx::query_scalar(
        "SELECT tenant_id || '|' || agent_key || '|' || scopes || '|' || created_at || '|' || updated_at
         FROM drive_credentials",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(dump.iter().all(|r| !r.contains(TOKEN)));

    drop(pool);
    drop(store);
    assert!(
        !contains(&db_bytes(&path), TOKEN.as_bytes()),
        "plaintext refresh token found in database files"
    );
}

/// A fresh random nonce per encryption: saving the same token twice yields
/// different stored ciphertexts.
#[tokio::test]
async fn resaving_same_token_uses_fresh_nonce() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nonce.db");
    let a = agent();
    let k = key(9);
    let store = Legacy::open(&path).await.unwrap();
    let pool = raw(&path).await;
    let read = || async {
        sqlx::query_scalar::<_, Vec<u8>>("SELECT encrypted_refresh_token FROM drive_credentials")
            .fetch_one(&pool)
            .await
            .unwrap()
    };

    store
        .save_drive_credential(&a, &k, &SecretString::new(TOKEN), &scopes())
        .await
        .unwrap();
    let first = read().await;
    store
        .save_drive_credential(&a, &k, &SecretString::new(TOKEN), &scopes())
        .await
        .unwrap();
    let second = read().await;
    assert_ne!(first[..12], second[..12], "nonce reused");
    assert_ne!(first, second);
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM drive_credentials")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1, "one credential row per agent");
}

/// The key format matches what operators put in `AGENTS_MASTER_KEY`
/// (e.g. `openssl rand -base64 32`, which appends a newline).
#[test]
fn master_key_accepts_openssl_style_value() {
    let value = format!("{}\n", key_b64(0x5A));
    assert!(MasterKey::from_base64(&value).is_ok());
}
