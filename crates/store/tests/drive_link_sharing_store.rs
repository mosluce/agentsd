//! gdrive-share-link tasks 2.1, 2.2 and 5.1: migration 0026 (existing agents
//! read as default-on, existing files as not shared), the per-agent default
//! and per-file flag with tenant isolation, and the three security event
//! kinds.

use std::path::{Path, PathBuf};

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, TenantId, TenantRole};
use agents_store::{
    AgentDefinition, DriveFileSource, NewSecurityEvent, SecurityEventFilter, SecurityEventKind,
    SkillChangeActor, SkillChatSource, Store, TenantStore,
};
use chrono::Utc;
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

async fn db_before_0026(dir: &Path) -> (PathBuf, SqlitePool) {
    let old = dir.join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0026" {
            std::fs::copy(e.path(), old.join(&name)).unwrap();
        }
    }
    let path = dir.join("agents.db");
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .foreign_keys(true),
    )
    .await
    .unwrap();
    sqlx::migrate::Migrator::new(old.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    (path, pool)
}

#[tokio::test]
async fn migration_reads_existing_agents_as_on_and_existing_files_as_unshared() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pool) = db_before_0026(dir.path()).await;
    let tenant_id = TenantId::random();
    let agent = AgentKey::random();
    sqlx::query(
        "INSERT INTO tenants (id, name, status, created_at, updated_at)
         VALUES (?, 't', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .bind(tenant_id.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agents (agent_key, tenant_id, slug, name, model, effort, network,
            instructions, created_at, updated_at)
         VALUES (?, ?, 'a', 'A', 'm', 'low', 'none', 'i',
            '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .bind(agent.to_string())
    .bind(tenant_id.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO drive_files (tenant_id, agent_key, file_id, name, mime_type, source, added_at)
         VALUES (?, ?, 'f1', 'Doc', 'text/plain', 'created', '2026-01-01T00:00:00Z')",
    )
    .bind(tenant_id.to_string())
    .bind(agent.to_string())
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let ts = store.tenant(tenant_id);
    assert_eq!(
        ts.drive_link_sharing_default(agent).await.unwrap(),
        Some(true)
    );
    let file = ts
        .agent(agent)
        .await
        .unwrap()
        .drive_file("f1")
        .await
        .unwrap()
        .unwrap();
    assert!(!file.link_shared);
}

#[tokio::test]
async fn new_agents_default_on_and_the_default_switches() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let key = ts.create_agent(def("writer")).await.unwrap().key;
    assert_eq!(
        ts.drive_link_sharing_default(key).await.unwrap(),
        Some(true)
    );

    assert!(ts.set_drive_link_sharing_default(key, false).await.unwrap());
    assert_eq!(
        ts.drive_link_sharing_default(key).await.unwrap(),
        Some(false)
    );
    assert!(ts.set_drive_link_sharing_default(key, true).await.unwrap());
    assert_eq!(
        ts.drive_link_sharing_default(key).await.unwrap(),
        Some(true)
    );

    let ghost = AgentKey::random();
    assert_eq!(ts.drive_link_sharing_default(ghost).await.unwrap(), None);
    assert!(
        !ts.set_drive_link_sharing_default(ghost, false)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn tenants_cannot_read_or_change_each_others_default() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "A").await;
    let b = tenant(&store, "B").await;
    let key_a = a.create_agent(def("writer")).await.unwrap().key;
    let key_b = b.create_agent(def("writer")).await.unwrap().key;

    assert_eq!(b.drive_link_sharing_default(key_a).await.unwrap(), None);
    assert!(
        !b.set_drive_link_sharing_default(key_a, false)
            .await
            .unwrap()
    );
    assert_eq!(
        a.drive_link_sharing_default(key_a).await.unwrap(),
        Some(true)
    );

    assert!(
        a.set_drive_link_sharing_default(key_a, false)
            .await
            .unwrap()
    );
    assert_eq!(
        a.drive_link_sharing_default(key_a).await.unwrap(),
        Some(false)
    );
    assert_eq!(
        b.drive_link_sharing_default(key_b).await.unwrap(),
        Some(true)
    );
}

#[tokio::test]
async fn link_shared_is_per_file_and_isolated_between_agents_and_tenants() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "A").await;
    let b = tenant(&store, "B").await;
    let agent_a = a
        .agent(a.create_agent(def("writer")).await.unwrap().key)
        .await
        .unwrap();
    let agent_a2 = a
        .agent(a.create_agent(def("other")).await.unwrap().key)
        .await
        .unwrap();
    let agent_b = b
        .agent(b.create_agent(def("writer")).await.unwrap().key)
        .await
        .unwrap();
    for ag in [&agent_a, &agent_a2, &agent_b] {
        ag.add_drive_file("same-id", "Doc", "text/plain", DriveFileSource::Created)
            .await
            .unwrap();
    }

    assert!(
        agent_a
            .set_drive_file_link_shared("same-id", true)
            .await
            .unwrap()
    );
    let shared = |ag: &agents_store::AgentStore| {
        let ag = ag.clone();
        async move { ag.drive_file("same-id").await.unwrap().unwrap().link_shared }
    };
    assert!(shared(&agent_a).await);
    assert!(!shared(&agent_a2).await);
    assert!(!shared(&agent_b).await);

    assert!(
        agent_a
            .set_drive_file_link_shared("same-id", false)
            .await
            .unwrap()
    );
    assert!(!shared(&agent_a).await);
    assert!(
        !agent_a
            .set_drive_file_link_shared("missing", true)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn drive_sharing_events_are_recorded_and_read_back() {
    let store = Store::open_in_memory().await.unwrap();
    let tenant_id = TenantId::random();
    let log = store.security_events();

    for k in [
        SecurityEventKind::DriveLinkSharingDefaultChanged,
        SecurityEventKind::DriveFileLinkShared,
        SecurityEventKind::DriveFileLinkUnshared,
    ] {
        assert_eq!(SecurityEventKind::parse(k.as_str()), Some(k));
    }

    let console = NewSecurityEvent::drive_link_sharing_default_changed("writer", false)
        .tenant(tenant_id)
        .actor("owner-1");
    assert_eq!(
        console.kind,
        SecurityEventKind::DriveLinkSharingDefaultChanged
    );
    log.record(&console, Utc::now()).await.unwrap();

    let actor = SkillChangeActor::chat(
        "u-1",
        Some("Mei".into()),
        TenantRole::Admin,
        SkillChatSource {
            channel_kind: "line".into(),
            ..SkillChatSource::default()
        },
    );
    let shared = NewSecurityEvent::drive_file_link_sharing(true, "writer", "file-1", &actor)
        .tenant(tenant_id);
    let unshared = NewSecurityEvent::drive_file_link_sharing(false, "writer", "file-1", &actor)
        .tenant(tenant_id);
    assert_eq!(shared.kind, SecurityEventKind::DriveFileLinkShared);
    assert_eq!(unshared.kind, SecurityEventKind::DriveFileLinkUnshared);
    log.record(&shared, Utc::now()).await.unwrap();
    log.record(&unshared, Utc::now()).await.unwrap();

    let rows = log
        .query(&SecurityEventFilter {
            tenant: Some(tenant_id),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    let find = |k| rows.iter().find(|e| e.kind == k).unwrap();

    let c = find(SecurityEventKind::DriveLinkSharingDefaultChanged);
    assert_eq!(c.subject.as_deref(), Some("writer"));
    assert_eq!(c.actor_user_id.as_deref(), Some("owner-1"));
    assert_eq!(c.detail.agent.as_deref(), Some("writer"));
    assert_eq!(c.detail.link_sharing, Some(false));

    for k in [
        SecurityEventKind::DriveFileLinkShared,
        SecurityEventKind::DriveFileLinkUnshared,
    ] {
        let e = find(k);
        assert_eq!(e.subject.as_deref(), Some("file-1"));
        assert_eq!(e.actor_user_id.as_deref(), Some("u-1"));
        assert_eq!(e.detail.agent.as_deref(), Some("writer"));
        assert_eq!(e.detail.channel_kind.as_deref(), Some("line"));
        assert_eq!(e.detail.link_sharing, None);
    }
}
