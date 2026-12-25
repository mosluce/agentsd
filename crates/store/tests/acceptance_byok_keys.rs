//! Blind acceptance tests (tenant-byok-providers): tenant model key storage
//! and usage by credential source. Derived from the
//! `tenant-model-credentials` and `usage-metering` spec deltas and design
//! D6/D7, through the public `agents-store` API only.

use std::path::Path;

use agents_core::{AgentKey, RunId, TenantId};
use agents_store::{
    CredentialSource, KeyProvider, KeyStatus, MasterKey, NewModelKey, SecretString, Store,
    StoreError, UsageMeta, UsageRecord,
};
use chrono::{Duration, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

const OPENAI_KEY: &str = "sk-proj-FAKE0123456789abcdefOPNX";
const ANTHROPIC_KEY: &str = "sk-ant-api03-FAKE9876543210fedcbaANTZ";
const OPENAI_KEY_2: &str = "sk-proj-FAKE2222222222222222REP2";
const B_OPENAI_KEY: &str = "sk-proj-FAKEbbbbbbbbbbbbbbbbbbbbTNTB";

fn master() -> MasterKey {
    MasterKey::from_bytes(&[7u8; 32]).unwrap()
}

fn new_key(provider: KeyProvider, key: &str) -> NewModelKey {
    NewModelKey {
        provider,
        key: SecretString::new(key),
        created_by: "100000000000000001".into(),
    }
}

async fn tenant(store: &Store, name: &str) -> TenantId {
    store
        .operator()
        .create_tenant(name, "owner")
        .await
        .unwrap()
        .id
}

async fn raw_pool(path: &Path) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

/// Every byte of the database directory (main file, WAL, SHM).
fn all_db_bytes(dir: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        if p.is_file() {
            out.extend(std::fs::read(&p).unwrap());
        }
    }
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn assert_no_full_key(text: &str, key: &str) {
    assert!(!text.contains(key), "full key leaked: {text}");
    // The hidden middle of the key must not appear either.
    let middle = &key[8..key.len() - 4];
    assert!(!text.contains(middle), "key middle leaked: {text}");
}

// ----- register / replace / remove ---------------------------------------

#[tokio::test]
async fn register_one_key_per_provider_and_read_back() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = store.tenant(tenant(&store, "A").await);
    let m = master();

    assert!(ts.model_keys().await.unwrap().is_empty());
    assert!(ts.model_key(KeyProvider::OpenAi).await.unwrap().is_none());

    let info = ts
        .set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY))
        .await
        .unwrap();
    assert_eq!(info.provider, KeyProvider::OpenAi);
    assert_eq!(info.version, 1);
    assert_eq!(info.status, KeyStatus::Valid);
    assert_eq!(info.status_reason, None);
    assert_eq!(info.created_by, "100000000000000001");
    let age = Utc::now() - info.created_at;
    assert!(age < Duration::minutes(1) && age > Duration::minutes(-1));

    ts.set_model_key(&m, &new_key(KeyProvider::Anthropic, ANTHROPIC_KEY))
        .await
        .unwrap();

    let keys = ts.model_keys().await.unwrap();
    assert_eq!(keys.len(), 2);
    // KeyProvider::ALL order.
    assert_eq!(keys[0].provider, KeyProvider::Anthropic);
    assert_eq!(keys[1].provider, KeyProvider::OpenAi);

    let s = ts
        .model_key_secret(&m, KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s.key.expose(), OPENAI_KEY);
    assert_eq!(s.provider, KeyProvider::OpenAi);
    assert_eq!(s.version, 1);
    let s = ts
        .model_key_secret(&m, KeyProvider::Anthropic)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s.key.expose(), ANTHROPIC_KEY);
    assert_eq!(s.provider, KeyProvider::Anthropic);
}

#[tokio::test]
async fn replace_keeps_one_key_per_provider_and_bumps_version() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = store.tenant(tenant(&store, "A").await);
    let m = master();
    ts.set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY))
        .await
        .unwrap();
    let mut replacement = new_key(KeyProvider::OpenAi, OPENAI_KEY_2);
    replacement.created_by = "200000000000000002".into();
    let info = ts.set_model_key(&m, &replacement).await.unwrap();
    assert_eq!(info.version, 2);
    assert_eq!(info.created_by, "200000000000000002");

    let keys = ts.model_keys().await.unwrap();
    assert_eq!(keys.len(), 1, "at most one key per provider");
    assert_eq!(keys[0].version, 2);
    assert!(keys[0].hint.ends_with("REP2"), "{}", keys[0].hint);

    let s = ts
        .model_key_secret(&m, KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s.key.expose(), OPENAI_KEY_2);
    assert_eq!(s.version, 2);

    let info = ts
        .set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY))
        .await
        .unwrap();
    assert_eq!(info.version, 3);
}

#[tokio::test]
async fn remove_key_per_provider() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = store.tenant(tenant(&store, "A").await);
    let m = master();
    ts.set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY))
        .await
        .unwrap();
    ts.set_model_key(&m, &new_key(KeyProvider::Anthropic, ANTHROPIC_KEY))
        .await
        .unwrap();

    assert!(ts.remove_model_key(KeyProvider::OpenAi).await.unwrap());
    assert!(ts.model_key(KeyProvider::OpenAi).await.unwrap().is_none());
    assert!(
        ts.model_key_secret(&m, KeyProvider::OpenAi)
            .await
            .unwrap()
            .is_none()
    );
    // Removing again reports nothing removed.
    assert!(!ts.remove_model_key(KeyProvider::OpenAi).await.unwrap());

    // The other provider's key is untouched.
    let keys = ts.model_keys().await.unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].provider, KeyProvider::Anthropic);
    assert!(
        ts.model_key_secret(&m, KeyProvider::Anthropic)
            .await
            .unwrap()
            .is_some()
    );

    // Registering again after removal works.
    let info = ts
        .set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY_2))
        .await
        .unwrap();
    assert_eq!(info.provider, KeyProvider::OpenAi);
}

#[tokio::test]
async fn empty_key_and_missing_tenant_are_rejected() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = store.tenant(tenant(&store, "A").await);
    let m = master();
    let err = ts
        .set_model_key(&m, &new_key(KeyProvider::OpenAi, ""))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::InvalidArgument(_)), "{err:?}");
    assert!(ts.model_keys().await.unwrap().is_empty());

    let ghost = store.tenant(TenantId::random());
    let err = ghost
        .set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
}

// ----- the key is never shown ---------------------------------------------

#[tokio::test]
async fn info_shows_only_mask_never_the_key() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = store.tenant(tenant(&store, "A").await);
    let m = master();
    let i1 = ts
        .set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY))
        .await
        .unwrap();
    let i2 = ts
        .set_model_key(&m, &new_key(KeyProvider::Anthropic, ANTHROPIC_KEY))
        .await
        .unwrap();

    // Mask: prefix and last four characters.
    assert!(i1.hint.ends_with("OPNX"), "{}", i1.hint);
    assert!(i1.hint.starts_with("sk-"), "{}", i1.hint);
    assert!(i2.hint.ends_with("ANTZ"), "{}", i2.hint);
    assert!(i2.hint.starts_with("sk-ant-"), "{}", i2.hint);
    assert!(i1.hint.len() < OPENAI_KEY.len());

    for (info, key) in [(&i1, OPENAI_KEY), (&i2, ANTHROPIC_KEY)] {
        assert_no_full_key(&format!("{info:?}"), key);
    }
    for info in ts.model_keys().await.unwrap() {
        let text = format!("{info:?}");
        assert_no_full_key(&text, OPENAI_KEY);
        assert_no_full_key(&text, ANTHROPIC_KEY);
    }
    let one = ts.model_key(KeyProvider::OpenAi).await.unwrap().unwrap();
    assert_no_full_key(&format!("{one:?}"), OPENAI_KEY);

    // Even the decrypted secret does not print the key in Debug output.
    let s = ts
        .model_key_secret(&m, KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    assert!(!format!("{s:?}").contains(OPENAI_KEY));
}

#[tokio::test]
async fn database_holds_only_ciphertext() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let store = Store::open(&path).await.unwrap();
    let t = tenant(&store, "A").await;
    let ts = store.tenant(t);
    let m = master();
    ts.set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY))
        .await
        .unwrap();
    ts.set_model_key(&m, &new_key(KeyProvider::Anthropic, ANTHROPIC_KEY))
        .await
        .unwrap();
    // Status reasons are stored too; make sure none of them carry the key.
    ts.set_model_key_status(KeyProvider::OpenAi, 1, KeyStatus::Invalid, Some("401"))
        .await
        .unwrap();

    let pool = raw_pool(&path).await;
    let rows: Vec<(String, Vec<u8>, String)> =
        sqlx::query_as("SELECT provider, encrypted_key, key_hint FROM tenant_model_keys")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows.len(), 2);
    for (provider, blob, hint) in &rows {
        let key = if provider == "openai" {
            OPENAI_KEY
        } else {
            assert_eq!(provider, "anthropic");
            ANTHROPIC_KEY
        };
        assert!(!blob.is_empty());
        assert!(!contains(blob, key.as_bytes()), "plaintext in column");
        assert!(!contains(blob, b"FAKE"), "plaintext fragment in column");
        assert_no_full_key(hint, key);
    }

    // Raw SQL dump of every text column of the table.
    let dump: Vec<String> = sqlx::query_scalar(
        "SELECT tenant_id || '|' || provider || '|' || key_hint || '|' || \
         COALESCE(status_reason,'') || '|' || created_by FROM tenant_model_keys",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    for line in dump {
        assert_no_full_key(&line, OPENAI_KEY);
        assert_no_full_key(&line, ANTHROPIC_KEY);
    }
    pool.close().await;

    // The key bytes appear nowhere in the database files (main, WAL, SHM).
    let bytes = all_db_bytes(dir.path());
    assert!(!bytes.is_empty());
    for key in [OPENAI_KEY, ANTHROPIC_KEY] {
        assert!(!contains(&bytes, key.as_bytes()), "{key} found in db file");
        assert!(
            !contains(&bytes, &key.as_bytes()[8..key.len() - 4]),
            "key middle found in db file"
        );
    }
}

// ----- tenant isolation -----------------------------------------------------

#[tokio::test]
async fn tenant_cannot_see_or_decrypt_another_tenants_key() {
    let store = Store::open_in_memory().await.unwrap();
    let a = store.tenant(tenant(&store, "A").await);
    let b = store.tenant(tenant(&store, "B").await);
    let m = master();
    a.set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY))
        .await
        .unwrap();

    assert!(b.model_keys().await.unwrap().is_empty());
    assert!(b.model_key(KeyProvider::OpenAi).await.unwrap().is_none());
    assert!(
        b.model_key_secret(&m, KeyProvider::OpenAi)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!b.remove_model_key(KeyProvider::OpenAi).await.unwrap());
    assert!(
        !b.set_model_key_status(KeyProvider::OpenAi, 1, KeyStatus::Invalid, Some("x"))
            .await
            .unwrap()
    );

    // Each tenant gets its own key back.
    b.set_model_key(&m, &new_key(KeyProvider::OpenAi, B_OPENAI_KEY))
        .await
        .unwrap();
    let sa = a
        .model_key_secret(&m, KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    let sb = b
        .model_key_secret(&m, KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sa.key.expose(), OPENAI_KEY);
    assert_eq!(sb.key.expose(), B_OPENAI_KEY);
    // A's state is unaffected by B's operations.
    let ia = a.model_key(KeyProvider::OpenAi).await.unwrap().unwrap();
    assert_eq!(ia.status, KeyStatus::Valid);
    assert_eq!(ia.version, 1);
}

#[tokio::test]
async fn ciphertext_copied_to_another_tenant_or_provider_fails_to_decrypt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let store = Store::open(&path).await.unwrap();
    let ta = tenant(&store, "A").await;
    let tb = tenant(&store, "B").await;
    let a = store.tenant(ta);
    let b = store.tenant(tb);
    let m = master();
    a.set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY))
        .await
        .unwrap();
    a.set_model_key(&m, &new_key(KeyProvider::Anthropic, ANTHROPIC_KEY))
        .await
        .unwrap();
    b.set_model_key(&m, &new_key(KeyProvider::OpenAi, B_OPENAI_KEY))
        .await
        .unwrap();

    let pool = raw_pool(&path).await;
    let a_blob: Vec<u8> = sqlx::query_scalar(
        "SELECT encrypted_key FROM tenant_model_keys WHERE tenant_id = ? AND provider = 'openai'",
    )
    .bind(ta.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();

    // A's ciphertext in B's row.
    let n = sqlx::query(
        "UPDATE tenant_model_keys SET encrypted_key = ? WHERE tenant_id = ? AND provider = 'openai'",
    )
    .bind(&a_blob)
    .bind(tb.to_string())
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1);
    // A's OpenAI ciphertext in A's Anthropic row.
    let n = sqlx::query(
        "UPDATE tenant_model_keys SET encrypted_key = ? WHERE tenant_id = ? AND provider = 'anthropic'",
    )
    .bind(&a_blob)
    .bind(ta.to_string())
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1);
    pool.close().await;

    let got = b.model_key_secret(&m, KeyProvider::OpenAi).await;
    assert!(got.is_err(), "B decrypted A's ciphertext: {got:?}");
    let got = a.model_key_secret(&m, KeyProvider::Anthropic).await;
    assert!(got.is_err(), "cross-provider ciphertext decrypted: {got:?}");
    // The untouched row still decrypts.
    let s = a
        .model_key_secret(&m, KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s.key.expose(), OPENAI_KEY);
}

#[tokio::test]
async fn wrong_master_key_cannot_decrypt() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = store.tenant(tenant(&store, "A").await);
    ts.set_model_key(&master(), &new_key(KeyProvider::OpenAi, OPENAI_KEY))
        .await
        .unwrap();
    let other = MasterKey::from_bytes(&[9u8; 32]).unwrap();
    assert!(
        ts.model_key_secret(&other, KeyProvider::OpenAi)
            .await
            .is_err()
    );
}

// ----- status and versions ----------------------------------------------------

#[tokio::test]
async fn status_updates_follow_the_current_version_only() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = store.tenant(tenant(&store, "A").await);
    let m = master();
    ts.set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY))
        .await
        .unwrap();

    // Mark invalid at the current version.
    assert!(
        ts.set_model_key_status(
            KeyProvider::OpenAi,
            1,
            KeyStatus::Invalid,
            Some("authentication failed")
        )
        .await
        .unwrap()
    );
    let i = ts.model_key(KeyProvider::OpenAi).await.unwrap().unwrap();
    assert_eq!(i.status, KeyStatus::Invalid);
    assert_eq!(i.status_reason.as_deref(), Some("authentication failed"));
    // Setting the same status again changes nothing.
    assert!(
        !ts.set_model_key_status(
            KeyProvider::OpenAi,
            1,
            KeyStatus::Invalid,
            Some("authentication failed")
        )
        .await
        .unwrap()
    );

    // Replacing resets to valid and bumps the version.
    let r = ts
        .set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY_2))
        .await
        .unwrap();
    assert_eq!(r.version, 2);
    assert_eq!(r.status, KeyStatus::Valid);
    assert_eq!(r.status_reason, None);

    // A run that started with version 1 reports failure late: ignored.
    assert!(
        !ts.set_model_key_status(KeyProvider::OpenAi, 1, KeyStatus::Invalid, Some("late"))
            .await
            .unwrap()
    );
    let i = ts.model_key(KeyProvider::OpenAi).await.unwrap().unwrap();
    assert_eq!(i.status, KeyStatus::Valid);
    assert_eq!(i.version, 2);

    // Current version: invalid, then a successful call restores valid and
    // clears the reason.
    assert!(
        ts.set_model_key_status(KeyProvider::OpenAi, 2, KeyStatus::Invalid, Some("quota"))
            .await
            .unwrap()
    );
    assert!(
        ts.set_model_key_status(KeyProvider::OpenAi, 2, KeyStatus::Valid, Some("ignored"))
            .await
            .unwrap()
    );
    let i = ts.model_key(KeyProvider::OpenAi).await.unwrap().unwrap();
    assert_eq!(i.status, KeyStatus::Valid);
    assert_eq!(i.status_reason, None);

    // No key registered for the provider: nothing to update.
    assert!(
        !ts.set_model_key_status(KeyProvider::Anthropic, 1, KeyStatus::Invalid, None)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn status_update_on_one_provider_leaves_the_other_alone() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = store.tenant(tenant(&store, "A").await);
    let m = master();
    ts.set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY))
        .await
        .unwrap();
    ts.set_model_key(&m, &new_key(KeyProvider::Anthropic, ANTHROPIC_KEY))
        .await
        .unwrap();
    assert!(
        ts.set_model_key_status(KeyProvider::OpenAi, 1, KeyStatus::Invalid, Some("401"))
            .await
            .unwrap()
    );
    let a = ts.model_key(KeyProvider::Anthropic).await.unwrap().unwrap();
    assert_eq!(a.status, KeyStatus::Valid);
}

// ----- tenant deletion ---------------------------------------------------------

#[tokio::test]
async fn deleting_the_tenant_removes_its_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let store = Store::open(&path).await.unwrap();
    let ta = tenant(&store, "A").await;
    let tb = tenant(&store, "B").await;
    let m = master();
    let a = store.tenant(ta);
    a.set_model_key(&m, &new_key(KeyProvider::OpenAi, OPENAI_KEY))
        .await
        .unwrap();
    a.set_model_key(&m, &new_key(KeyProvider::Anthropic, ANTHROPIC_KEY))
        .await
        .unwrap();
    store
        .tenant(tb)
        .set_model_key(&m, &new_key(KeyProvider::OpenAi, B_OPENAI_KEY))
        .await
        .unwrap();

    store.tenant(ta).delete_tenant().await.unwrap();

    let pool = raw_pool(&path).await;
    let left_a: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM tenant_model_keys WHERE tenant_id = ?")
            .bind(ta.to_string())
            .fetch_one(&pool)
            .await
            .unwrap();
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tenant_model_keys")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert_eq!(left_a, 0);
    assert_eq!(total, 1, "only B's key remains");

    assert!(store.tenant(ta).model_keys().await.unwrap().is_empty());
    let sb = store
        .tenant(tb)
        .model_key_secret(&m, KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sb.key.expose(), B_OPENAI_KEY);
}

// ----- usage by credential source ------------------------------------------------

fn usage(agent: AgentKey, provider: &str, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: None,
        run_id: RunId::new(),
        provider: provider.into(),
        model: "gpt-6.1-sol".into(),
        input_tokens: 200,
        output_tokens: 50,
        cache_creation_tokens: 0,
        cache_read_tokens: 800,
        cost_micros: cost,
    }
}

const TENANT_KEY: UsageMeta = UsageMeta {
    source: CredentialSource::Tenant,
    priced: true,
};
const TENANT_UNPRICED: UsageMeta = UsageMeta {
    source: CredentialSource::Tenant,
    priced: false,
};

#[tokio::test]
async fn usage_meta_default_is_priced_platform() {
    let d = UsageMeta::default();
    assert_eq!(d.source, CredentialSource::Platform);
    assert!(d.priced);
    assert_eq!(CredentialSource::default(), CredentialSource::Platform);
}

#[tokio::test]
async fn tenant_key_usage_excluded_from_platform_month_total() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = store.tenant(tenant(&store, "A").await);
    let agent = AgentKey::random();

    // Platform: $10. Tenant key: $300 priced + one unpriced call.
    ts.record_usage(&usage(agent, "anthropic", 10_000_000))
        .await
        .unwrap();
    ts.record_usage_with(&usage(agent, "openai", 300_000_000), TENANT_KEY)
        .await
        .unwrap();
    ts.record_usage_with(&usage(agent, "openai", 0), TENANT_UNPRICED)
        .await
        .unwrap();
    // An explicit platform row via record_usage_with counts as platform.
    ts.record_usage_with(&usage(agent, "anthropic", 5), UsageMeta::default())
        .await
        .unwrap();

    let now = Utc::now();
    let platform = ts
        .month_usage_by_source(now, CredentialSource::Platform)
        .await
        .unwrap();
    assert_eq!(platform.calls, 2);
    assert_eq!(platform.cost_micros, 10_000_005);
    assert_eq!(platform.input_tokens, 400);

    let tenant_src = ts
        .month_usage_by_source(now, CredentialSource::Tenant)
        .await
        .unwrap();
    assert_eq!(tenant_src.calls, 2, "unpriced rows are still counted");
    assert_eq!(tenant_src.cost_micros, 300_000_000);
    assert_eq!(tenant_src.input_tokens, 400);
    assert_eq!(tenant_src.output_tokens, 100);
    assert_eq!(tenant_src.cache_read_tokens, 1600);

    // The overall month total still covers every source.
    let all = ts.month_usage(now).await.unwrap();
    assert_eq!(all.calls, 4);
    assert_eq!(all.cost_micros, 310_000_005);

    // Another month has nothing.
    let next = now + Duration::days(40);
    assert_eq!(
        ts.month_usage_by_source(next, CredentialSource::Platform)
            .await
            .unwrap()
            .calls,
        0
    );
}

#[tokio::test]
async fn usage_by_source_is_tenant_scoped() {
    let store = Store::open_in_memory().await.unwrap();
    let a = store.tenant(tenant(&store, "A").await);
    let b = store.tenant(tenant(&store, "B").await);
    let agent = AgentKey::random();
    a.record_usage_with(&usage(agent, "openai", 7), TENANT_KEY)
        .await
        .unwrap();
    a.record_usage(&usage(agent, "anthropic", 3)).await.unwrap();
    let now = Utc::now();
    for src in [CredentialSource::Platform, CredentialSource::Tenant] {
        assert_eq!(b.month_usage_by_source(now, src).await.unwrap().calls, 0);
    }
    let from = now - Duration::hours(1);
    assert!(
        b.usage_by_agent_and_source(from, now)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn usage_by_agent_and_source_groups_and_orders() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = store.tenant(tenant(&store, "A").await);
    let k1 = AgentKey::random();
    let k2 = AgentKey::random();

    // k1: tenant rows recorded before the platform row (ordering must not
    // depend on insertion order).
    ts.record_usage_with(&usage(k1, "openai", 100), TENANT_KEY)
        .await
        .unwrap();
    ts.record_usage_with(&usage(k1, "openai", 0), TENANT_UNPRICED)
        .await
        .unwrap();
    ts.record_usage(&usage(k1, "anthropic", 40)).await.unwrap();
    ts.record_usage(&usage(k1, "anthropic", 2)).await.unwrap();
    // k2: tenant only, all unpriced.
    ts.record_usage_with(&usage(k2, "openai", 0), TENANT_UNPRICED)
        .await
        .unwrap();

    let from = Utc::now() - Duration::hours(1);
    let rows = ts
        .usage_by_agent_and_source(from, Utc::now())
        .await
        .unwrap();
    assert_eq!(rows.len(), 3, "{rows:?}");

    // Sorted by agent key, then platform before tenant.
    let rank = |s: CredentialSource| match s {
        CredentialSource::Platform => 0,
        CredentialSource::Tenant => 1,
    };
    for w in rows.windows(2) {
        let a = (w[0].usage.agent_key.to_string(), rank(w[0].source));
        let b = (w[1].usage.agent_key.to_string(), rank(w[1].source));
        assert!(a < b, "not sorted: {rows:?}");
    }

    let find = |k: AgentKey, s: CredentialSource| {
        rows.iter()
            .find(|r| r.usage.agent_key == k && r.source == s)
            .unwrap_or_else(|| panic!("missing group {k} {s:?}: {rows:?}"))
    };
    let p1 = find(k1, CredentialSource::Platform);
    assert_eq!(p1.usage.summary.calls, 2);
    assert_eq!(p1.usage.summary.cost_micros, 42);
    assert_eq!(p1.unpriced_calls, 0);
    let t1 = find(k1, CredentialSource::Tenant);
    assert_eq!(t1.usage.summary.calls, 2);
    assert_eq!(t1.usage.summary.cost_micros, 100);
    assert_eq!(t1.unpriced_calls, 1);
    let t2 = find(k2, CredentialSource::Tenant);
    assert_eq!(t2.usage.summary.calls, 1);
    assert_eq!(t2.usage.summary.cost_micros, 0);
    assert_eq!(t2.unpriced_calls, 1);
    assert!(
        !rows
            .iter()
            .any(|r| r.usage.agent_key == k2 && r.source == CredentialSource::Platform)
    );

    // Outside the range: nothing.
    let old = ts
        .usage_by_agent_and_source(from - Duration::days(10), from - Duration::days(9))
        .await
        .unwrap();
    assert!(old.is_empty());
}

#[tokio::test]
async fn credential_source_and_priced_are_stored_on_the_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let store = Store::open(&path).await.unwrap();
    let ts = store.tenant(tenant(&store, "A").await);
    let agent = AgentKey::random();
    ts.record_usage(&usage(agent, "anthropic", 1))
        .await
        .unwrap();
    ts.record_usage_with(&usage(agent, "openai", 0), TENANT_UNPRICED)
        .await
        .unwrap();

    let pool = raw_pool(&path).await;
    let mut rows: Vec<(String, String, i64)> =
        sqlx::query_as("SELECT provider, credential_source, priced FROM model_usage")
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    rows.sort();
    assert_eq!(
        rows,
        vec![
            ("anthropic".into(), "platform".into(), 1),
            ("openai".into(), "tenant".into(), 0),
        ]
    );
}
