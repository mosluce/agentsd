//! console-operator-tools 1.1 / 1.4 / 1.5: migration 0033 on an existing
//! database, invite provenance and the platform-only monthly spend.

use std::path::Path;

use agents_core::{AgentKey, RunId};
use agents_store::usage::UsageRecord;
use agents_store::{
    CredentialSource, INVITE_CREATOR_CLI, MAX_INVITE_NOTE_CHARS, Store, StoreError, UsageMeta,
};
use chrono::{Duration, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

#[tokio::test]
async fn older_invites_survive_migration_0033() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0033" {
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
    sqlx::query(
        "INSERT INTO invites (code_hash, created_at) VALUES (x'aa', '2026-11-01T00:00:00+00:00')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let invites = store.operator().list_invites().await.unwrap();
    assert_eq!(invites.len(), 1);
    assert_eq!(invites[0].created_by, None);
    assert_eq!(invites[0].note, None);
    assert_eq!(invites[0].tenant_id, None);
    assert!(store.operators().list().await.unwrap().is_empty());
}

#[tokio::test]
async fn invites_record_creator_note_and_the_tenant_they_created() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let cli = op
        .create_invite_with(None, Some(INVITE_CREATOR_CLI), Some("  給 A 公司  "))
        .await
        .unwrap();
    let console = op
        .create_invite_with(
            Some(Utc::now() + Duration::days(7)),
            Some("p_ops"),
            Some("   "),
        )
        .await
        .unwrap();
    let tenant = op
        .redeem_invite(cli.code.expose(), "Acme", "p_owner")
        .await
        .unwrap();

    let invites = op.list_invites().await.unwrap();
    assert_eq!(invites[0].id, console.id, "newest first");
    assert_eq!(invites[0].created_by.as_deref(), Some("p_ops"));
    assert_eq!(invites[0].note, None, "a blank note is none");
    assert!(invites[0].used_at.is_none());
    assert_eq!(invites[1].created_by.as_deref(), Some("cli"));
    assert_eq!(invites[1].note.as_deref(), Some("給 A 公司"));
    assert_eq!(invites[1].used_by.as_deref(), Some("p_owner"));
    assert_eq!(invites[1].tenant_id, Some(tenant.id.to_string()));

    let long = "x".repeat(MAX_INVITE_NOTE_CHARS + 1);
    for bad in [long.as_str(), "line\nbreak"] {
        assert!(matches!(
            op.create_invite_with(None, Some("cli"), Some(bad)).await,
            Err(StoreError::InvalidArgument(_))
        ));
    }
    let max = "y".repeat(MAX_INVITE_NOTE_CHARS);
    op.create_invite_with(None, Some("cli"), Some(&max))
        .await
        .unwrap();
}

fn usage(cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: AgentKey::random(),
        conversation_id: None,
        run_id: RunId::new(),
        provider: "anthropic".into(),
        model: "claude-sonnet-5-5".into(),
        input_tokens: 10,
        output_tokens: 10,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

#[tokio::test]
async fn platform_spend_leaves_out_tenant_keys() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let a = op.create_tenant("a", "p_a").await.unwrap().id;
    let b = op.create_tenant("b", "p_b").await.unwrap().id;
    store
        .tenant(a)
        .record_usage(&usage(1_500_000))
        .await
        .unwrap();
    store
        .tenant(a)
        .record_usage_with(
            &usage(9_000_000),
            UsageMeta {
                source: CredentialSource::Tenant,
                priced: true,
            },
        )
        .await
        .unwrap();
    // b used only its own key.
    store
        .tenant(b)
        .record_usage_with(
            &usage(4_000_000),
            UsageMeta {
                source: CredentialSource::Tenant,
                priced: true,
            },
        )
        .await
        .unwrap();
    let now = Utc::now();
    let spend = op
        .platform_spend_by_tenant(now - Duration::days(1), now + Duration::days(1))
        .await
        .unwrap();
    assert_eq!(spend, vec![(a, 1_500_000)]);
}
