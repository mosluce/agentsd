//! shared-discord-bot group 1: migration 0014, guild claims, bot mode, the
//! direct-message workspace and the `shared` to `own` switch.

use std::path::Path;

use agents_core::{TenantId, TenantRole};
use agents_store::{
    BotMode, ClaimOutcome, DmWorkspaceError, MasterKey, NewBot, SecretString, Store, StoreError,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

const MAX: u32 = 100;
const PER: u32 = 20;

fn key() -> MasterKey {
    MasterKey::from_base64(&STANDARD.encode([7u8; 32])).unwrap()
}

fn bot(id: &str) -> NewBot {
    NewBot {
        application_id: format!("app-{id}"),
        bot_user_id: format!("bot-{id}"),
        bot_name: "B".into(),
        token: SecretString::new("token-token-token"),
    }
}

async fn tenant(store: &Store, name: &str, owner: &str) -> TenantId {
    store
        .operator()
        .create_tenant(name, owner)
        .await
        .unwrap()
        .id
}

async fn claim(store: &Store, t: TenantId, guild: &str) -> ClaimOutcome {
    store
        .tenant(t)
        .claim_guild(guild, "Guild", "u", MAX, PER)
        .await
        .unwrap()
}

// ----- 1.1 migration -----------------------------------------------------

#[tokio::test]
async fn migration_0014_keeps_existing_data_and_cascades_on_tenant_delete() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".sql") && name.as_str() < "0014" {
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
        "INSERT INTO tenants (id, name, status, created_at, updated_at)
         VALUES ('11111111-1111-4111-8111-111111111111', 't', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tenant_guilds (tenant_id, guild_id, added_at)
         VALUES ('11111111-1111-4111-8111-111111111111', 'g0', 'x')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let store = Store::open(&path).await.unwrap();
    let id: TenantId = "11111111-1111-4111-8111-111111111111".parse().unwrap();
    // Existing data is unchanged.
    assert_eq!(store.tenant(id).guilds().await.unwrap(), ["g0"]);
    assert!(store.operator().tenant(id).await.unwrap().is_some());

    assert_eq!(claim(&store, id, "g1").await, ClaimOutcome::Claimed);
    // Foreign keys are on for `Store`: deleting the tenant cascades.
    store.tenant(id).delete_tenant().await.unwrap();
    assert_eq!(store.operator().claim_count().await.unwrap(), 0);
    // The claim trigger fires for cascade deletes too (design D5).
    assert_eq!(store.operator().pending_departures().await.unwrap(), ["g1"]);
    drop(store);

    let raw = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    for table in ["shared_guild_claims", "user_dm_workspace"] {
        let n: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(&raw)
                .await
                .unwrap();
        assert_eq!(n, 0, "{table}");
    }
}

#[tokio::test]
async fn deleting_a_tenant_removes_its_dm_workspace_rows() {
    let store = Store::open_in_memory().await.unwrap();
    let t = tenant(&store, "a", "owner").await;
    store.tenant(t).set_dm_workspace("owner").await.unwrap();
    assert_eq!(
        store.operator().dm_workspace("owner").await.unwrap(),
        Some(t)
    );
    store.tenant(t).delete_tenant().await.unwrap();
    assert_eq!(store.operator().dm_workspace("owner").await.unwrap(), None);
}

// ----- 1.2 claims ----------------------------------------------------------

#[tokio::test]
async fn two_tenants_racing_for_one_guild_yield_exactly_one_claim() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "a", "ua").await;
    let b = tenant(&store, "b", "ub").await;
    let (ra, rb) = tokio::join!(claim(&store, a, "g"), claim(&store, b, "g"));
    let mut results = [ra, rb];
    results.sort_by_key(|r| format!("{r:?}"));
    assert_eq!(results, [ClaimOutcome::Claimed, ClaimOutcome::TakenByOther]);
    assert_eq!(store.operator().claim_count().await.unwrap(), 1);
    let holder = store.operator().guild_claim_tenant("g").await.unwrap();
    assert!(holder == Some(a) || holder == Some(b));
}

#[tokio::test]
async fn claim_by_other_tenant_is_taken_and_same_tenant_is_a_noop() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "a", "ua").await;
    let b = tenant(&store, "b", "ub").await;
    assert_eq!(claim(&store, a, "g").await, ClaimOutcome::Claimed);
    assert_eq!(claim(&store, a, "g").await, ClaimOutcome::AlreadyOwned);
    assert_eq!(claim(&store, b, "g").await, ClaimOutcome::TakenByOther);
    let claims = store.tenant(a).guild_claims().await.unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].guild_id, "g");
    assert_eq!(claims[0].guild_name, "Guild");
    assert_eq!(claims[0].claimed_by, "u");
    assert!(store.tenant(b).guild_claims().await.unwrap().is_empty());
    // Even at the per-tenant limit, re-claiming an owned guild is a no-op.
    let full = store
        .tenant(a)
        .claim_guild("g", "Guild", "u", MAX, 1)
        .await
        .unwrap();
    assert_eq!(full, ClaimOutcome::AlreadyOwned);
}

#[tokio::test]
async fn per_tenant_limit_and_total_capacity_are_enforced() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "a", "ua").await;
    let b = tenant(&store, "b", "ub").await;
    let ts = store.tenant(a);
    for i in 0..PER {
        assert_eq!(
            ts.claim_guild(&format!("g{i}"), "n", "u", MAX, PER)
                .await
                .unwrap(),
            ClaimOutcome::Claimed
        );
    }
    assert_eq!(claim(&store, a, "extra").await, ClaimOutcome::TenantLimit);
    // Another tenant is not affected by a's limit, but by total capacity.
    let tb = store.tenant(b);
    let cap = PER + 1;
    assert_eq!(
        tb.claim_guild("b1", "n", "u", cap, PER).await.unwrap(),
        ClaimOutcome::Claimed
    );
    assert_eq!(
        tb.claim_guild("b2", "n", "u", cap, PER).await.unwrap(),
        ClaimOutcome::Capacity
    );
    assert_eq!(store.operator().claim_count().await.unwrap(), cap);
}

#[tokio::test]
async fn release_lookup_and_remove_by_guild() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "a", "ua").await;
    let b = tenant(&store, "b", "ub").await;
    claim(&store, a, "g1").await;
    claim(&store, a, "g2").await;
    let op = store.operator();
    assert_eq!(op.guild_claim_tenant("g1").await.unwrap(), Some(a));
    assert_eq!(op.guild_claim_tenant("nope").await.unwrap(), None);
    // Another tenant cannot release a's claim.
    assert!(!store.tenant(b).release_guild("g1").await.unwrap());
    assert!(store.tenant(a).release_guild("g1").await.unwrap());
    assert!(!store.tenant(a).release_guild("g1").await.unwrap());
    assert_eq!(op.guild_claim_tenant("g1").await.unwrap(), None);
    // Once released, another tenant can claim it.
    assert_eq!(claim(&store, b, "g1").await, ClaimOutcome::Claimed);
    // The bot is kicked from g2.
    assert_eq!(op.remove_claim_by_guild("g2").await.unwrap(), Some(a));
    assert_eq!(op.remove_claim_by_guild("g2").await.unwrap(), None);
    assert_eq!(op.claim_count().await.unwrap(), 1);
}

#[tokio::test]
async fn claim_for_unknown_tenant_is_not_found() {
    let store = Store::open_in_memory().await.unwrap();
    let ghost = TenantId::random();
    let err = store
        .tenant(ghost)
        .claim_guild("g", "n", "u", MAX, PER)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
}

// ----- 1.3 mode and DM workspace -------------------------------------------

#[tokio::test]
async fn bot_mode_follows_tenant_bots_row_of_any_status() {
    let store = Store::open_in_memory().await.unwrap();
    let t = tenant(&store, "a", "ua").await;
    let ts = store.tenant(t);
    assert_eq!(ts.bot_mode().await.unwrap(), BotMode::Shared);
    ts.set_bot(&key(), &bot("a")).await.unwrap();
    assert_eq!(ts.bot_mode().await.unwrap(), BotMode::Own);
    ts.set_bot_status(agents_store::BotStatus::Invalid)
        .await
        .unwrap();
    assert_eq!(ts.bot_mode().await.unwrap(), BotMode::Own);
    ts.remove_bot().await.unwrap();
    assert_eq!(ts.bot_mode().await.unwrap(), BotMode::Shared);
}

#[tokio::test]
async fn dm_workspace_accepts_only_owners_of_active_shared_tenants() {
    let store = Store::open_in_memory().await.unwrap();
    let t = tenant(&store, "a", "owner").await;
    let ts = store.tenant(t);
    ts.add_member("admin", TenantRole::Admin).await.unwrap();

    assert!(matches!(
        ts.set_dm_workspace("admin").await,
        Err(DmWorkspaceError::NotOwner)
    ));
    assert!(matches!(
        ts.set_dm_workspace("stranger").await,
        Err(DmWorkspaceError::NotOwner)
    ));
    assert_eq!(store.operator().dm_workspace("admin").await.unwrap(), None);

    ts.set_dm_workspace("owner").await.unwrap();
    assert_eq!(
        store.operator().dm_workspace("owner").await.unwrap(),
        Some(t)
    );

    // Switching workspaces overwrites the single row.
    let t2 = tenant(&store, "b", "owner").await;
    store.tenant(t2).set_dm_workspace("owner").await.unwrap();
    assert_eq!(
        store.operator().dm_workspace("owner").await.unwrap(),
        Some(t2)
    );

    // Suspended.
    store.operator().suspend(t).await.unwrap();
    assert!(matches!(
        ts.set_dm_workspace("owner").await,
        Err(DmWorkspaceError::Suspended)
    ));
    store.operator().resume(t).await.unwrap();

    // Own-bot tenants can be chosen (LINE 1:1 shares the setting since
    // console-line-login) but are never shared-bot candidates.
    ts.set_bot(&key(), &bot("a")).await.unwrap();
    ts.set_dm_workspace("owner").await.unwrap();
    assert!(
        !store
            .operator()
            .dm_candidate_tenants("owner")
            .await
            .unwrap()
            .contains(&t)
    );

    // Unknown tenant: indistinguishable from "not an owner".
    assert!(matches!(
        store
            .tenant(TenantId::random())
            .set_dm_workspace("owner")
            .await,
        Err(DmWorkspaceError::NotOwner)
    ));
}

#[tokio::test]
async fn dm_candidates_are_owned_active_shared_tenants_only() {
    let store = Store::open_in_memory().await.unwrap();
    let shared = tenant(&store, "shared", "me").await;
    let own = tenant(&store, "own", "me").await;
    let suspended = tenant(&store, "susp", "me").await;
    let admin_only = tenant(&store, "adm", "someone").await;
    let other = tenant(&store, "other", "someone-else").await;
    store
        .tenant(admin_only)
        .add_member("me", TenantRole::Admin)
        .await
        .unwrap();
    store
        .tenant(own)
        .set_bot(&key(), &bot("own"))
        .await
        .unwrap();
    store.operator().suspend(suspended).await.unwrap();
    let _ = other;

    let got = store.operator().dm_candidate_tenants("me").await.unwrap();
    assert_eq!(got, [shared]);
    assert!(
        store
            .operator()
            .dm_candidate_tenants("nobody")
            .await
            .unwrap()
            .is_empty()
    );
}

// ----- 1.4 shared -> own ----------------------------------------------------

#[tokio::test]
async fn switch_shared_to_own_moves_claims_into_tenant_guilds() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "a", "owner").await;
    let b = tenant(&store, "b", "ub").await;
    let ts = store.tenant(a);
    claim(&store, a, "g2").await;
    claim(&store, a, "g1").await;
    claim(&store, b, "other").await;
    // An already allowed guild is skipped, not duplicated.
    ts.allow_guild("g1").await.unwrap();
    ts.set_dm_workspace("owner").await.unwrap();

    let released = ts.switch_shared_to_own().await.unwrap();
    assert_eq!(released, ["g1", "g2"]);
    assert_eq!(ts.guilds().await.unwrap(), ["g1", "g2"]);
    assert!(ts.guild_claims().await.unwrap().is_empty());
    assert_eq!(
        store.operator().guild_claim_tenant("g1").await.unwrap(),
        None
    );
    // Other tenants' claims are untouched; the DM selection stays (LINE 1:1
    // still uses it).
    assert_eq!(
        store.operator().guild_claim_tenant("other").await.unwrap(),
        Some(b)
    );
    assert_eq!(
        store.operator().dm_workspace("owner").await.unwrap(),
        Some(a)
    );
    // Idempotent.
    assert!(ts.switch_shared_to_own().await.unwrap().is_empty());
}

#[tokio::test]
async fn register_bot_from_shared_is_atomic() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "a", "owner").await;
    let b = tenant(&store, "b", "ub").await;
    let ts = store.tenant(a);
    claim(&store, a, "g1").await;
    // `b` already owns this bot: registration fails and nothing changes.
    store.tenant(b).set_bot(&key(), &bot("x")).await.unwrap();
    let err = ts
        .register_bot_from_shared(&key(), &bot("x"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::BotAlreadyRegistered), "{err:?}");
    assert_eq!(ts.bot_mode().await.unwrap(), BotMode::Shared);
    assert_eq!(ts.guild_claims().await.unwrap().len(), 1);
    assert!(ts.guilds().await.unwrap().is_empty());

    let (info, released) = ts
        .register_bot_from_shared(&key(), &bot("a"))
        .await
        .unwrap();
    assert_eq!(info.bot_user_id, "bot-a");
    assert_eq!(released, ["g1"]);
    assert_eq!(ts.bot_mode().await.unwrap(), BotMode::Own);
    assert_eq!(ts.guilds().await.unwrap(), ["g1"]);
    assert!(ts.guild_claims().await.unwrap().is_empty());
}

// ----- 2.1 resolver queries ----------------------------------------------

#[tokio::test]
async fn shared_guild_tenant_skips_suspended_and_own_mode_holders() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let a = tenant(&store, "a", "ua").await;
    let b = tenant(&store, "b", "ub").await;
    assert_eq!(claim(&store, a, "g1").await, ClaimOutcome::Claimed);
    assert_eq!(claim(&store, b, "g2").await, ClaimOutcome::Claimed);
    assert_eq!(op.shared_guild_tenant("g1").await.unwrap(), Some(a));
    assert_eq!(op.shared_guild_tenant("g2").await.unwrap(), Some(b));
    assert_eq!(op.shared_guild_tenant("g3").await.unwrap(), None);

    op.suspend(a).await.unwrap();
    assert_eq!(op.shared_guild_tenant("g1").await.unwrap(), None);
    // The claim itself is kept while suspended.
    assert_eq!(op.guild_claim_tenant("g1").await.unwrap(), Some(a));
    op.resume(a).await.unwrap();
    assert_eq!(op.shared_guild_tenant("g1").await.unwrap(), Some(a));

    // A bot row (any status) makes the holder `own`: filtered out.
    store.tenant(b).set_bot(&key(), &bot("b")).await.unwrap();
    assert_eq!(op.shared_guild_tenant("g2").await.unwrap(), None);
    assert_eq!(op.guild_claim_tenant("g2").await.unwrap(), Some(b));
}

#[tokio::test]
async fn proposal_tenant_reports_the_owning_tenant_only() {
    use agents_core::AgentId;
    use agents_store::{
        AgentDefinition, NewProposal, ProposalId, ProposalKind, ProposalOrigin, ProposalPayload,
        ScheduleChecks, ScheduleDraft,
    };
    use chrono::{Duration, Utc};

    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "a", "ua").await;
    let b = tenant(&store, "b", "ub").await;
    let ts = store.tenant(a);
    let key = ts
        .create_agent(AgentDefinition {
            slug: AgentId::new("assistant").unwrap(),
            name: "Assistant".into(),
            model: "m".into(),
            effort: Default::default(),
            network: Default::default(),
            instructions: String::new(),
            connectors: vec![],
            resources: None,
            disabled: false,
        })
        .await
        .unwrap()
        .key;
    let now = Utc::now();
    let proposal = ts
        .create_proposal(
            key,
            NewProposal {
                kind: ProposalKind::Create,
                target: None,
                payload: ProposalPayload {
                    draft: Some(ScheduleDraft {
                        cron: "0 9 * * *".into(),
                        timezone: "UTC".into(),
                        prompt: "p".into(),
                        channel_kind: "discord".into(),
                        channel_key: "c".into(),
                    }),
                    before: None,
                },
                requested_by: "ua".into(),
                requested_via_run: "run".into(),
                origin: ProposalOrigin {
                    guild_id: Some("g".into()),
                    channel_id: Some("c".into()),
                    thread_id: Some("t".into()),
                    channel_kind: None,
                },
                created_at: now,
                expires_at: now + Duration::hours(24),
            },
            &ScheduleChecks::default(),
        )
        .await
        .unwrap()
        .unwrap();
    let op = store.operator();
    assert_eq!(op.proposal_tenant(proposal.id).await.unwrap(), Some(a));
    assert_ne!(op.proposal_tenant(proposal.id).await.unwrap(), Some(b));
    let missing: ProposalId = "00000000-0000-4000-8000-000000000000".parse().unwrap();
    assert_eq!(op.proposal_tenant(missing).await.unwrap(), None);
}

#[tokio::test]
async fn all_guild_claims_lists_every_tenant_by_guild_id() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    assert!(op.all_guild_claims().await.unwrap().is_empty());
    let a = tenant(&store, "a", "ua").await;
    let b = tenant(&store, "b", "ub").await;
    claim(&store, a, "g3").await;
    claim(&store, b, "g1").await;
    claim(&store, a, "g2").await;
    // Suspension does not hide claims (the resolver filters, not this list).
    op.suspend(b).await.unwrap();
    let all: Vec<(TenantId, String)> = op
        .all_guild_claims()
        .await
        .unwrap()
        .into_iter()
        .map(|(t, c)| (t, c.guild_id))
        .collect();
    assert_eq!(
        all,
        vec![(b, "g1".into()), (a, "g2".into()), (a, "g3".into())]
    );
    store.tenant(a).delete_tenant().await.unwrap();
    let left: Vec<String> = op
        .all_guild_claims()
        .await
        .unwrap()
        .into_iter()
        .map(|(_, c)| c.guild_id)
        .collect();
    assert_eq!(left, vec!["g1".to_owned()]);
}

// ----- departures (design D5) ------------------------------------------------

#[tokio::test]
async fn release_records_a_departure_until_cleared() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "a", "owner").await;
    let op = store.operator();
    assert_eq!(claim(&store, a, "g1").await, ClaimOutcome::Claimed);
    assert_eq!(claim(&store, a, "g2").await, ClaimOutcome::Claimed);
    assert!(op.pending_departures().await.unwrap().is_empty());
    assert!(store.tenant(a).release_guild("g2").await.unwrap());
    assert_eq!(op.pending_departures().await.unwrap(), ["g2"]);
    // Still pending until cleared.
    assert_eq!(op.pending_departures().await.unwrap(), ["g2"]);
    op.clear_departures(&["g2".to_owned()]).await.unwrap();
    assert!(op.pending_departures().await.unwrap().is_empty());
    op.clear_departures(&[]).await.unwrap();
}

#[tokio::test]
async fn tenant_delete_cascade_records_departures() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "a", "owner").await;
    let b = tenant(&store, "b", "owner-b").await;
    claim(&store, a, "g1").await;
    claim(&store, a, "g2").await;
    claim(&store, b, "g3").await;
    store.tenant(a).delete_tenant().await.unwrap();
    assert_eq!(
        store.operator().pending_departures().await.unwrap(),
        ["g1", "g2"]
    );
}

#[tokio::test]
async fn switch_to_own_records_departures() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "a", "owner").await;
    claim(&store, a, "g1").await;
    store.tenant(a).switch_shared_to_own().await.unwrap();
    assert_eq!(store.operator().pending_departures().await.unwrap(), ["g1"]);
}

#[tokio::test]
async fn reclaimed_guild_is_not_a_pending_departure() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "a", "owner").await;
    let b = tenant(&store, "b", "owner-b").await;
    let op = store.operator();
    claim(&store, a, "g1").await;
    store.tenant(a).release_guild("g1").await.unwrap();
    assert_eq!(claim(&store, b, "g1").await, ClaimOutcome::Claimed);
    assert!(op.pending_departures().await.unwrap().is_empty());
    // The stale departure was deleted: dropping the claim again records a
    // fresh one, and clearing it leaves nothing behind.
    store.tenant(b).release_guild("g1").await.unwrap();
    assert_eq!(op.pending_departures().await.unwrap(), ["g1"]);
    op.clear_departures(&["g1".to_owned()]).await.unwrap();
    assert!(op.pending_departures().await.unwrap().is_empty());
}

#[tokio::test]
async fn kicked_guild_leaves_no_departure() {
    let store = Store::open_in_memory().await.unwrap();
    let a = tenant(&store, "a", "owner").await;
    claim(&store, a, "g1").await;
    claim(&store, a, "g2").await;
    store.tenant(a).release_guild("g2").await.unwrap();
    let op = store.operator();
    assert_eq!(op.remove_claim_by_guild("g1").await.unwrap(), Some(a));
    // A kick from a released guild also drops its older departure.
    assert_eq!(op.remove_claim_by_guild("g2").await.unwrap(), None);
    assert!(op.pending_departures().await.unwrap().is_empty());
}
