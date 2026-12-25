//! Blind acceptance tests for gdrive-share-link (store layer), written from the
//! spec and design only.

use std::collections::HashSet;
use std::path::Path;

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

#[tokio::test]
async fn upgrade_from_pre_0026_db_defaults_agents_on_and_files_off() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let n = e.file_name().to_string_lossy().into_owned();
        if n.ends_with(".sql") && n.as_str() < "0026" {
            std::fs::copy(e.path(), old.join(&n)).unwrap();
        }
    }
    let path = dir.path().join("agents.db");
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
    let t = TenantId::random();
    let (a1, a2) = (AgentKey::random(), AgentKey::random());
    sqlx::query("INSERT INTO tenants (id, name, status, created_at, updated_at) VALUES (?, 't', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
        .bind(t.to_string())
        .execute(&pool)
        .await
        .unwrap();
    for (k, slug) in [(a1, "a"), (a2, "b")] {
        sqlx::query("INSERT INTO agents (agent_key, tenant_id, slug, name, model, effort, network, instructions, created_at, updated_at) VALUES (?, ?, ?, 'A', 'm', 'low', 'none', 'i', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .bind(k.to_string())
            .bind(t.to_string())
            .bind(slug)
            .execute(&pool)
            .await
            .unwrap();
    }
    for f in ["f1", "f2"] {
        sqlx::query("INSERT INTO drive_files (tenant_id, agent_key, file_id, name, mime_type, source, added_at) VALUES (?, ?, ?, 'Doc', 'text/plain', 'created', '2026-01-01T00:00:00Z')")
            .bind(t.to_string())
            .bind(a1.to_string())
            .bind(f)
            .execute(&pool)
            .await
            .unwrap();
    }
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let ts = store.tenant(t);
    for k in [a1, a2] {
        assert_eq!(ts.drive_link_sharing_default(k).await.unwrap(), Some(true));
    }
    let files = ts
        .agent(a1)
        .await
        .unwrap()
        .list_drive_files()
        .await
        .unwrap();
    assert_eq!(files.len(), 2);
    assert!(files.iter().all(|f| !f.link_shared));
}

#[tokio::test]
async fn default_get_set_roundtrip_and_isolation() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "A").await;
    let b = tenant(&store, "B").await;
    let ka = a.create_agent(def("w")).await.unwrap().key;
    let kb = b.create_agent(def("w")).await.unwrap().key;
    assert_eq!(a.drive_link_sharing_default(ka).await.unwrap(), Some(true));
    assert!(a.set_drive_link_sharing_default(ka, false).await.unwrap());
    assert_eq!(a.drive_link_sharing_default(ka).await.unwrap(), Some(false));
    assert_eq!(b.drive_link_sharing_default(ka).await.unwrap(), None);
    assert!(!b.set_drive_link_sharing_default(ka, true).await.unwrap());
    assert_eq!(a.drive_link_sharing_default(ka).await.unwrap(), Some(false));
    assert_eq!(b.drive_link_sharing_default(kb).await.unwrap(), Some(true));
    let ghost = AgentKey::random();
    assert_eq!(a.drive_link_sharing_default(ghost).await.unwrap(), None);
    assert!(
        !a.set_drive_link_sharing_default(ghost, false)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn file_flag_new_files_off_and_scoped_per_agent() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "A").await;
    let b = tenant(&store, "B").await;
    let x = a
        .agent(a.create_agent(def("x")).await.unwrap().key)
        .await
        .unwrap();
    let y = a
        .agent(a.create_agent(def("y")).await.unwrap().key)
        .await
        .unwrap();
    let z = b
        .agent(b.create_agent(def("x")).await.unwrap().key)
        .await
        .unwrap();
    for ag in [&x, &y, &z] {
        ag.add_drive_file("id", "N", "text/plain", DriveFileSource::Created)
            .await
            .unwrap();
        assert!(!ag.drive_file("id").await.unwrap().unwrap().link_shared);
    }
    assert!(x.set_drive_file_link_shared("id", true).await.unwrap());
    assert!(x.drive_file("id").await.unwrap().unwrap().link_shared);
    assert!(x.list_drive_files().await.unwrap()[0].link_shared);
    assert!(!y.drive_file("id").await.unwrap().unwrap().link_shared);
    assert!(!z.drive_file("id").await.unwrap().unwrap().link_shared);
    assert!(!x.set_drive_file_link_shared("nope", true).await.unwrap());
    assert!(x.set_drive_file_link_shared("id", true).await.unwrap());
    assert!(x.set_drive_file_link_shared("id", false).await.unwrap());
    assert!(!x.drive_file("id").await.unwrap().unwrap().link_shared);
}

#[test]
fn event_kinds_in_all_unique_and_roundtrip() {
    let new = [
        (
            SecurityEventKind::DriveLinkSharingDefaultChanged,
            "drive_link_sharing_default_changed",
        ),
        (
            SecurityEventKind::DriveFileLinkShared,
            "drive_file_link_shared",
        ),
        (
            SecurityEventKind::DriveFileLinkUnshared,
            "drive_file_link_unshared",
        ),
    ];
    // 27 here, plus the three identity events of console-line-login and the
    // eight 2FA events of console-totp-2fa and the four operator events
    // of console-operator-tools, and the three test-session events of
    // staging-e2e-session, and the three GitHub events of
    // github-connector.
    assert_eq!(SecurityEventKind::ALL.len(), 48);
    let names: HashSet<_> = SecurityEventKind::ALL.iter().map(|k| k.as_str()).collect();
    assert_eq!(names.len(), SecurityEventKind::ALL.len());
    for (k, s) in new {
        assert_eq!(k.as_str(), s);
        assert!(SecurityEventKind::ALL.contains(&k));
        assert_eq!(SecurityEventKind::parse(s), Some(k));
    }
}

#[tokio::test]
async fn events_record_actor_tenant_agent_channel_without_excerpt() {
    let store = Store::open_in_memory().await.unwrap();
    let t = TenantId::random();
    let other = TenantId::random();
    let log = store.security_events();

    let off = NewSecurityEvent::drive_link_sharing_default_changed("w", false)
        .tenant(t)
        .actor("admin-1");
    let on = NewSecurityEvent::drive_link_sharing_default_changed("w", true)
        .tenant(t)
        .actor("admin-1");
    log.record(&off, Utc::now()).await.unwrap();
    log.record(&on, Utc::now()).await.unwrap();

    let guest = SkillChangeActor::chat(
        "line:U123",
        None,
        TenantRole::Admin,
        SkillChatSource {
            channel_kind: "line".into(),
            ..SkillChatSource::default()
        },
    );
    let ev = NewSecurityEvent::drive_file_link_sharing(false, "w", "file-9", &guest).tenant(t);
    assert_eq!(ev.kind, SecurityEventKind::DriveFileLinkUnshared);
    log.record(&ev, Utc::now()).await.unwrap();
    let foreign =
        NewSecurityEvent::drive_file_link_sharing(true, "w", "file-x", &guest).tenant(other);
    log.record(&foreign, Utc::now()).await.unwrap();

    let rows = log
        .query(&SecurityEventFilter {
            tenant: Some(t),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    let defaults: Vec<_> = rows
        .iter()
        .filter(|e| e.kind == SecurityEventKind::DriveLinkSharingDefaultChanged)
        .collect();
    assert_eq!(defaults.len(), 2);
    assert!(
        defaults
            .iter()
            .any(|e| e.detail.link_sharing == Some(false))
    );
    assert!(defaults.iter().any(|e| e.detail.link_sharing == Some(true)));
    for d in &defaults {
        assert_eq!(d.subject.as_deref(), Some("w"));
        assert_eq!(d.actor_user_id.as_deref(), Some("admin-1"));
        assert_eq!(d.detail.agent.as_deref(), Some("w"));
        assert!(d.client_ip.is_none());
    }
    let u = rows
        .iter()
        .find(|e| e.kind == SecurityEventKind::DriveFileLinkUnshared)
        .unwrap();
    assert_eq!(u.actor_user_id.as_deref(), Some("line:U123"));
    assert_eq!(u.subject.as_deref(), Some("file-9"));
    assert_eq!(u.detail.agent.as_deref(), Some("w"));
    assert_eq!(u.detail.channel_kind.as_deref(), Some("line"));
    assert!(u.client_ip.is_none());

    let theirs = log
        .query(&SecurityEventFilter {
            tenant: Some(other),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs[0].kind, SecurityEventKind::DriveFileLinkShared);
}
