//! Acceptance (multi-tenancy wave 1, store track): operator store, invites,
//! members, bot registration secrecy, deletion and usage retention.

use std::path::Path;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantId, TenantRole, TenantStatus};
use agents_store::{
    AgentDefinition, BotStatus, DriveFileSource, MasterKey, MessageRole, NewBot, NewSchedule,
    SecretString, Store, StoreError, TenantStore, UsageRecord,
};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chrono::{Duration, Utc};
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

const BOT_TOKEN_A: &str = "MTIzNDU2Nzg5.TOKEN-A.abcdefghijklmnopqrstuvwxyz0123";
const BOT_TOKEN_B: &str = "OTg3NjU0MzIx.TOKEN-B.zyxwvutsrqponmlkjihgfedcba9876";

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.into(),
        model: "claude-test".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

fn master(byte: u8) -> MasterKey {
    MasterKey::from_base64(&STANDARD.encode([byte; 32])).unwrap()
}

fn bot(user_id: &str, token: &str) -> NewBot {
    NewBot {
        application_id: format!("app-{user_id}"),
        bot_user_id: user_id.into(),
        bot_name: format!("bot-{user_id}"),
        token: SecretString::new(token),
    }
}

fn usage(agent: AgentKey, conv: Option<agents_store::ConversationId>, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: conv,
        run_id: RunId::new(),
        provider: "bedrock".into(),
        model: "claude-test".into(),
        input_tokens: 10,
        output_tokens: 20,
        cache_creation_tokens: 1,
        cache_read_tokens: 2,
        cost_micros: cost,
    }
}

async fn file_store(dir: &Path) -> (Store, SqlitePool) {
    let path = dir.join("agents.db");
    let store = Store::open(&path).await.unwrap();
    let raw = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    (store, raw)
}

fn range() -> (chrono::DateTime<Utc>, chrono::DateTime<Utc>) {
    (
        Utc::now() - Duration::hours(1),
        Utc::now() + Duration::hours(1),
    )
}

// ===================================================================== invites

#[tokio::test]
async fn invite_code_is_url_safe_base64_of_32_bytes_and_unique() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let a = op.create_invite(None).await.unwrap();
    let b = op.create_invite(None).await.unwrap();
    let ca = a.code.expose().to_owned();
    assert_eq!(ca.len(), 43, "{} chars", ca.len());
    assert!(!ca.contains('='));
    assert_eq!(URL_SAFE_NO_PAD.decode(&ca).unwrap().len(), 32);
    assert_ne!(ca, b.code.expose());
    // Debug output of the created invite must not reveal the code.
    assert!(!format!("{a:?}").contains(&ca));
}

#[tokio::test]
async fn invite_is_stored_only_as_hash() {
    let dir = tempfile::tempdir().unwrap();
    let (store, raw) = file_store(dir.path()).await;
    let inv = store.operator().create_invite(None).await.unwrap();
    let code = inv.code.expose().to_owned();
    let rows: Vec<(Vec<u8>,)> = sqlx::query_as("SELECT code_hash FROM invites")
        .fetch_all(&raw)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_ne!(rows[0].0, code.as_bytes());
    // The stored value is exactly the SHA-256 of the code.
    use sha2::Digest as _;
    assert_eq!(rows[0].0, sha2::Sha256::digest(code.as_bytes()).to_vec());
    let dump: Vec<String> = sqlx::query_scalar(
        "SELECT hex(code_hash) || '|' || created_at || '|' || COALESCE(expires_at, '') FROM invites",
    )
    .fetch_all(&raw)
    .await
    .unwrap();
    assert!(!dump.iter().any(|d| d.contains(&code)));
    // Listing exposes no code.
    let listed = store.operator().list_invites().await.unwrap();
    assert!(!format!("{listed:?}").contains(&code));
}

#[tokio::test]
async fn invite_redeem_creates_owner_tenant_and_is_single_use() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let inv = op.create_invite(None).await.unwrap();
    let t = op
        .redeem_invite(inv.code.expose(), "Acme", "alice")
        .await
        .unwrap();
    assert_eq!(t.name, "Acme");
    assert_eq!(t.status, TenantStatus::Active);
    let members = store.tenant(t.id).members().await.unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].user_id, "alice");
    assert_eq!(members[0].role, TenantRole::Owner);

    let again = op.redeem_invite(inv.code.expose(), "Other", "bob").await;
    assert!(matches!(again, Err(StoreError::InvalidInvite)), "{again:?}");
    // The rejection says nothing about the tenant that used it.
    let msg = again.unwrap_err().to_string();
    assert!(!msg.contains("Acme") && !msg.contains("alice"), "{msg}");
    assert_eq!(op.list_tenants().await.unwrap().len(), 1);
    assert!(op.tenants_of_user("bob").await.unwrap().is_empty());
    let listed = op.list_invites().await.unwrap();
    assert!(listed[0].used_at.is_some());
}

#[tokio::test]
async fn unknown_and_expired_invites_are_rejected_without_creating_a_tenant() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let bogus = URL_SAFE_NO_PAD.encode([0u8; 32]);
    assert!(matches!(
        op.redeem_invite(&bogus, "x", "u").await,
        Err(StoreError::InvalidInvite)
    ));
    let expired = op
        .create_invite(Some(Utc::now() - Duration::minutes(5)))
        .await
        .unwrap();
    assert!(matches!(
        op.redeem_invite(expired.code.expose(), "x", "u").await,
        Err(StoreError::InvalidInvite)
    ));
    let valid = op
        .create_invite(Some(Utc::now() + Duration::days(1)))
        .await
        .unwrap();
    assert!(op.list_tenants().await.unwrap().is_empty());
    op.redeem_invite(valid.code.expose(), "ok", "u")
        .await
        .unwrap();
    assert_eq!(op.list_tenants().await.unwrap().len(), 1);
}

#[tokio::test]
async fn invalid_tenant_name_does_not_consume_the_invite() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let inv = op.create_invite(None).await.unwrap();
    assert!(
        op.redeem_invite(inv.code.expose(), "   ", "u")
            .await
            .is_err()
    );
    assert!(op.list_tenants().await.unwrap().is_empty());
    op.redeem_invite(inv.code.expose(), "Real", "u")
        .await
        .unwrap();
}

#[tokio::test]
async fn concurrent_redemptions_from_separate_handles_succeed_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let s1 = Store::open(&path).await.unwrap();
    let s2 = Store::open(&path).await.unwrap();
    let code = s1
        .operator()
        .create_invite(None)
        .await
        .unwrap()
        .code
        .expose()
        .to_owned();
    let mut handles = Vec::new();
    for i in 0..16 {
        let store = if i % 2 == 0 { s1.clone() } else { s2.clone() };
        let code = code.clone();
        handles.push(tokio::spawn(async move {
            store
                .operator()
                .redeem_invite(&code, &format!("t{i}"), &format!("u{i}"))
                .await
        }));
    }
    let mut ok = 0;
    for h in handles {
        match h.await.unwrap() {
            Ok(_) => ok += 1,
            Err(StoreError::InvalidInvite) => {}
            Err(e) => panic!("unexpected error: {e:?}"),
        }
    }
    assert_eq!(ok, 1);
    assert_eq!(s1.operator().list_tenants().await.unwrap().len(), 1);
}

// ===================================================================== operator

#[tokio::test]
async fn create_tenant_lists_and_login_lookup() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let t1 = op.create_tenant("One", "alice").await.unwrap();
    let t2 = op.create_tenant("Two", "bob").await.unwrap();
    store
        .tenant(t2.id)
        .add_member("alice", TenantRole::Admin)
        .await
        .unwrap();
    assert_eq!(op.tenant(t1.id).await.unwrap().unwrap().name, "One");
    assert!(op.tenant(TenantId::random()).await.unwrap().is_none());
    let ids: Vec<_> = op
        .list_tenants()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert!(ids.contains(&t1.id) && ids.contains(&t2.id));
    let mut mine: Vec<_> = op
        .tenants_of_user("alice")
        .await
        .unwrap()
        .into_iter()
        .map(|m| (m.tenant.id, m.role))
        .collect();
    mine.sort_by_key(|(id, _)| *id);
    let mut expected = vec![(t1.id, TenantRole::Owner), (t2.id, TenantRole::Admin)];
    expected.sort_by_key(|(id, _)| *id);
    assert_eq!(mine, expected);
    assert_eq!(op.tenants_of_user("bob").await.unwrap().len(), 1);
    assert!(op.tenants_of_user("nobody").await.unwrap().is_empty());
}

#[tokio::test]
async fn suspend_resume_round_trip_keeps_data_and_writes_events() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let t = op.create_tenant("T", "o").await.unwrap();
    let ts = store.tenant(t.id);
    let k = ts.create_agent(def("a")).await.unwrap().key;
    let cursor = op.latest_event_id().await.unwrap();

    assert!(op.suspend(t.id).await.unwrap());
    assert_eq!(
        op.tenant(t.id).await.unwrap().unwrap().status,
        TenantStatus::Suspended
    );
    let m = op.tenants_of_user("o").await.unwrap();
    assert_eq!(m[0].tenant.status, TenantStatus::Suspended);
    assert!(ts.agent_record(k).await.unwrap().is_some());

    assert!(op.resume(t.id).await.unwrap());
    assert_eq!(
        op.tenant(t.id).await.unwrap().unwrap().status,
        TenantStatus::Active
    );
    assert!(ts.agent_record(k).await.unwrap().is_some());

    let events = op.events_after(cursor, 100).await.unwrap();
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(events.iter().all(|e| e.tenant_id == t.id));
    assert!(events[0].id < events[1].id);
    // Unknown tenants are reported, not silently created.
    assert!(!op.suspend(TenantId::random()).await.unwrap());
    assert!(!op.resume(TenantId::random()).await.unwrap());
}

#[tokio::test]
async fn event_cursor_and_limit() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let start = op.latest_event_id().await.unwrap();
    let t = op.create_tenant("T", "o").await.unwrap();
    op.suspend(t.id).await.unwrap();
    op.resume(t.id).await.unwrap();
    let all = op.events_after(start, 100).await.unwrap();
    assert!(all.len() >= 3);
    let first_two = op.events_after(start, 2).await.unwrap();
    assert_eq!(first_two.len(), 2);
    let rest = op.events_after(first_two[1].id, 100).await.unwrap();
    assert_eq!(rest.len(), all.len() - 2);
    assert_eq!(op.latest_event_id().await.unwrap(), all.last().unwrap().id);
    assert!(
        op.events_after(op.latest_event_id().await.unwrap(), 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn quota_and_concurrency_settings_round_trip() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let t = op.create_tenant("T", "o").await.unwrap();
    // billing-accounts: the settings live on the paying account.
    let account = || async { store.billing().payer(t.id).await.unwrap().unwrap().account };
    let fresh = account().await;
    assert_eq!(fresh.monthly_quota_micros, None);
    assert_eq!(fresh.max_concurrent_runs, None);

    assert!(op.set_monthly_quota(t.id, Some(5_000_000)).await.unwrap());
    assert!(op.set_max_concurrent_runs(t.id, Some(3)).await.unwrap());
    let got = account().await;
    assert_eq!(got.monthly_quota_micros, Some(5_000_000));
    assert_eq!(got.max_concurrent_runs, Some(3));

    assert!(op.set_monthly_quota(t.id, None).await.unwrap());
    assert!(op.set_max_concurrent_runs(t.id, None).await.unwrap());
    let got = account().await;
    assert_eq!(got.monthly_quota_micros, None);
    assert_eq!(got.max_concurrent_runs, None);

    assert!(op.set_max_concurrent_runs(t.id, Some(0)).await.is_err());
    assert!(
        !op.set_monthly_quota(TenantId::random(), Some(1))
            .await
            .unwrap()
    );
}

// ===================================================================== members

#[tokio::test]
async fn sole_owner_cannot_leave_or_be_demoted() {
    let store = Store::open_in_memory().await.unwrap();
    let t = store.operator().create_tenant("T", "owner").await.unwrap();
    let ts = store.tenant(t.id);
    ts.add_member("admin", TenantRole::Admin).await.unwrap();
    assert!(matches!(
        ts.remove_member("owner").await,
        Err(StoreError::LastOwner)
    ));
    assert!(matches!(
        ts.set_member_role("owner", TenantRole::Admin).await,
        Err(StoreError::LastOwner)
    ));
    assert_eq!(
        ts.member("owner").await.unwrap().unwrap().role,
        TenantRole::Owner
    );
    // Admins can always be removed.
    assert!(ts.remove_member("admin").await.unwrap());
    // Transfer: promote, then the old owner may step down.
    ts.add_member("next", TenantRole::Admin).await.unwrap();
    assert!(ts.set_member_role("next", TenantRole::Owner).await.unwrap());
    // billing-accounts: the payer steps down only after another owner
    // takes over paying.
    assert!(matches!(
        ts.set_member_role("owner", TenantRole::Admin).await,
        Err(StoreError::PayingMember)
    ));
    store
        .billing()
        .take_over_payment(t.id, &agents_store::PersonId::from_stored("next"))
        .await
        .unwrap()
        .unwrap();
    assert!(
        ts.set_member_role("owner", TenantRole::Admin)
            .await
            .unwrap()
    );
    assert!(matches!(
        ts.remove_member("next").await,
        Err(StoreError::LastOwner)
    ));
    let dup = ts.add_member("next", TenantRole::Admin).await;
    assert!(dup.is_err());
}

#[tokio::test]
async fn concurrent_owner_removals_keep_at_least_one_owner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let s1 = Store::open(&path).await.unwrap();
    let s2 = Store::open(&path).await.unwrap();
    for _ in 0..5 {
        let t = s1.operator().create_tenant("T", "o1").await.unwrap();
        s1.tenant(t.id)
            .add_member("o2", TenantRole::Owner)
            .await
            .unwrap();
        let (t1, t2) = (s1.tenant(t.id), s2.tenant(t.id));
        let h1 = tokio::spawn(async move { t1.remove_member("o2").await });
        let h2 = tokio::spawn(async move { t2.set_member_role("o1", TenantRole::Admin).await });
        let _ = h1.await.unwrap();
        let _ = h2.await.unwrap();
        let owners = s1
            .tenant(t.id)
            .members()
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.role == TenantRole::Owner)
            .count();
        assert!(owners >= 1, "tenant left without owner");
    }
}

// ===================================================================== bot

#[tokio::test]
async fn bot_token_is_encrypted_and_only_masked_in_info() {
    let dir = tempfile::tempdir().unwrap();
    let (store, raw) = file_store(dir.path()).await;
    let key = master(1);
    let t = store.operator().create_tenant("T", "o").await.unwrap();
    let ts = store.tenant(t.id);
    let new = bot("111", BOT_TOKEN_A);
    assert!(!format!("{new:?}").contains(BOT_TOKEN_A));
    let info = ts.set_bot(&key, &new).await.unwrap();
    assert!(!info.masked_token.contains(BOT_TOKEN_A));
    assert!(!format!("{info:?}").contains(BOT_TOKEN_A));
    let read = ts.bot().await.unwrap().unwrap();
    assert_eq!(read.bot_user_id, "111");
    assert_eq!(read.status, BotStatus::Active);
    assert!(!format!("{read:?}").contains(BOT_TOKEN_A));
    // The masked form reveals at most a short suffix.
    let visible: String = read
        .masked_token
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    assert!(visible.len() <= 4, "{}", read.masked_token);

    // Raw storage holds no plaintext (and no long substring of it).
    let blob: Vec<u8> = sqlx::query_scalar("SELECT encrypted_token FROM tenant_bots")
        .fetch_one(&raw)
        .await
        .unwrap();
    let hay = String::from_utf8_lossy(&blob);
    assert!(!hay.contains(BOT_TOKEN_A));
    assert!(!hay.contains("TOKEN-A"));
    let all_text: Vec<String> = sqlx::query_scalar(
        "SELECT application_id || bot_user_id || bot_name || token_last4 || status FROM tenant_bots",
    )
    .fetch_all(&raw)
    .await
    .unwrap();
    assert!(!all_text[0].contains("TOKEN-A"));

    // Only the platform API decrypts.
    assert_eq!(
        ts.bot_token(&key).await.unwrap().unwrap().expose(),
        BOT_TOKEN_A
    );
    // A wrong master key fails instead of yielding garbage.
    assert!(ts.bot_token(&master(2)).await.is_err());
}

#[tokio::test]
async fn ciphertext_copied_to_another_tenant_does_not_decrypt() {
    let dir = tempfile::tempdir().unwrap();
    let (store, raw) = file_store(dir.path()).await;
    let key = master(1);
    let op = store.operator();
    let a = store.tenant(op.create_tenant("A", "oa").await.unwrap().id);
    let b = store.tenant(op.create_tenant("B", "ob").await.unwrap().id);
    a.set_bot(&key, &bot("111", BOT_TOKEN_A)).await.unwrap();
    b.set_bot(&key, &bot("222", BOT_TOKEN_B)).await.unwrap();
    sqlx::query(
        "UPDATE tenant_bots SET encrypted_token =
            (SELECT encrypted_token FROM tenant_bots WHERE tenant_id = ?) WHERE tenant_id = ?",
    )
    .bind(a.tenant_id().to_string())
    .bind(b.tenant_id().to_string())
    .execute(&raw)
    .await
    .unwrap();
    match b.bot_token(&key).await {
        Err(_) => {}
        Ok(Some(t)) => assert_ne!(t.expose(), BOT_TOKEN_A, "foreign ciphertext decrypted"),
        Ok(None) => panic!("bot vanished"),
    }
}

#[tokio::test]
async fn bot_user_id_is_unique_across_tenants_without_leaking_owner() {
    let store = Store::open_in_memory().await.unwrap();
    let key = master(1);
    let op = store.operator();
    let ta = op.create_tenant("Secret Tenant Name", "oa").await.unwrap();
    let a = store.tenant(ta.id);
    let b = store.tenant(op.create_tenant("B", "ob").await.unwrap().id);
    a.set_bot(&key, &bot("111", BOT_TOKEN_A)).await.unwrap();
    b.set_bot(&key, &bot("222", BOT_TOKEN_B)).await.unwrap();

    // B tries to replace its bot with A's bot.
    let res = b.set_bot(&key, &bot("111", BOT_TOKEN_A)).await;
    let err = res.unwrap_err();
    assert!(matches!(err, StoreError::BotAlreadyRegistered), "{err:?}");
    let msg = format!("{err} {err:?}");
    assert!(!msg.contains(&ta.id.to_string()), "{msg}");
    assert!(!msg.contains("Secret Tenant Name"), "{msg}");
    assert!(!msg.contains(BOT_TOKEN_A));

    // B's previous registration and A's are unchanged.
    assert_eq!(b.bot().await.unwrap().unwrap().bot_user_id, "222");
    assert_eq!(
        b.bot_token(&key).await.unwrap().unwrap().expose(),
        BOT_TOKEN_B
    );
    assert_eq!(
        a.bot_token(&key).await.unwrap().unwrap().expose(),
        BOT_TOKEN_A
    );

    // A replacing its own bot with the same bot user id (new token) works.
    a.set_bot(&key, &bot("111", "new-token-for-the-same-bot-0000"))
        .await
        .unwrap();
    // Once A removes its bot, B may register it.
    assert!(a.remove_bot().await.unwrap());
    assert!(a.bot().await.unwrap().is_none());
    assert!(a.bot_token(&key).await.unwrap().is_none());
    b.set_bot(&key, &bot("111", BOT_TOKEN_A)).await.unwrap();
}

#[tokio::test]
async fn bot_status_round_trip_and_reregistration_reactivates() {
    let store = Store::open_in_memory().await.unwrap();
    let key = master(1);
    let ts = store.tenant(store.operator().create_tenant("T", "o").await.unwrap().id);
    assert!(!ts.set_bot_status(BotStatus::Invalid).await.unwrap());
    ts.set_bot(&key, &bot("111", BOT_TOKEN_A)).await.unwrap();
    assert!(ts.set_bot_status(BotStatus::Invalid).await.unwrap());
    assert_eq!(ts.bot().await.unwrap().unwrap().status, BotStatus::Invalid);
    ts.set_bot(&key, &bot("111", BOT_TOKEN_B)).await.unwrap();
    assert_eq!(ts.bot().await.unwrap().unwrap().status, BotStatus::Active);
}

#[tokio::test]
async fn set_bot_on_unknown_tenant_fails() {
    let store = Store::open_in_memory().await.unwrap();
    let ghost = store.tenant(TenantId::random());
    assert!(
        ghost
            .set_bot(&master(1), &bot("111", BOT_TOKEN_A))
            .await
            .is_err()
    );
}

// ===================================================================== deletion & usage

async fn populate(ts: &TenantStore, key: &MasterKey) -> AgentKey {
    let k = ts.create_agent(def("assistant")).await.unwrap().key;
    ts.bind_channel("discord", "c", k, "u").await.unwrap();
    ts.allow_guild("g").await.unwrap();
    ts.add_admin_role("g", "r").await.unwrap();
    ts.add_member("adm", TenantRole::Admin).await.unwrap();
    ts.set_bot(key, &bot(&format!("bot-{k}"), BOT_TOKEN_A))
        .await
        .unwrap();
    let s = ts
        .create_schedule(
            k,
            NewSchedule {
                cron: "0 9 * * *".into(),
                timezone: "UTC".into(),
                prompt: "SCHEDULE-CONTENT".into(),
                channel_kind: "discord".into(),
                channel_key: "c".into(),
                next_run_at: Utc::now(),
                created_by: "u".into(),
            },
        )
        .await
        .unwrap();
    ts.start_run(k, s.id).await.unwrap().unwrap();
    let a = ts.agent(k).await.unwrap();
    let c = a.get_or_create_conversation("discord", "c").await.unwrap();
    a.append_message(c.id, MessageRole::User, &json!("CONVERSATION-CONTENT"))
        .await
        .unwrap();
    a.add_drive_file("f", "DRIVE-NAME", "text/plain", DriveFileSource::Picked)
        .await
        .unwrap();
    a.save_drive_credential(key, &SecretString::new("REFRESH-TOKEN"), &["s".into()])
        .await
        .unwrap();
    ts.record_usage(&usage(k, Some(c.id), 1234)).await.unwrap();
    k
}

#[tokio::test]
async fn deleting_a_tenant_removes_all_but_usage_and_frees_bot() {
    let dir = tempfile::tempdir().unwrap();
    let (store, raw) = file_store(dir.path()).await;
    let key = master(1);
    let op = store.operator();
    let ta = op.create_tenant("A", "oa").await.unwrap();
    let tb = op.create_tenant("B", "ob").await.unwrap();
    let a = store.tenant(ta.id);
    let b = store.tenant(tb.id);
    let ka = populate(&a, &key).await;
    let kb = populate(&b, &key).await;
    let bot_a = a.bot().await.unwrap().unwrap().bot_user_id;

    let deleted = store.tenant(ta.id).delete_tenant().await.unwrap();
    assert_eq!(deleted.tenant_id, ta.id);
    assert_eq!(deleted.agent_keys, vec![ka]);

    // Nothing of A left in any tenant-owned table, except model_usage.
    let tid = ta.id.to_string();
    for table in [
        "tenants",
        "tenant_members",
        "agents",
        "tenant_bots",
        "tenant_guilds",
        "tenant_admin_roles",
        "channel_bindings",
        "schedules",
        "schedule_runs",
        "drive_credentials",
        "drive_files",
        "conversations",
        "messages",
    ] {
        let col = if table == "tenants" {
            "id"
        } else {
            "tenant_id"
        };
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE {col} = ?"
        )))
        .bind(&tid)
        .fetch_one(&raw)
        .await
        .unwrap();
        assert_eq!(n, 0, "{table} still has rows of the deleted tenant");
    }
    let usage_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM model_usage WHERE tenant_id = ?")
            .bind(&tid)
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(usage_rows, 1);

    // The operator still sees the history, also per (deleted) agent.
    let (from, to) = range();
    let s = op.usage_summary(ta.id, None, from, to).await.unwrap();
    assert_eq!((s.calls, s.cost_micros), (1, 1234));
    let s = op.usage_summary(ta.id, Some(ka), from, to).await.unwrap();
    assert_eq!(s.cost_micros, 1234);
    let by_agent = op.usage_by_agent(ta.id, from, to).await.unwrap();
    assert_eq!(by_agent.len(), 1);
    assert_eq!(by_agent[0].agent_key, ka);
    let by_tenant = op.usage_by_tenant(from, to).await.unwrap();
    assert!(
        by_tenant
            .iter()
            .any(|(t, s)| *t == ta.id && s.cost_micros == 1234)
    );
    assert!(by_tenant.iter().any(|(t, _)| *t == tb.id));

    // Gone from listings and logins; other tenant intact.
    assert!(op.tenant(ta.id).await.unwrap().is_none());
    assert!(
        !op.list_tenants()
            .await
            .unwrap()
            .iter()
            .any(|t| t.id == ta.id)
    );
    assert!(op.tenants_of_user("oa").await.unwrap().is_empty());
    assert!(store.tenant(ta.id).agent(ka).await.is_err());
    assert!(b.agent(kb).await.is_ok());
    assert_eq!(b.members().await.unwrap().len(), 2);
    assert!(b.bot().await.unwrap().is_some());
    let bk = b.agent(kb).await.unwrap();
    assert!(bk.has_drive_credential().await.unwrap());
    let ev = op.events_after(0, 1000).await.unwrap();
    assert!(ev.iter().any(|e| e.tenant_id == ta.id));

    // The bot user id is free again.
    let c = store.tenant(op.create_tenant("C", "oc").await.unwrap().id);
    c.set_bot(&key, &bot(&bot_a, BOT_TOKEN_B)).await.unwrap();

    // Deleting twice reports NotFound.
    assert!(matches!(
        store.tenant(ta.id).delete_tenant().await,
        Err(StoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn deleting_an_agent_keeps_usage_and_frees_the_slug() {
    let dir = tempfile::tempdir().unwrap();
    let (store, raw) = file_store(dir.path()).await;
    let key = master(1);
    let op = store.operator();
    let t = op.create_tenant("A", "oa").await.unwrap();
    let ts = store.tenant(t.id);
    let k = populate(&ts, &key).await;
    let stale = ts.agent(k).await.unwrap();

    assert!(ts.delete_agent(k).await.unwrap());
    assert!(!ts.delete_agent(k).await.unwrap());
    assert!(ts.agent(k).await.is_err());
    assert!(ts.channel_binding("discord", "c").await.unwrap().is_none());
    assert!(ts.list_schedules(k).await.unwrap().is_empty());
    for table in [
        "channel_bindings",
        "schedules",
        "schedule_runs",
        "drive_credentials",
        "drive_files",
        "conversations",
        "messages",
    ] {
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE agent_key = ?"
        )))
        .bind(k.to_string())
        .fetch_one(&raw)
        .await
        .unwrap();
        assert_eq!(n, 0, "{table} still has rows of the deleted agent");
    }
    // Tenant-level settings survive.
    assert!(ts.bot().await.unwrap().is_some());
    assert_eq!(ts.guilds().await.unwrap(), ["g"]);

    // A stale AgentStore can no longer write.
    assert!(stale.create_conversation("discord", "new").await.is_err());
    assert!(
        stale
            .add_drive_file("x", "x", "text/plain", DriveFileSource::Picked)
            .await
            .is_err()
    );

    // Usage is kept for tenant and operator.
    let (from, to) = range();
    assert_eq!(
        ts.usage_summary(Some(k), from, to)
            .await
            .unwrap()
            .cost_micros,
        1234
    );
    assert_eq!(
        op.usage_summary(t.id, Some(k), from, to)
            .await
            .unwrap()
            .cost_micros,
        1234
    );

    // The slug can be reused with a new key; old usage stays with the old key.
    let k2 = ts.create_agent(def("assistant")).await.unwrap().key;
    assert_ne!(k, k2);
    assert_eq!(
        ts.usage_summary(Some(k2), from, to)
            .await
            .unwrap()
            .cost_micros,
        0
    );
}

#[tokio::test]
async fn usage_rows_carry_no_content_or_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let (store, raw) = file_store(dir.path()).await;
    let key = master(1);
    let t = store.operator().create_tenant("A", "oa").await.unwrap();
    let ts = store.tenant(t.id);
    populate(&ts, &key).await;

    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('model_usage')")
            .fetch_all(&raw)
            .await
            .unwrap();
    for c in &columns {
        let c = c.to_lowercase();
        for banned in [
            "content",
            "prompt",
            "reply",
            "text",
            "message",
            "token_value",
            "secret",
        ] {
            assert!(
                !c.contains(banned),
                "model_usage has content-like column {c}"
            );
        }
    }
    let fks: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_list('model_usage')")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(fks, 0);

    let select = columns
        .iter()
        .map(|c| format!("COALESCE(CAST({c} AS TEXT), '')"))
        .collect::<Vec<_>>()
        .join(" || '|' || ");
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {select} FROM model_usage"
    )))
    .fetch_all(&raw)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    for needle in [
        "CONVERSATION-CONTENT",
        "SCHEDULE-CONTENT",
        "DRIVE-NAME",
        "REFRESH-TOKEN",
        "TOKEN-A",
    ] {
        assert!(!rows[0].contains(needle), "usage row contains {needle}");
    }
}

#[tokio::test]
async fn drive_refresh_token_is_not_stored_in_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let (store, raw) = file_store(dir.path()).await;
    let key = master(1);
    let t = store.operator().create_tenant("A", "oa").await.unwrap();
    let ts = store.tenant(t.id);
    let k = populate(&ts, &key).await;
    let blob: Vec<u8> = sqlx::query_scalar("SELECT encrypted_refresh_token FROM drive_credentials")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&blob).contains("REFRESH-TOKEN"));
    let cred = ts
        .agent(k)
        .await
        .unwrap()
        .drive_credential(&key)
        .await
        .unwrap()
        .unwrap();
    assert!(!format!("{cred:?}").contains("REFRESH-TOKEN"));
}
