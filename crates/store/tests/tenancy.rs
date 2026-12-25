//! Multi-tenancy tasks 3.1–3.4: migration, operator store (tenants,
//! invites, events, usage), tenant/agent scoping, members, bot, deletion.

use std::path::Path;
use std::sync::Arc;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantId, TenantRole, TenantStatus};
use agents_store::{
    AgentDefinition, BotStatus, DriveFileSource, MasterKey, MessageRole, NewBot, NewSchedule,
    SecretString, Store, StoreError, TenantEventKind, TenantStore, UsageRecord,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{Duration, Utc};
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("Agent {slug}"),
        model: "claude-test".into(),
        effort: Effort::High,
        network: NetworkMode::Egress,
        instructions: "be nice".into(),
        connectors: vec!["gdrive".into()],
        resources: None,
        disabled: false,
    }
}

fn key(byte: u8) -> MasterKey {
    MasterKey::from_base64(&STANDARD.encode([byte; 32])).unwrap()
}

fn usage(agent: AgentKey, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: None,
        run_id: RunId::new(),
        provider: "bedrock".into(),
        model: "claude-test".into(),
        input_tokens: 10,
        output_tokens: 20,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

fn schedule() -> NewSchedule {
    NewSchedule {
        cron: "* * * * *".into(),
        timezone: "UTC".into(),
        prompt: "p".into(),
        channel_kind: "discord".into(),
        channel_key: "1".into(),
        next_run_at: Utc::now(),
        created_by: "u".into(),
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

// ------------------------------------------------------------- 3.1 schema

#[tokio::test]
async fn migration_applies_on_a_database_created_at_0002() {
    let dir = tempfile::tempdir().unwrap();
    let migrations = dir.path().join("old-migrations");
    std::fs::create_dir(&migrations).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for f in ["0001_initial.sql", "0002_conversations_usage.sql"] {
        std::fs::copy(src.join(f), migrations.join(f)).unwrap();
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
    // Some single-tenant data, as the previous release left it.
    sqlx::query(
        "INSERT INTO channel_bindings VALUES ('discord', '1', 'a', 'u', '2026-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO model_usage (created_at, agent_id, run_id, provider, model, input_tokens,
            output_tokens, cache_creation_tokens, cache_read_tokens, cost_micros)
         VALUES ('2026-01-01T00:00:00Z', 'a', 'r', 'p', 'm', 1, 1, 0, 0, 5)",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let pool = raw(&path).await;
    let applied: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success ORDER BY version")
            .fetch_all(&pool)
            .await
            .unwrap();
    // 0003 and every later migration are applied on top of 0001/0002.
    assert_eq!(applied[..3], [1, 2, 3]);
    assert!(applied.windows(2).all(|w| w[0] < w[1]), "{applied:?}");
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(!tables.iter().any(|t| t == "sessions"), "{tables:?}");
    for t in [
        "tenants",
        "agents",
        "tenant_bots",
        "tenant_events",
        "invites",
    ] {
        assert!(tables.iter().any(|n| n == t), "missing {t}");
    }
    // Old development data is gone; the new schema is usable.
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channel_bindings")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    let t = store.operator().create_tenant("t", "u").await.unwrap();
    store.tenant(t.id).create_agent(def("a")).await.unwrap();
}

// ------------------------------------------------------- 3.2 operator store

#[tokio::test]
async fn create_tenant_makes_creator_owner_and_lists() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let t = op.create_tenant("  Acme  ", "user-1").await.unwrap();
    assert_eq!(t.name, "Acme");
    assert_eq!(t.status, TenantStatus::Active);
    assert!(
        t.billing_account_id.is_some(),
        "the creator's billing account pays"
    );
    assert_eq!(t.cycle_sublimit_micros, None);
    assert_eq!(op.tenant(t.id).await.unwrap(), Some(t.clone()));
    assert_eq!(op.list_tenants().await.unwrap(), std::slice::from_ref(&t));
    let members = store.tenant(t.id).members().await.unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].user_id, "user-1");
    assert_eq!(members[0].role, TenantRole::Owner);
    assert!(matches!(
        op.create_tenant("   ", "u").await,
        Err(StoreError::InvalidArgument(_))
    ));
    assert_eq!(op.tenant(TenantId::random()).await.unwrap(), None);
}

#[tokio::test]
async fn suspend_resume_round_trip_and_events() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let t = op.create_tenant("t", "u").await.unwrap();
    let cursor = op.latest_event_id().await.unwrap();

    assert!(op.suspend(t.id).await.unwrap());
    assert!(!op.suspend(t.id).await.unwrap(), "already suspended");
    assert_eq!(
        op.tenant(t.id).await.unwrap().unwrap().status,
        TenantStatus::Suspended
    );
    assert!(op.resume(t.id).await.unwrap());
    assert!(!op.resume(t.id).await.unwrap(), "already active");
    assert_eq!(
        op.tenant(t.id).await.unwrap().unwrap().status,
        TenantStatus::Active
    );
    assert!(!op.suspend(TenantId::random()).await.unwrap());

    assert!(op.set_monthly_quota(t.id, Some(200_000_000)).await.unwrap());
    assert!(op.set_max_concurrent_runs(t.id, Some(3)).await.unwrap());
    let payer = store.billing().payer(t.id).await.unwrap().unwrap();
    assert_eq!(payer.account.monthly_quota_micros, Some(200_000_000));
    assert_eq!(payer.account.max_concurrent_runs, Some(3));
    assert!(matches!(
        op.set_max_concurrent_runs(t.id, Some(0)).await,
        Err(StoreError::InvalidArgument(_))
    ));
    assert!(op.set_monthly_quota(t.id, None).await.unwrap());
    assert_eq!(
        store
            .billing()
            .payer(t.id)
            .await
            .unwrap()
            .unwrap()
            .account
            .monthly_quota_micros,
        None
    );

    let events = op.events_after(cursor, 100).await.unwrap();
    let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [
            TenantEventKind::Suspended,
            TenantEventKind::Resumed,
            TenantEventKind::QuotaChanged,
            TenantEventKind::ConcurrencyChanged,
            TenantEventKind::QuotaChanged,
        ]
    );
    assert!(events.iter().all(|e| e.tenant_id == t.id));
    assert!(events.windows(2).all(|w| w[0].id < w[1].id));
    // Cursor paging.
    let page = op.events_after(events[1].id, 2).await.unwrap();
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].id, events[2].id);
    let id = op
        .append_event(t.id, TenantEventKind::BotChanged)
        .await
        .unwrap();
    assert_eq!(op.latest_event_id().await.unwrap(), id);
}

#[tokio::test]
async fn invite_is_single_use_and_stored_as_hash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let store = Store::open(&path).await.unwrap();
    let op = store.operator();
    let invite = op.create_invite(None).await.unwrap();
    let code = invite.code.expose().to_owned();
    // base64url without padding of 32 bytes.
    assert_eq!(code.len(), 43);
    assert!(
        code.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    );
    assert!(!format!("{invite:?}").contains(&code));

    let pool = raw(&path).await;
    let dump: Vec<String> = sqlx::query_scalar(
        "SELECT COALESCE(hex(code_hash), '') || created_at || COALESCE(expires_at, '') FROM invites",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(!dump.iter().any(|d| d.contains(&code)));

    let t = op.redeem_invite(&code, "New Co", "user-9").await.unwrap();
    assert_eq!(t.name, "New Co");
    assert_eq!(
        store
            .tenant(t.id)
            .member("user-9")
            .await
            .unwrap()
            .unwrap()
            .role,
        TenantRole::Owner
    );
    let before = op.list_tenants().await.unwrap().len();
    assert!(matches!(
        op.redeem_invite(&code, "Again", "user-10").await,
        Err(StoreError::InvalidInvite)
    ));
    assert!(matches!(
        op.redeem_invite("not-a-code", "X", "user-10").await,
        Err(StoreError::InvalidInvite)
    ));
    assert_eq!(op.list_tenants().await.unwrap().len(), before);
    let invites = op.list_invites().await.unwrap();
    assert_eq!(invites[0].used_by.as_deref(), Some("user-9"));
    assert!(invites[0].used_at.is_some());
}

#[tokio::test]
async fn expired_invite_is_rejected() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let expired = op
        .create_invite(Some(Utc::now() - Duration::seconds(5)))
        .await
        .unwrap();
    assert!(matches!(
        op.redeem_invite(expired.code.expose(), "X", "u").await,
        Err(StoreError::InvalidInvite)
    ));
    assert!(op.list_tenants().await.unwrap().is_empty());
    let valid = op
        .create_invite(Some(Utc::now() + Duration::days(7)))
        .await
        .unwrap();
    op.redeem_invite(valid.code.expose(), "X", "u")
        .await
        .unwrap();
}

#[tokio::test]
async fn concurrent_redemptions_succeed_exactly_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    let code = Arc::new(
        store
            .operator()
            .create_invite(None)
            .await
            .unwrap()
            .code
            .expose()
            .to_owned(),
    );
    let mut tasks = Vec::new();
    for i in 0..8 {
        let op = store.operator();
        let code = code.clone();
        tasks.push(tokio::spawn(async move {
            op.redeem_invite(&code, &format!("T{i}"), &format!("u{i}"))
                .await
        }));
    }
    let mut ok = 0;
    for t in tasks {
        match t.await.unwrap() {
            Ok(_) => ok += 1,
            Err(StoreError::InvalidInvite) => {}
            Err(e) => panic!("unexpected error: {e}"),
        }
    }
    assert_eq!(ok, 1);
    assert_eq!(store.operator().list_tenants().await.unwrap().len(), 1);
}

#[tokio::test]
async fn tenants_of_user_lists_memberships_only() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, b) = two_tenants(&store).await;
    b.add_member("owner-a", TenantRole::Admin).await.unwrap();
    let mine = store.operator().tenants_of_user("owner-a").await.unwrap();
    assert_eq!(mine.len(), 2);
    assert_eq!(mine[0].tenant.id, a.tenant_id());
    assert_eq!(mine[0].role, TenantRole::Owner);
    assert_eq!(mine[1].tenant.id, b.tenant_id());
    assert_eq!(mine[1].role, TenantRole::Admin);
    assert!(
        store
            .operator()
            .tenants_of_user("stranger")
            .await
            .unwrap()
            .is_empty()
    );
}

// ------------------------------------------------- 3.3 tenant/agent stores

#[tokio::test]
async fn same_slug_in_two_tenants_is_invisible_to_each_other() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, b) = two_tenants(&store).await;
    let ra = a.create_agent(def("assistant")).await.unwrap();
    let rb = b.create_agent(def("assistant")).await.unwrap();
    assert_ne!(ra.key, rb.key);
    assert_eq!(a.list_agents().await.unwrap(), std::slice::from_ref(&ra));
    assert_eq!(b.list_agents().await.unwrap(), std::slice::from_ref(&rb));
    let slug = AgentId::new("assistant").unwrap();
    assert_eq!(
        a.agent_record_by_slug(&slug).await.unwrap().unwrap().key,
        ra.key
    );
    assert_eq!(a.agent_record(rb.key).await.unwrap(), None);

    // Per-agent data does not leak.
    let aa = a.agent(ra.key).await.unwrap();
    let ab = b.agent(rb.key).await.unwrap();
    let ca = aa.get_or_create_conversation("discord", "t").await.unwrap();
    aa.append_message(ca.id, MessageRole::User, &json!("secret of A"))
        .await
        .unwrap();
    assert_eq!(ca.tenant_id, a.tenant_id());
    let cb = ab.get_or_create_conversation("discord", "t").await.unwrap();
    assert_ne!(ca.id, cb.id);
    assert!(ab.conversation_messages(ca.id).await.unwrap().is_empty());
    assert!(matches!(
        ab.append_message(ca.id, MessageRole::User, &json!("x"))
            .await,
        Err(StoreError::NotFound(_))
    ));
    assert!(!ab.supersede_conversation(ca.id).await.unwrap());
    assert!(!ab.move_conversation(ca.id, "other").await.unwrap());

    aa.add_drive_file("f1", "F", "text/plain", DriveFileSource::Picked)
        .await
        .unwrap();
    assert!(!ab.contains_drive_file("f1").await.unwrap());
    assert!(ab.list_drive_files().await.unwrap().is_empty());

    // Schedules, bindings and usage are tenant-scoped too.
    let s = a.create_schedule(ra.key, schedule()).await.unwrap();
    assert_eq!(b.schedule(ra.key, s.id).await.unwrap(), None);
    assert!(b.list_schedules(ra.key).await.unwrap().is_empty());
    assert!(!b.delete_schedule(ra.key, s.id).await.unwrap());
    assert_eq!(b.start_run(ra.key, s.id).await.unwrap(), None);
    assert!(matches!(
        b.create_schedule(ra.key, schedule()).await,
        Err(StoreError::NotFound(_))
    ));

    a.bind_channel("discord", "c1", ra.key, "u").await.unwrap();
    assert_eq!(b.channel_binding("discord", "c1").await.unwrap(), None);
    assert!(matches!(
        b.bind_channel("discord", "c1", ra.key, "u").await,
        Err(StoreError::NotFound(_))
    ));
    b.bind_channel("discord", "c1", rb.key, "u").await.unwrap();
    assert_eq!(
        a.channel_binding("discord", "c1")
            .await
            .unwrap()
            .unwrap()
            .agent_key,
        ra.key
    );

    a.record_usage(&usage(ra.key, 100)).await.unwrap();
    b.record_usage(&usage(rb.key, 7)).await.unwrap();
    let (from, to) = (Utc::now() - Duration::hours(1), Utc::now());
    assert_eq!(
        a.usage_summary(None, from, to).await.unwrap().cost_micros,
        100
    );
    assert_eq!(
        b.usage_summary(None, from, to).await.unwrap().cost_micros,
        7
    );
    assert_eq!(
        a.usage_summary(Some(rb.key), from, to).await.unwrap().calls,
        0
    );
    assert_eq!(a.month_usage(Utc::now()).await.unwrap().cost_micros, 100);
}

#[tokio::test]
async fn cross_tenant_agent_key_is_rejected() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, b) = two_tenants(&store).await;
    let rb = b.create_agent(def("x")).await.unwrap();
    assert!(matches!(
        a.agent(rb.key).await,
        Err(StoreError::NotFound(_))
    ));
    assert!(matches!(
        a.agent(AgentKey::random()).await,
        Err(StoreError::NotFound(_))
    ));
    assert!(matches!(
        a.agent_by_slug(&AgentId::new("x").unwrap()).await,
        Err(StoreError::NotFound(_))
    ));
    assert!(a.update_agent(rb.key, def("y")).await.unwrap().is_none());
    assert!(!a.set_agent_disabled(rb.key, true).await.unwrap());
    assert!(!a.delete_agent(rb.key).await.unwrap());
    assert!(b.agent(rb.key).await.is_ok());
}

#[tokio::test]
async fn agent_crud_and_slug_uniqueness() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = two_tenants(&store).await;
    let r = a.create_agent(def("one")).await.unwrap();
    let got = a.agent_record(r.key).await.unwrap().unwrap();
    assert_eq!(got.definition, def("one"));
    assert!(matches!(
        a.create_agent(def("one")).await,
        Err(StoreError::SlugTaken(s)) if s.as_str() == "one"
    ));
    let two = a.create_agent(def("two")).await.unwrap();
    assert!(matches!(
        a.update_agent(two.key, def("one")).await,
        Err(StoreError::SlugTaken(_))
    ));
    let mut changed = def("uno");
    changed.resources = Some(agents_core::ResourceLimits {
        cpus: 2.0,
        memory_mb: 512,
        pids: 64,
    });
    changed.disabled = true;
    let updated = a
        .update_agent(r.key, changed.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.definition, changed);
    assert_eq!(updated.key, r.key);
    assert!(a.set_agent_disabled(r.key, false).await.unwrap());
    assert!(
        !a.agent_record(r.key)
            .await
            .unwrap()
            .unwrap()
            .definition
            .disabled
    );
    let slugs: Vec<_> = a
        .list_agents()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.definition.slug.to_string())
        .collect();
    assert_eq!(slugs, ["two", "uno"]);
    // Unknown tenant: writes fail, reads are empty.
    let ghost = store.tenant(TenantId::random());
    assert!(ghost.list_agents().await.unwrap().is_empty());
    assert!(matches!(
        ghost.create_agent(def("x")).await,
        Err(StoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn tenant_must_keep_an_owner() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = two_tenants(&store).await;
    assert!(matches!(
        a.remove_member("owner-a").await,
        Err(StoreError::LastOwner)
    ));
    assert!(matches!(
        a.set_member_role("owner-a", TenantRole::Admin).await,
        Err(StoreError::LastOwner)
    ));
    assert_eq!(
        a.member("owner-a").await.unwrap().unwrap().role,
        TenantRole::Owner
    );
    a.add_member("admin-1", TenantRole::Admin).await.unwrap();
    assert!(matches!(
        a.add_member("admin-1", TenantRole::Owner).await,
        Err(StoreError::Conflict(_))
    ));
    // Transfer ownership, then the old owner may step down.
    assert!(
        a.set_member_role("admin-1", TenantRole::Owner)
            .await
            .unwrap()
    );
    // billing-accounts: the payer steps down only after another owner
    // takes over paying.
    assert!(matches!(
        a.set_member_role("owner-a", TenantRole::Admin).await,
        Err(StoreError::PayingMember)
    ));
    store
        .billing()
        .take_over_payment(
            a.info().await.unwrap().unwrap().id,
            &agents_store::PersonId::from_stored("admin-1"),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(
        a.set_member_role("owner-a", TenantRole::Admin)
            .await
            .unwrap()
    );
    assert!(a.remove_member("owner-a").await.unwrap());
    assert!(!a.remove_member("owner-a").await.unwrap());
    assert!(
        !a.set_member_role("nobody", TenantRole::Admin)
            .await
            .unwrap()
    );
    assert_eq!(a.members().await.unwrap().len(), 1);
}

#[tokio::test]
async fn bot_registration_is_encrypted_masked_and_unique() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let store = Store::open(&path).await.unwrap();
    let (a, b) = two_tenants(&store).await;
    let k = key(1);
    const TOKEN: &str = "MTA5ODc2NTQzMjEw.GaBcDe.super-secret-bot-token-XyZ9";
    let bot = NewBot {
        application_id: "app-1".into(),
        bot_user_id: "bot-1".into(),
        bot_name: "Helper".into(),
        token: SecretString::new(TOKEN),
    };
    let info = a.set_bot(&k, &bot).await.unwrap();
    assert_eq!(info.masked_token, "••••••••XyZ9");
    assert!(!format!("{info:?}").contains(TOKEN));
    assert_eq!(a.bot().await.unwrap(), Some(info.clone()));
    assert_eq!(a.bot_token(&k).await.unwrap().unwrap().expose(), TOKEN);
    assert!(matches!(
        a.bot_token(&key(2)).await,
        Err(StoreError::Crypto(_))
    ));

    let pool = raw(&path).await;
    let blob: Vec<u8> = sqlx::query_scalar("SELECT encrypted_token FROM tenant_bots")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!blob.windows(TOKEN.len()).any(|w| w == TOKEN.as_bytes()));

    // The same bot in another tenant: rejected without naming the tenant.
    let err = b.set_bot(&k, &bot).await.unwrap_err();
    assert!(matches!(err, StoreError::BotAlreadyRegistered));
    assert!(!err.to_string().contains(&a.tenant_id().to_string()));
    assert_eq!(b.bot().await.unwrap(), None);
    // A ciphertext copied to another tenant does not decrypt.
    sqlx::query(
        "INSERT INTO tenant_bots SELECT ?, application_id, 'bot-copy', bot_name,
            encrypted_token, token_last4, status, updated_at FROM tenant_bots",
    )
    .bind(b.tenant_id().to_string())
    .execute(&pool)
    .await
    .unwrap();
    assert!(matches!(b.bot_token(&k).await, Err(StoreError::Crypto(_))));
    assert!(b.remove_bot().await.unwrap());

    // Re-registering the same bot in its own tenant is fine.
    a.set_bot(&k, &bot).await.unwrap();
    assert!(a.set_bot_status(BotStatus::Invalid).await.unwrap());
    assert_eq!(a.bot().await.unwrap().unwrap().status, BotStatus::Invalid);
    assert!(a.remove_bot().await.unwrap());
    assert_eq!(a.bot().await.unwrap(), None);
    assert!(!a.set_bot_status(BotStatus::Active).await.unwrap());
    // After removal another tenant may register it.
    b.set_bot(&k, &bot).await.unwrap();
}

#[tokio::test]
async fn guilds_and_admin_roles_are_per_tenant() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, b) = two_tenants(&store).await;
    assert!(a.allow_guild("g1").await.unwrap());
    assert!(!a.allow_guild("g1").await.unwrap());
    assert!(a.is_guild_allowed("g1").await.unwrap());
    assert!(!b.is_guild_allowed("g1").await.unwrap());
    assert!(a.add_admin_role("g1", "r1").await.unwrap());
    assert!(!a.add_admin_role("g1", "r1").await.unwrap());
    assert!(b.admin_roles().await.unwrap().is_empty());
    assert_eq!(a.admin_roles().await.unwrap().len(), 1);
    assert!(a.disallow_guild("g1").await.unwrap());
    assert!(a.guilds().await.unwrap().is_empty());
    assert!(a.admin_roles().await.unwrap().is_empty());
    assert!(!a.remove_admin_role("g1", "r1").await.unwrap());
}

#[tokio::test]
async fn bindings_report_previous_agent() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = two_tenants(&store).await;
    let x = a.create_agent(def("x")).await.unwrap();
    let y = a.create_agent(def("y")).await.unwrap();
    assert_eq!(
        a.bind_channel("discord", "1", x.key, "u").await.unwrap(),
        None
    );
    let prev = a
        .bind_channel("discord", "1", y.key, "u2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prev.key, x.key);
    assert_eq!(prev.slug.as_str(), "x");
    let b = a.channel_binding("discord", "1").await.unwrap().unwrap();
    assert_eq!(b.agent_slug.as_str(), "y");
    assert_eq!(b.bound_by, "u2");
    assert_eq!(a.list_channel_bindings(y.key).await.unwrap().len(), 1);
    assert_eq!(
        a.unbind_channel("discord", "1").await.unwrap().unwrap().key,
        y.key
    );
    assert_eq!(a.unbind_channel("discord", "1").await.unwrap(), None);
}

// ------------------------------------------------------------ 3.4 deletion

#[tokio::test]
async fn deleting_an_agent_keeps_usage() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, _) = two_tenants(&store).await;
    let r = a.create_agent(def("gone")).await.unwrap();
    let keep = a.create_agent(def("keep")).await.unwrap();
    let ag = a.agent(r.key).await.unwrap();
    let c = ag.get_or_create_conversation("discord", "t").await.unwrap();
    ag.append_message(c.id, MessageRole::User, &json!("hi"))
        .await
        .unwrap();
    ag.save_drive_credential(&key(1), &SecretString::new("rt"), &[])
        .await
        .unwrap();
    ag.add_drive_file("f", "F", "text/plain", DriveFileSource::Picked)
        .await
        .unwrap();
    let s = a.create_schedule(r.key, schedule()).await.unwrap();
    a.start_run(r.key, s.id).await.unwrap().unwrap();
    a.bind_channel("discord", "1", r.key, "u").await.unwrap();
    a.record_usage(&usage(r.key, 42)).await.unwrap();
    a.record_usage(&usage(keep.key, 1)).await.unwrap();

    assert!(a.delete_agent(r.key).await.unwrap());
    assert!(!a.delete_agent(r.key).await.unwrap());
    assert!(matches!(a.agent(r.key).await, Err(StoreError::NotFound(_))));
    assert_eq!(a.channel_binding("discord", "1").await.unwrap(), None);
    assert!(a.list_schedules(r.key).await.unwrap().is_empty());
    // Owned data is gone; the slug is free again.
    let again = a.create_agent(def("gone")).await.unwrap();
    let ag2 = a.agent(again.key).await.unwrap();
    assert!(ag2.list_drive_files().await.unwrap().is_empty());

    let (from, to) = (Utc::now() - Duration::hours(1), Utc::now());
    let by_agent = store
        .operator()
        .usage_by_agent(a.tenant_id(), from, to)
        .await
        .unwrap();
    assert!(
        by_agent
            .iter()
            .any(|u| u.agent_key == r.key && u.summary.cost_micros == 42)
    );
    assert_eq!(
        a.usage_summary(Some(r.key), from, to)
            .await
            .unwrap()
            .cost_micros,
        42
    );
}

#[tokio::test]
async fn deleting_a_tenant_removes_everything_but_usage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let store = Store::open(&path).await.unwrap();
    let (a, b) = two_tenants(&store).await;
    let ra = a.create_agent(def("assistant")).await.unwrap();
    let rb = b.create_agent(def("assistant")).await.unwrap();
    for (t, r) in [(&a, &ra), (&b, &rb)] {
        let ag = t.agent(r.key).await.unwrap();
        let c = ag.get_or_create_conversation("discord", "t").await.unwrap();
        ag.append_message(c.id, MessageRole::User, &json!("private"))
            .await
            .unwrap();
        ag.add_drive_file("f", "F", "text/plain", DriveFileSource::Created)
            .await
            .unwrap();
        ag.save_drive_credential(&key(1), &SecretString::new("rt"), &[])
            .await
            .unwrap();
        let s = t.create_schedule(r.key, schedule()).await.unwrap();
        t.start_run(r.key, s.id).await.unwrap();
        t.bind_channel("discord", "1", r.key, "u").await.unwrap();
        t.allow_guild("g").await.unwrap();
        t.add_admin_role("g", "r").await.unwrap();
        t.set_bot(
            &key(1),
            &NewBot {
                application_id: "app".into(),
                bot_user_id: format!("bot-{}", t.tenant_id()),
                bot_name: "n".into(),
                token: SecretString::new("token-token-token"),
            },
        )
        .await
        .unwrap();
        t.record_usage(&usage(r.key, 11)).await.unwrap();
    }
    let tid = a.tenant_id();
    let cursor = store.operator().latest_event_id().await.unwrap();
    let deleted = a.delete_tenant().await.unwrap();
    assert_eq!(deleted.tenant_id, tid);
    assert_eq!(deleted.agent_keys, [ra.key]);
    assert!(matches!(
        store.tenant(tid).delete_tenant().await,
        Err(StoreError::NotFound(_))
    ));
    let events = store.operator().events_after(cursor, 10).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, TenantEventKind::Deleted);
    assert_eq!(events[0].tenant_id, tid);

    // No row of the deleted tenant remains anywhere except model_usage.
    let pool = raw(&path).await;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT m.name FROM sqlite_master m WHERE m.type = 'table'
         AND EXISTS (SELECT 1 FROM pragma_table_info(m.name) WHERE name = 'tenant_id')",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    for t in &tables {
        if t == "model_usage" || t == "tenant_events" || t == "invites" {
            continue;
        }
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {t} WHERE tenant_id = ?"
        )))
        .bind(tid.to_string())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(n, 0, "{t} still has rows of the deleted tenant");
    }
    let tenant_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tenants WHERE id = ?")
        .bind(tid.to_string())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(tenant_rows, 0);
    let messages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(messages, 1, "only tenant B's message remains");

    // The operator still sees the deleted tenant's usage.
    let (from, to) = (Utc::now() - Duration::hours(1), Utc::now());
    let op = store.operator();
    assert_eq!(
        op.usage_summary(tid, None, from, to)
            .await
            .unwrap()
            .cost_micros,
        11
    );
    assert_eq!(
        op.usage_summary(tid, Some(ra.key), from, to)
            .await
            .unwrap()
            .calls,
        1
    );
    let per_tenant = op.usage_by_tenant(from, to).await.unwrap();
    assert!(per_tenant.iter().any(|(t, _)| *t == tid));
    assert!(per_tenant.iter().any(|(t, _)| *t == b.tenant_id()));

    // Tenant B is untouched.
    assert_eq!(b.list_agents().await.unwrap().len(), 1);
    assert!(b.bot().await.unwrap().is_some());
    assert!(b.channel_binding("discord", "1").await.unwrap().is_some());
}

#[tokio::test]
async fn register_config_agents_is_idempotent() {
    let store = Store::open_in_memory().await.unwrap();
    let mut spec = agents_core::testing::agent_spec("cfg");
    agents_store::testing::register_test_agents(&store, std::slice::from_ref(&spec))
        .await
        .unwrap();
    spec.name = "Renamed".into();
    agents_store::testing::register_test_agents(&store, std::slice::from_ref(&spec))
        .await
        .unwrap();
    let t = store.tenant(spec.tenant_id);
    let agents = t.list_agents().await.unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].key, spec.key);
    assert_eq!(agents[0].definition.name, "Renamed");
    assert_eq!(
        agents[0].to_spec(spec.workspace_dir.clone(), Default::default()),
        spec
    );
}

// ------------------------------------------- D13 usage slug snapshot

#[tokio::test]
async fn usage_keeps_the_slug_recorded_at_call_time() {
    let store = Store::open_in_memory().await.unwrap();
    let (a, b) = two_tenants(&store).await;
    let r = a.create_agent(def("writer")).await.unwrap();
    let same_slug_b = b.create_agent(def("writer")).await.unwrap();
    a.record_usage(&usage(r.key, 5)).await.unwrap();
    b.record_usage(&usage(same_slug_b.key, 9)).await.unwrap();

    // Renamed: the newest snapshot names the agent.
    a.update_agent(r.key, def("editor")).await.unwrap().unwrap();
    a.record_usage(&usage(r.key, 7)).await.unwrap();
    let from = Utc::now() - Duration::hours(1);
    let rows = a.usage_by_agent(from, Utc::now()).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].agent_key, r.key);
    assert_eq!(rows[0].agent_slug.as_ref().unwrap().as_str(), "editor");
    assert_eq!(rows[0].summary.cost_micros, 12);

    // Deleted: the recorded slug is still there; calls recorded after the
    // deletion have no snapshot but do not erase the earlier one.
    assert!(a.delete_agent(r.key).await.unwrap());
    a.record_usage(&usage(r.key, 1)).await.unwrap();
    let rows = store
        .operator()
        .usage_by_agent(a.tenant_id(), from, Utc::now())
        .await
        .unwrap();
    assert_eq!(rows[0].agent_slug.as_ref().unwrap().as_str(), "editor");
    assert_eq!(rows[0].summary.cost_micros, 13);

    // The other tenant's same-slug agent is separate.
    let rows_b = b.usage_by_agent(from, Utc::now()).await.unwrap();
    assert_eq!(rows_b.len(), 1);
    assert_eq!(rows_b[0].agent_key, same_slug_b.key);
    assert_eq!(rows_b[0].agent_slug.as_ref().unwrap().as_str(), "writer");
    assert_eq!(rows_b[0].summary.cost_micros, 9);
}
