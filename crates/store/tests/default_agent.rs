//! owner-dm-agent: the tenant's default agent, clearing it on agent
//! deletion, resetting direct-message conversations and migration 0012.

use std::path::Path;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, TenantId};
use agents_store::{AgentDefinition, MessageRole, Store, StoreError, TenantStore};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("Agent {slug}"),
        model: "claude-test".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: "x".into(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

async fn tenant(store: &Store, name: &str) -> TenantStore {
    let id: TenantId = store
        .operator()
        .create_tenant(name, "owner")
        .await
        .unwrap()
        .id;
    store.tenant(id)
}

async fn agent(ts: &TenantStore, slug: &str) -> AgentKey {
    ts.create_agent(def(slug)).await.unwrap().key
}

#[tokio::test]
async fn default_agent_can_be_set_and_cleared_and_is_unset_without_agents() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    assert_eq!(ts.default_agent().await.unwrap(), None);
    let w = agent(&ts, "w").await;
    let r = agent(&ts, "r").await;
    ts.set_default_agent(Some(r)).await.unwrap();
    assert_eq!(ts.default_agent().await.unwrap(), Some(r));
    ts.set_default_agent(None).await.unwrap();
    assert_eq!(ts.default_agent().await.unwrap(), None);
    ts.set_default_agent(Some(w)).await.unwrap();
    assert_eq!(ts.default_agent().await.unwrap(), Some(w));
}

#[tokio::test]
async fn first_agent_becomes_default_and_second_does_not_change_it() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let first = agent(&ts, "first").await;
    assert_eq!(ts.default_agent().await.unwrap(), Some(first));
    let _second = agent(&ts, "second").await;
    assert_eq!(ts.default_agent().await.unwrap(), Some(first));
}

#[tokio::test]
async fn cleared_default_stays_unset_when_another_agent_is_created() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let _first = agent(&ts, "first").await;
    ts.set_default_agent(None).await.unwrap();
    let _second = agent(&ts, "second").await;
    assert_eq!(ts.default_agent().await.unwrap(), None);
}

#[tokio::test]
async fn deleting_the_default_agent_does_not_reassign_another() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let first = agent(&ts, "first").await;
    let _second = agent(&ts, "second").await;
    assert_eq!(ts.default_agent().await.unwrap(), Some(first));
    assert!(ts.delete_agent(first).await.unwrap());
    assert_eq!(ts.default_agent().await.unwrap(), None);
}

#[tokio::test]
async fn another_tenants_agent_is_rejected() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "A").await;
    let b = tenant(&store, "B").await;
    let mine = agent(&a, "w").await;
    let theirs = agent(&b, "w").await;
    a.set_default_agent(Some(mine)).await.unwrap();
    b.set_default_agent(None).await.unwrap();
    let err = a.set_default_agent(Some(theirs)).await.unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
    assert_eq!(a.default_agent().await.unwrap(), Some(mine));
    assert_eq!(b.default_agent().await.unwrap(), None);
}

#[tokio::test]
async fn deleting_the_default_agent_clears_the_setting_but_other_deletions_do_not() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let w = agent(&ts, "w").await;
    let r = agent(&ts, "r").await;
    assert_eq!(ts.default_agent().await.unwrap(), Some(w));
    assert!(ts.delete_agent(r).await.unwrap());
    assert_eq!(ts.default_agent().await.unwrap(), Some(w));
    assert!(ts.delete_agent(w).await.unwrap());
    assert_eq!(ts.default_agent().await.unwrap(), None);
    // The tenant has no agents left, so the next one is its first again and
    // becomes the default (a new key, never the deleted one).
    let w2 = agent(&ts, "w").await;
    assert_ne!(w2, w);
    assert_eq!(ts.default_agent().await.unwrap(), Some(w2));
}

#[tokio::test]
async fn superseding_by_key_keeps_history_and_starts_empty_for_every_agent() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let other = tenant(&store, "B").await;
    let w = ts.agent(agent(&ts, "w").await).await.unwrap();
    let r = ts.agent(agent(&ts, "r").await).await.unwrap();
    let ow = other.agent(agent(&other, "w").await).await.unwrap();

    let cw = w
        .get_or_create_conversation("discord", "dm1")
        .await
        .unwrap();
    w.append_message(cw.id, MessageRole::User, &serde_json::json!("Falcon"))
        .await
        .unwrap();
    let cr = r
        .get_or_create_conversation("discord", "dm1")
        .await
        .unwrap();
    let keep = w
        .get_or_create_conversation("discord", "thread9")
        .await
        .unwrap();
    let co = ow
        .get_or_create_conversation("discord", "dm1")
        .await
        .unwrap();

    assert_eq!(
        ts.supersede_conversations_by_key("discord", "dm1")
            .await
            .unwrap(),
        2
    );

    let next = w
        .get_or_create_conversation("discord", "dm1")
        .await
        .unwrap();
    assert_ne!(next.id, cw.id);
    assert!(w.conversation_messages(next.id).await.unwrap().is_empty());
    assert_eq!(w.conversation_messages(cw.id).await.unwrap().len(), 1);
    assert_ne!(
        r.get_or_create_conversation("discord", "dm1")
            .await
            .unwrap()
            .id,
        cr.id
    );
    // Other keys and other tenants are untouched.
    assert_eq!(
        w.get_or_create_conversation("discord", "thread9")
            .await
            .unwrap()
            .id,
        keep.id
    );
    assert_eq!(
        ow.get_or_create_conversation("discord", "dm1")
            .await
            .unwrap()
            .id,
        co.id
    );
}

#[tokio::test]
async fn migration_0012_backfills_the_earliest_agent_and_leaves_agentless_tenants_unset() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0012" {
            std::fs::copy(e.path(), old.join(&name)).unwrap();
        }
    }
    let path = dir.path().join("agents.db");
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::migrate::Migrator::new(old.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    for t in ["t1", "t2"] {
        sqlx::query(
            "INSERT INTO tenants (id, name, status, created_at, updated_at)
             VALUES (?, 't', 'active', 'x', 'x')",
        )
        .bind(t)
        .execute(&pool)
        .await
        .unwrap();
    }
    // t1: the earlier agent is inserted second and sorts later by key.
    for (key, at) in [("k-z-late", "2026-02-01"), ("k-a-early", "2026-01-01")] {
        sqlx::query(
            "INSERT INTO agents (agent_key, tenant_id, slug, name, model, effort, network,
                                 instructions, created_at, updated_at)
             VALUES (?, 't1', ?, ?, 'm', 'medium', 'none', 'x', ?, ?)",
        )
        .bind(key)
        .bind(key)
        .bind(key)
        .bind(at)
        .bind(at)
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;

    let _store = Store::open(&path).await.unwrap();
    let raw = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    for (id, want) in [("t1", Some("k-a-early")), ("t2", None)] {
        let v: Option<String> =
            sqlx::query_scalar("SELECT default_agent_key FROM tenants WHERE id = ?")
                .bind(id)
                .fetch_one(&raw)
                .await
                .unwrap();
        assert_eq!(v.as_deref(), want, "{id}");
    }
}
