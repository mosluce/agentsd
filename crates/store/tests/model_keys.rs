//! tenant-byok-providers task 1.2: tenant model keys (D6) and the credential
//! source of usage rows (D7).

use std::path::Path;

use agents_core::{AgentId, AgentKey, RunId, TenantId};
use agents_store::{
    AgentDefinition, CredentialSource, KeyProvider, KeyStatus, MasterKey, NewModelKey,
    SecretString, Store, StoreError, TenantStore, UsageMeta, UsageRecord,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{Duration, TimeZone, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

const ANTHROPIC_KEY: &str = "sk-ant-api03-FAKE0123456789abcdefWXYZ";
const OPENAI_KEY: &str = "sk-proj-FAKE0123456789abcdefa1b2";
const OPENAI_KEY_2: &str = "sk-proj-FAKE9876543210fedcbaz9y8";

fn master(byte: u8) -> MasterKey {
    MasterKey::from_base64(&STANDARD.encode([byte; 32])).unwrap()
}

fn new_key(provider: KeyProvider, key: &str, by: &str) -> NewModelKey {
    NewModelKey {
        provider,
        key: SecretString::new(key),
        created_by: by.into(),
    }
}

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("Agent {slug}"),
        model: "claude-test".into(),
        effort: agents_core::agent::Effort::High,
        network: agents_core::sandbox::NetworkMode::Egress,
        instructions: "be nice".into(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

fn usage(agent: AgentKey, provider: &str, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: None,
        run_id: RunId::new(),
        provider: provider.into(),
        model: "m".into(),
        input_tokens: 10,
        output_tokens: 20,
        cache_creation_tokens: 1,
        cache_read_tokens: 2,
        cost_micros: cost,
    }
}

async fn two_tenants(store: &Store) -> (TenantStore, TenantStore) {
    let op = store.operator();
    let a = op.create_tenant("Tenant A", "owner-a").await.unwrap();
    let b = op.create_tenant("Tenant B", "owner-b").await.unwrap();
    (store.tenant(a.id), store.tenant(b.id))
}

async fn raw(path: &Path) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

#[tokio::test]
async fn register_read_and_hint() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = two_tenants(&store).await;
    let k = master(1);
    assert!(a.model_keys().await.unwrap().is_empty());
    assert!(a.model_key(KeyProvider::OpenAi).await.unwrap().is_none());
    assert!(
        a.model_key_secret(&k, KeyProvider::OpenAi)
            .await
            .unwrap()
            .is_none()
    );

    // Registered in reverse order; listed in KeyProvider::ALL order.
    let o = a
        .set_model_key(&k, &new_key(KeyProvider::OpenAi, OPENAI_KEY, "u1"))
        .await
        .unwrap();
    let an = a
        .set_model_key(&k, &new_key(KeyProvider::Anthropic, ANTHROPIC_KEY, "u2"))
        .await
        .unwrap();
    assert_eq!(o.provider, KeyProvider::OpenAi);
    assert_eq!(o.hint, "sk-proj-…a1b2");
    assert_eq!(o.version, 1);
    assert_eq!(o.status, KeyStatus::Valid);
    assert_eq!(o.status_reason, None);
    assert_eq!(o.created_by, "u1");
    assert_eq!(an.hint, "sk-ant-…WXYZ");

    let list = a.model_keys().await.unwrap();
    assert_eq!(list, vec![an.clone(), o.clone()]);
    assert_eq!(a.model_key(KeyProvider::OpenAi).await.unwrap(), Some(o));
    for info in &list {
        let shown = format!("{info:?}");
        assert!(!shown.contains("FAKE0123"), "{shown}");
    }

    let secret = a
        .model_key_secret(&k, KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(secret.provider, KeyProvider::OpenAi);
    assert_eq!(secret.key.expose(), OPENAI_KEY);
    assert_eq!(secret.version, 1);
    assert!(!format!("{secret:?}").contains("FAKE0123"));

    // A wrong master key cannot decrypt.
    assert!(matches!(
        a.model_key_secret(&master(2), KeyProvider::OpenAi).await,
        Err(StoreError::Crypto(_))
    ));
}

#[tokio::test]
async fn database_holds_only_ciphertext_and_hint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let store = Store::open(&path).await.unwrap();
    let (a, _) = two_tenants(&store).await;
    a.set_model_key(&master(1), &new_key(KeyProvider::OpenAi, OPENAI_KEY, "u"))
        .await
        .unwrap();
    let pool = raw(&path).await;
    let (blob, hint): (Vec<u8>, String) =
        sqlx::query_as("SELECT encrypted_key, key_hint FROM tenant_model_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(hint, "sk-proj-…a1b2");
    let needle = b"FAKE0123456789";
    assert!(!blob.windows(needle.len()).any(|w| w == needle));
    // Nothing else in the row contains the key either.
    let dump: String = sqlx::query_scalar(
        "SELECT provider || key_hint || status || COALESCE(status_reason, '') || created_by
         FROM tenant_model_keys",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!dump.contains("FAKE0123"), "{dump}");
}

#[tokio::test]
async fn keys_are_invisible_across_tenants() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, b) = two_tenants(&store).await;
    let k = master(1);
    a.set_model_key(&k, &new_key(KeyProvider::OpenAi, OPENAI_KEY, "u"))
        .await
        .unwrap();
    assert!(b.model_keys().await.unwrap().is_empty());
    assert!(b.model_key(KeyProvider::OpenAi).await.unwrap().is_none());
    assert!(
        b.model_key_secret(&k, KeyProvider::OpenAi)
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
    // B's own key does not touch A's.
    b.set_model_key(&k, &new_key(KeyProvider::OpenAi, OPENAI_KEY_2, "v"))
        .await
        .unwrap();
    let sa = a.model_key_secret(&k, KeyProvider::OpenAi).await.unwrap();
    let sb = b.model_key_secret(&k, KeyProvider::OpenAi).await.unwrap();
    assert_eq!(sa.unwrap().key.expose(), OPENAI_KEY);
    assert_eq!(sb.unwrap().key.expose(), OPENAI_KEY_2);
    assert_eq!(
        a.model_key(KeyProvider::OpenAi)
            .await
            .unwrap()
            .unwrap()
            .status,
        KeyStatus::Valid
    );
}

#[tokio::test]
async fn ciphertext_moved_to_another_tenant_or_provider_fails_to_decrypt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let store = Store::open(&path).await.unwrap();
    let (a, b) = two_tenants(&store).await;
    let k = master(1);
    a.set_model_key(&k, &new_key(KeyProvider::OpenAi, OPENAI_KEY, "u"))
        .await
        .unwrap();
    b.set_model_key(&k, &new_key(KeyProvider::OpenAi, OPENAI_KEY_2, "v"))
        .await
        .unwrap();
    b.set_model_key(&k, &new_key(KeyProvider::Anthropic, ANTHROPIC_KEY, "v"))
        .await
        .unwrap();
    let pool = raw(&path).await;
    // Copy A's OpenAI ciphertext into B's OpenAI row and B's Anthropic row.
    sqlx::query(
        "UPDATE tenant_model_keys SET encrypted_key =
            (SELECT encrypted_key FROM tenant_model_keys WHERE tenant_id = ? AND provider = 'openai')
         WHERE tenant_id = ?",
    )
    .bind(a.tenant_id().to_string())
    .bind(b.tenant_id().to_string())
    .execute(&pool)
    .await
    .unwrap();
    for p in KeyProvider::ALL {
        assert!(
            matches!(b.model_key_secret(&k, p).await, Err(StoreError::Crypto(_))),
            "{p:?}"
        );
    }
    // Same tenant, other provider: A's OpenAI ciphertext as A's Anthropic key.
    a.set_model_key(&k, &new_key(KeyProvider::Anthropic, ANTHROPIC_KEY, "u"))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE tenant_model_keys SET encrypted_key =
            (SELECT encrypted_key FROM tenant_model_keys WHERE tenant_id = ?1 AND provider = 'openai')
         WHERE tenant_id = ?1 AND provider = 'anthropic'",
    )
    .bind(a.tenant_id().to_string())
    .execute(&pool)
    .await
    .unwrap();
    assert!(matches!(
        a.model_key_secret(&k, KeyProvider::Anthropic).await,
        Err(StoreError::Crypto(_))
    ));
    // The untouched row still decrypts.
    let s = a.model_key_secret(&k, KeyProvider::OpenAi).await.unwrap();
    assert_eq!(s.unwrap().key.expose(), OPENAI_KEY);
}

#[tokio::test]
async fn replace_increments_version_and_resets_status() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = two_tenants(&store).await;
    let k = master(1);
    let v1 = a
        .set_model_key(&k, &new_key(KeyProvider::OpenAi, OPENAI_KEY, "u1"))
        .await
        .unwrap();
    assert!(
        a.set_model_key_status(
            KeyProvider::OpenAi,
            v1.version,
            KeyStatus::Invalid,
            Some("HTTP 401")
        )
        .await
        .unwrap()
    );
    let bad = a.model_key(KeyProvider::OpenAi).await.unwrap().unwrap();
    assert_eq!(bad.status, KeyStatus::Invalid);
    assert_eq!(bad.status_reason.as_deref(), Some("HTTP 401"));
    assert_eq!(bad.version, 1);

    let v2 = a
        .set_model_key(&k, &new_key(KeyProvider::OpenAi, OPENAI_KEY_2, "u2"))
        .await
        .unwrap();
    assert_eq!(v2.version, 2);
    assert_eq!(v2.status, KeyStatus::Valid);
    assert_eq!(v2.status_reason, None);
    assert_eq!(v2.created_by, "u2");
    assert_eq!(v2.hint, "sk-proj-…z9y8");
    let s = a
        .model_key_secret(&k, KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((s.key.expose(), s.version), (OPENAI_KEY_2, 2));
    // Still one row per provider.
    assert_eq!(a.model_keys().await.unwrap().len(), 1);

    let v3 = a
        .set_model_key(&k, &new_key(KeyProvider::OpenAi, OPENAI_KEY, "u3"))
        .await
        .unwrap();
    assert_eq!(v3.version, 3);
}

#[tokio::test]
async fn status_update_only_applies_to_the_current_version() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = two_tenants(&store).await;
    let k = master(1);
    let p = KeyProvider::Anthropic;
    a.set_model_key(&k, &new_key(p, ANTHROPIC_KEY, "u"))
        .await
        .unwrap();
    a.set_model_key(&k, &new_key(p, ANTHROPIC_KEY, "u"))
        .await
        .unwrap(); // version 2
    // A run that started with version 1 reports an auth failure late.
    assert!(
        !a.set_model_key_status(p, 1, KeyStatus::Invalid, Some("stale"))
            .await
            .unwrap()
    );
    let info = a.model_key(p).await.unwrap().unwrap();
    assert_eq!((info.status, info.version), (KeyStatus::Valid, 2));

    // Same status as now: nothing changes.
    assert!(
        !a.set_model_key_status(p, 2, KeyStatus::Valid, None)
            .await
            .unwrap()
    );
    assert!(
        a.set_model_key_status(p, 2, KeyStatus::Invalid, Some("quota"))
            .await
            .unwrap()
    );
    assert!(
        !a.set_model_key_status(p, 2, KeyStatus::Invalid, Some("again"))
            .await
            .unwrap()
    );
    let info = a.model_key(p).await.unwrap().unwrap();
    assert_eq!(info.status_reason.as_deref(), Some("quota"));
    // A later successful call flips it back and clears the reason.
    assert!(
        a.set_model_key_status(p, 2, KeyStatus::Valid, Some("ignored"))
            .await
            .unwrap()
    );
    let info = a.model_key(p).await.unwrap().unwrap();
    assert_eq!((info.status, info.status_reason), (KeyStatus::Valid, None));
    // No key for the other provider.
    assert!(
        !a.set_model_key_status(KeyProvider::OpenAi, 1, KeyStatus::Invalid, None)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn removal() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = two_tenants(&store).await;
    let k = master(1);
    a.set_model_key(&k, &new_key(KeyProvider::OpenAi, OPENAI_KEY, "u"))
        .await
        .unwrap();
    a.set_model_key(&k, &new_key(KeyProvider::Anthropic, ANTHROPIC_KEY, "u"))
        .await
        .unwrap();
    assert!(a.remove_model_key(KeyProvider::OpenAi).await.unwrap());
    assert!(!a.remove_model_key(KeyProvider::OpenAi).await.unwrap());
    assert!(a.model_key(KeyProvider::OpenAi).await.unwrap().is_none());
    assert!(
        a.model_key_secret(&k, KeyProvider::OpenAi)
            .await
            .unwrap()
            .is_none()
    );
    let left = a.model_keys().await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].provider, KeyProvider::Anthropic);
    // Registering again starts over at version 1.
    let again = a
        .set_model_key(&k, &new_key(KeyProvider::OpenAi, OPENAI_KEY, "u"))
        .await
        .unwrap();
    assert_eq!(again.version, 1);
}

#[tokio::test]
async fn empty_key_and_unknown_tenant_are_rejected() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = two_tenants(&store).await;
    let k = master(1);
    assert!(matches!(
        a.set_model_key(&k, &new_key(KeyProvider::OpenAi, "", "u"))
            .await,
        Err(StoreError::InvalidArgument(_))
    ));
    let ghost = store.tenant(TenantId::from_u128(0xdead));
    assert!(matches!(
        ghost
            .set_model_key(&k, &new_key(KeyProvider::OpenAi, OPENAI_KEY, "u"))
            .await,
        Err(StoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn deleting_a_tenant_removes_its_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let store = Store::open(&path).await.unwrap();
    let (a, b) = two_tenants(&store).await;
    let k = master(1);
    for t in [&a, &b] {
        for (p, key) in [
            (KeyProvider::Anthropic, ANTHROPIC_KEY),
            (KeyProvider::OpenAi, OPENAI_KEY),
        ] {
            t.set_model_key(&k, &new_key(p, key, "u")).await.unwrap();
        }
    }
    let tid = a.tenant_id();
    a.delete_tenant().await.unwrap();
    let pool = raw(&path).await;
    let left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM tenant_model_keys WHERE tenant_id = ?")
            .bind(tid.to_string())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
    assert!(store.tenant(tid).model_keys().await.unwrap().is_empty());
    assert_eq!(b.model_keys().await.unwrap().len(), 2);
}

#[tokio::test]
async fn usage_rows_from_before_0009_are_platform_and_priced() {
    let dir = tempfile::tempdir().unwrap();
    let migrations = dir.path().join("old-migrations");
    std::fs::create_dir(&migrations).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for entry in std::fs::read_dir(&src).unwrap() {
        let name = entry.unwrap().file_name();
        let name = name.to_str().unwrap();
        if name.ends_with(".sql") && name < "0009" {
            std::fs::copy(src.join(name), migrations.join(name)).unwrap();
        }
    }
    let path = dir.path().join("old.db");
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::migrate::Migrator::new(migrations.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    let tenant = TenantId::from_u128(0x1234);
    let agent = AgentKey::derive(tenant, &AgentId::new("legacy").unwrap());
    let at = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    sqlx::query(
        "INSERT INTO model_usage (created_at, tenant_id, agent_key, run_id, provider, model,
            input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, cost_micros)
         VALUES (?, ?, ?, 'r', 'bedrock', 'm', 1, 2, 0, 0, 7)",
    )
    .bind(&at)
    .bind(tenant.to_string())
    .bind(agent.to_string())
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let pool = raw(&path).await;
    let (source, priced): (String, i64) =
        sqlx::query_as("SELECT credential_source, priced FROM model_usage")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((source.as_str(), priced), ("platform", 1));

    let t = store.tenant(tenant);
    let now = Utc::now();
    let platform = t
        .month_usage_by_source(now, CredentialSource::Platform)
        .await
        .unwrap();
    assert_eq!((platform.calls, platform.cost_micros), (1, 7));
    let tenant_src = t
        .month_usage_by_source(now, CredentialSource::Tenant)
        .await
        .unwrap();
    assert_eq!(tenant_src.calls, 0);
    let rows = t
        .usage_by_agent_and_source(now - Duration::days(1), now)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, CredentialSource::Platform);
    assert_eq!(rows[0].unpriced_calls, 0);
}

#[tokio::test]
async fn usage_by_credential_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let store = Store::open(&path).await.unwrap();
    let (a, b) = two_tenants(&store).await;
    let x = a.create_agent(def("x")).await.unwrap().key;
    let y = a.create_agent(def("y")).await.unwrap().key;
    let bx = b.create_agent(def("x")).await.unwrap().key;
    let tenant_priced = UsageMeta {
        source: CredentialSource::Tenant,
        priced: true,
    };
    let tenant_unpriced = UsageMeta {
        source: CredentialSource::Tenant,
        priced: false,
    };

    // record_usage keeps meaning a priced platform call.
    a.record_usage(&usage(x, "bedrock", 100)).await.unwrap();
    a.record_usage_with(&usage(x, "bedrock", 50), UsageMeta::default())
        .await
        .unwrap();
    a.record_usage_with(&usage(x, "openai", 3000), tenant_priced)
        .await
        .unwrap();
    a.record_usage_with(&usage(x, "openai", 0), tenant_unpriced)
        .await
        .unwrap();
    a.record_usage_with(&usage(y, "anthropic", 7), tenant_priced)
        .await
        .unwrap();
    b.record_usage(&usage(bx, "bedrock", 999_999))
        .await
        .unwrap();
    b.record_usage_with(&usage(bx, "openai", 888_888), tenant_priced)
        .await
        .unwrap();

    let pool = raw(&path).await;
    let stored: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT provider, credential_source, priced FROM model_usage
         WHERE tenant_id = ? ORDER BY id",
    )
    .bind(a.tenant_id().to_string())
    .fetch_all(&pool)
    .await
    .unwrap();
    let stored: Vec<(&str, &str, i64)> = stored
        .iter()
        .map(|(p, s, x)| (p.as_str(), s.as_str(), *x))
        .collect();
    assert_eq!(
        stored,
        [
            ("bedrock", "platform", 1),
            ("bedrock", "platform", 1),
            ("openai", "tenant", 1),
            ("openai", "tenant", 0),
            ("anthropic", "tenant", 1),
        ]
    );

    let now = Utc::now();
    let p = a
        .month_usage_by_source(now, CredentialSource::Platform)
        .await
        .unwrap();
    assert_eq!((p.calls, p.cost_micros), (2, 150));
    assert_eq!((p.input_tokens, p.output_tokens), (20, 40));
    assert_eq!((p.cache_creation_tokens, p.cache_read_tokens), (2, 4));
    let t = a
        .month_usage_by_source(now, CredentialSource::Tenant)
        .await
        .unwrap();
    assert_eq!((t.calls, t.cost_micros), (3, 3007));
    // Unchanged aggregate semantics: every source counts.
    let all = a.month_usage(now).await.unwrap();
    assert_eq!((all.calls, all.cost_micros), (5, 3157));
    let summary = a
        .usage_summary(Some(x), now - Duration::hours(1), now)
        .await
        .unwrap();
    assert_eq!((summary.calls, summary.cost_micros), (4, 3150));
    let per_agent = a
        .usage_by_agent(now - Duration::hours(1), now)
        .await
        .unwrap();
    assert_eq!(per_agent.len(), 2);

    // Another month is empty.
    let later = Utc.with_ymd_and_hms(2099, 1, 15, 0, 0, 0).unwrap();
    assert_eq!(
        a.month_usage_by_source(later, CredentialSource::Platform)
            .await
            .unwrap()
            .calls,
        0
    );

    let rows = a
        .usage_by_agent_and_source(now - Duration::hours(1), now)
        .await
        .unwrap();
    let mut expected_order = vec![
        (x, CredentialSource::Platform),
        (x, CredentialSource::Tenant),
        (y, CredentialSource::Tenant),
    ];
    expected_order.sort_by_key(|(k, s)| (k.to_string(), *s != CredentialSource::Platform));
    let got: Vec<(AgentKey, CredentialSource)> =
        rows.iter().map(|r| (r.usage.agent_key, r.source)).collect();
    assert_eq!(got, expected_order);
    let find = |k: AgentKey, s: CredentialSource| {
        rows.iter()
            .find(|r| r.usage.agent_key == k && r.source == s)
            .unwrap()
    };
    let xp = find(x, CredentialSource::Platform);
    assert_eq!(
        (xp.usage.summary.calls, xp.usage.summary.cost_micros),
        (2, 150)
    );
    assert_eq!(xp.unpriced_calls, 0);
    assert_eq!(xp.usage.agent_slug.as_ref().unwrap().as_str(), "x");
    let xt = find(x, CredentialSource::Tenant);
    assert_eq!(
        (xt.usage.summary.calls, xt.usage.summary.cost_micros),
        (2, 3000)
    );
    assert_eq!(xt.unpriced_calls, 1);
    let yt = find(y, CredentialSource::Tenant);
    assert_eq!((yt.usage.summary.calls, yt.unpriced_calls), (1, 0));
    assert_eq!(yt.usage.agent_slug.as_ref().unwrap().as_str(), "y");

    // Tenant B sees only its own rows.
    let rb = b
        .usage_by_agent_and_source(now - Duration::hours(1), now)
        .await
        .unwrap();
    assert_eq!(rb.len(), 2);
    assert!(rb.iter().all(|r| r.usage.agent_key == bx));
    assert_eq!(
        b.month_usage_by_source(now, CredentialSource::Platform)
            .await
            .unwrap()
            .cost_micros,
        999_999
    );
    // Outside the range: nothing.
    assert!(
        a.usage_by_agent_and_source(now - Duration::days(3), now - Duration::days(2))
            .await
            .unwrap()
            .is_empty()
    );
}
