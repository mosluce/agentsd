//! Acceptance (multi-tenancy wave 1, store track): cross-tenant isolation.
//!
//! Black-box checks that a `TenantStore` / `AgentStore` of tenant A can
//! neither see nor change anything of tenant B, even when handed B's ids
//! (agent keys, schedule ids, run ids, conversation ids).

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantId, TenantRole};
use agents_store::{
    AgentDefinition, AgentStore, DriveFileSource, MasterKey, MessageRole, NewSchedule, RunStatus,
    SecretString, Store, StoreError, TenantStore, UsageRecord,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{Duration, Utc};
use serde_json::json;

fn def(slug: &str, instructions: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("Agent {slug}"),
        model: "claude-test".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: instructions.into(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

fn master() -> MasterKey {
    MasterKey::from_base64(&STANDARD.encode([7u8; 32])).unwrap()
}

fn schedule(prompt: &str) -> NewSchedule {
    NewSchedule {
        cron: "0 9 * * *".into(),
        timezone: "Asia/Taipei".into(),
        prompt: prompt.into(),
        channel_kind: "discord".into(),
        channel_key: "chan".into(),
        next_run_at: Utc::now() - Duration::minutes(1),
        created_by: "u".into(),
    }
}

fn usage(agent: AgentKey, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: None,
        run_id: RunId::new(),
        provider: "bedrock".into(),
        model: "claude-test".into(),
        input_tokens: 1,
        output_tokens: 2,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

struct World {
    store: Store,
    a: TenantStore,
    b: TenantStore,
    a_key: AgentKey,
    b_key: AgentKey,
}

/// Two tenants, each with an agent named `assistant`.
async fn world() -> World {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let ta = op.create_tenant("A", "owner-a").await.unwrap();
    let tb = op.create_tenant("B", "owner-b").await.unwrap();
    let a = store.tenant(ta.id);
    let b = store.tenant(tb.id);
    let a_key = a
        .create_agent(def("assistant", "A-secret"))
        .await
        .unwrap()
        .key;
    let b_key = b
        .create_agent(def("assistant", "B-secret"))
        .await
        .unwrap()
        .key;
    World {
        store,
        a,
        b,
        a_key,
        b_key,
    }
}

async fn agent(ts: &TenantStore, key: AgentKey) -> AgentStore {
    ts.agent(key).await.unwrap()
}

// ----------------------------------------------------------- agents

#[tokio::test]
async fn same_slug_in_two_tenants_gets_distinct_keys_and_definitions() {
    let w = world().await;
    assert_ne!(w.a_key, w.b_key);
    let slug = AgentId::new("assistant").unwrap();
    let ra = w.a.agent_record_by_slug(&slug).await.unwrap().unwrap();
    let rb = w.b.agent_record_by_slug(&slug).await.unwrap().unwrap();
    assert_eq!(ra.key, w.a_key);
    assert_eq!(rb.key, w.b_key);
    assert_eq!(ra.definition.instructions, "A-secret");
    assert_eq!(rb.definition.instructions, "B-secret");
    assert_eq!(ra.tenant_id, w.a.tenant_id());
    let la = w.a.list_agents().await.unwrap();
    assert_eq!(la.len(), 1);
    assert_eq!(la[0].key, w.a_key);
    assert_eq!(w.a.agent_by_slug(&slug).await.unwrap().key(), w.a_key);
    assert_eq!(w.b.agent_by_slug(&slug).await.unwrap().key(), w.b_key);
}

#[tokio::test]
async fn foreign_agent_key_is_not_found_and_indistinguishable_from_missing() {
    let w = world().await;
    let foreign = w.a.agent(w.b_key).await;
    assert!(
        matches!(foreign, Err(StoreError::NotFound(_))),
        "{foreign:?}"
    );
    let missing = w.a.agent(AgentKey::random()).await;
    assert!(matches!(missing, Err(StoreError::NotFound(_))));
    // The error must not reveal the other tenant.
    let msg = foreign.unwrap_err().to_string();
    assert!(!msg.contains(&w.b.tenant_id().to_string()), "{msg}");
    assert!(!msg.contains("B-secret"));
    assert!(w.a.agent_record(w.b_key).await.unwrap().is_none());
}

#[tokio::test]
async fn foreign_agent_key_cannot_be_modified_or_deleted() {
    let w = world().await;
    assert!(
        w.a.update_agent(w.b_key, def("hijack", "evil"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(!w.a.set_agent_disabled(w.b_key, true).await.unwrap());
    assert!(!w.a.delete_agent(w.b_key).await.unwrap());
    // upsert with a foreign key must neither move nor modify B's agent.
    let up = w.a.upsert_agent(w.b_key, def("hijack", "evil")).await;
    assert!(up.is_err(), "upsert with foreign key succeeded: {up:?}");

    let rb = w.b.agent_record(w.b_key).await.unwrap().unwrap();
    assert_eq!(rb.definition.slug.as_str(), "assistant");
    assert_eq!(rb.definition.instructions, "B-secret");
    assert!(!rb.definition.disabled);
    assert_eq!(rb.tenant_id, w.b.tenant_id());
    // A did not gain an agent either.
    assert_eq!(w.a.list_agents().await.unwrap().len(), 1);
}

#[tokio::test]
async fn slug_uniqueness_is_per_tenant_only() {
    let w = world().await;
    // Same tenant: distinct error.
    let dup = w.a.create_agent(def("assistant", "x")).await;
    assert!(matches!(dup, Err(StoreError::SlugTaken(_))), "{dup:?}");
    // Renaming onto an own slug: distinct error.
    let other = w.a.create_agent(def("other", "x")).await.unwrap();
    let rename = w.a.update_agent(other.key, def("assistant", "x")).await;
    assert!(
        matches!(rename, Err(StoreError::SlugTaken(_))),
        "{rename:?}"
    );
    // Another tenant's slug is free.
    w.b.create_agent(def("other", "y")).await.unwrap();
    w.b.update_agent(w.b_key, def("renamed", "B-secret"))
        .await
        .unwrap()
        .unwrap();
    assert!(
        w.a.agent_record_by_slug(&AgentId::new("assistant").unwrap())
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn unknown_tenant_view_is_empty_and_rejects_writes() {
    let w = world().await;
    let ghost = w.store.tenant(TenantId::random());
    assert!(ghost.list_agents().await.unwrap().is_empty());
    assert!(ghost.members().await.unwrap().is_empty());
    assert!(ghost.info().await.unwrap().is_none());
    assert!(ghost.create_agent(def("x", "")).await.is_err());
    assert!(ghost.add_member("u", TenantRole::Admin).await.is_err());
    assert!(ghost.agent(w.a_key).await.is_err());
}

// ----------------------------------------------------------- bindings

#[tokio::test]
async fn binding_to_foreign_agent_is_not_found_and_leaves_binding_unchanged() {
    let w = world().await;
    w.a.bind_channel("discord", "c1", w.a_key, "u")
        .await
        .unwrap();
    let res = w.a.bind_channel("discord", "c1", w.b_key, "u").await;
    assert!(matches!(res, Err(StoreError::NotFound(_))), "{res:?}");
    let b = w.a.channel_binding("discord", "c1").await.unwrap().unwrap();
    assert_eq!(b.agent_key, w.a_key);
    assert!(w.a.list_channel_bindings(w.b_key).await.unwrap().is_empty());
}

#[tokio::test]
async fn two_tenants_may_bind_the_same_channel_independently() {
    let w = world().await;
    w.a.bind_channel("discord", "shared", w.a_key, "u")
        .await
        .unwrap();
    w.b.bind_channel("discord", "shared", w.b_key, "u")
        .await
        .unwrap();
    assert_eq!(
        w.a.channel_binding("discord", "shared")
            .await
            .unwrap()
            .unwrap()
            .agent_key,
        w.a_key
    );
    assert_eq!(
        w.b.channel_binding("discord", "shared")
            .await
            .unwrap()
            .unwrap()
            .agent_key,
        w.b_key
    );
    // A unbinding does not touch B's binding.
    let prev = w.a.unbind_channel("discord", "shared").await.unwrap();
    assert_eq!(prev.map(|r| r.key), Some(w.a_key));
    assert!(
        w.a.channel_binding("discord", "shared")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        w.b.channel_binding("discord", "shared")
            .await
            .unwrap()
            .is_some()
    );
    // A channel only B bound is invisible to A.
    w.b.bind_channel("discord", "b-only", w.b_key, "u")
        .await
        .unwrap();
    assert!(
        w.a.channel_binding("discord", "b-only")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        w.a.unbind_channel("discord", "b-only")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        w.b.channel_binding("discord", "b-only")
            .await
            .unwrap()
            .is_some()
    );
}

// ----------------------------------------------------------- schedules

#[tokio::test]
async fn schedules_cannot_be_created_for_foreign_agent() {
    let w = world().await;
    let res = w.a.create_schedule(w.b_key, schedule("evil")).await;
    assert!(res.is_err(), "{res:?}");
    assert!(w.b.list_schedules(w.b_key).await.unwrap().is_empty());
}

#[tokio::test]
async fn foreign_schedule_and_run_ids_are_invisible_and_immutable() {
    let w = world().await;
    let sb =
        w.b.create_schedule(w.b_key, schedule("B-prompt"))
            .await
            .unwrap();
    let run_b = w.b.start_run(w.b_key, sb.id).await.unwrap().unwrap();
    let now = Utc::now();

    // Tenant A addressing B's schedule with B's agent key and with its own.
    for agent in [w.b_key, w.a_key] {
        assert!(w.a.list_schedules(agent).await.unwrap().is_empty());
        assert!(w.a.due_schedules(agent, now).await.unwrap().is_empty());
        assert!(w.a.schedule(agent, sb.id).await.unwrap().is_none());
        assert!(!w.a.set_schedule_paused(agent, sb.id, true).await.unwrap());
        assert!(
            !w.a.set_schedule_next_run(agent, sb.id, now + Duration::days(365))
                .await
                .unwrap()
        );
        assert!(w.a.start_run(agent, sb.id).await.unwrap().is_none());
        assert!(
            w.a.record_skipped_run(agent, sb.id, "x")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !w.a.finish_run(agent, run_b, RunStatus::Failed, "evil")
                .await
                .unwrap()
        );
        assert!(!w.a.has_unfinished_run(agent, sb.id).await.unwrap());
        assert_eq!(w.a.fail_unfinished_runs(agent, "evil").await.unwrap(), 0);
        assert!(w.a.list_runs(agent, sb.id, 10).await.unwrap().is_empty());
        assert!(!w.a.delete_schedule(agent, sb.id).await.unwrap());
    }

    // B's state is untouched.
    let still = w.b.schedule(w.b_key, sb.id).await.unwrap().unwrap();
    assert!(!still.paused);
    assert_eq!(still.next_run_at, sb.next_run_at);
    assert_eq!(still.prompt, "B-prompt");
    assert!(w.b.has_unfinished_run(w.b_key, sb.id).await.unwrap());
    let runs = w.b.list_runs(w.b_key, sb.id, 10).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Running);
    assert_eq!(w.b.due_schedules(w.b_key, now).await.unwrap().len(), 1);
}

// ----------------------------------------------------------- conversations

#[tokio::test]
async fn foreign_conversation_ids_are_invisible_and_immutable() {
    let w = world().await;
    let aa = agent(&w.a, w.a_key).await;
    let ab = agent(&w.b, w.b_key).await;
    let cb = ab.get_or_create_conversation("discord", "k").await.unwrap();
    ab.append_message(cb.id, MessageRole::User, &json!("B private"))
        .await
        .unwrap();

    // Same conversation key on A's agent is a different conversation.
    let ca = aa.get_or_create_conversation("discord", "k").await.unwrap();
    assert_ne!(ca.id, cb.id);
    assert!(aa.conversation_messages(ca.id).await.unwrap().is_empty());

    assert!(aa.conversation_messages(cb.id).await.unwrap().is_empty());
    let app = aa
        .append_message(cb.id, MessageRole::User, &json!("injected"))
        .await;
    assert!(app.is_err(), "{app:?}");
    assert!(!aa.move_conversation(cb.id, "moved").await.unwrap());
    assert!(!aa.supersede_conversation(cb.id).await.unwrap());

    let msgs = ab.conversation_messages(cb.id).await.unwrap();
    assert_eq!(msgs.len(), 1);
    let active = ab
        .active_conversation("discord", "k")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.id, cb.id);
    assert_eq!(active.tenant_id, w.b.tenant_id());
}

#[tokio::test]
async fn conversations_of_two_agents_in_one_tenant_are_separate() {
    let w = world().await;
    let other = w.a.create_agent(def("other", "")).await.unwrap().key;
    let a1 = agent(&w.a, w.a_key).await;
    let a2 = agent(&w.a, other).await;
    let c1 = a1.get_or_create_conversation("discord", "k").await.unwrap();
    a1.append_message(c1.id, MessageRole::User, &json!("one"))
        .await
        .unwrap();
    assert!(a2.conversation_messages(c1.id).await.unwrap().is_empty());
    assert!(
        a2.append_message(c1.id, MessageRole::User, &json!("x"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn conversation_semantics_supersede_and_move() {
    let w = world().await;
    let a = agent(&w.a, w.a_key).await;
    let c = a.get_or_create_conversation("discord", "k").await.unwrap();
    assert_eq!(
        a.get_or_create_conversation("discord", "k")
            .await
            .unwrap()
            .id,
        c.id
    );
    assert_eq!(
        a.append_message(c.id, MessageRole::User, &json!("1"))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        a.append_message(c.id, MessageRole::Assistant, &json!("2"))
            .await
            .unwrap(),
        2
    );
    assert!(a.move_conversation(c.id, "thread").await.unwrap());
    assert!(
        a.active_conversation("discord", "k")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        a.active_conversation("discord", "thread")
            .await
            .unwrap()
            .unwrap()
            .id,
        c.id
    );
    assert!(a.supersede_conversation(c.id).await.unwrap());
    assert!(
        a.append_message(c.id, MessageRole::User, &json!("late"))
            .await
            .is_err()
    );
    // History of the superseded conversation is kept.
    assert_eq!(a.conversation_messages(c.id).await.unwrap().len(), 2);
    let fresh = a
        .get_or_create_conversation("discord", "thread")
        .await
        .unwrap();
    assert_ne!(fresh.id, c.id);
}

// ----------------------------------------------------------- drive

#[tokio::test]
async fn drive_files_and_credentials_are_per_agent_and_tenant() {
    let w = world().await;
    let key = master();
    let aa = agent(&w.a, w.a_key).await;
    let ab = agent(&w.b, w.b_key).await;
    ab.add_drive_file("file-1", "B doc", "text/plain", DriveFileSource::Picked)
        .await
        .unwrap();
    ab.save_drive_credential(&key, &SecretString::new("b-refresh"), &["s".into()])
        .await
        .unwrap();

    assert!(!aa.contains_drive_file("file-1").await.unwrap());
    assert!(aa.drive_file("file-1").await.unwrap().is_none());
    assert!(aa.list_drive_files().await.unwrap().is_empty());
    assert!(!aa.has_drive_credential().await.unwrap());
    assert!(aa.drive_credential(&key).await.unwrap().is_none());

    // The same Drive file id in A is an independent entry.
    aa.add_drive_file("file-1", "A doc", "text/plain", DriveFileSource::Created)
        .await
        .unwrap();
    assert_eq!(aa.remove_all_drive_files().await.unwrap(), 1);
    assert!(!aa.delete_drive_credential().await.unwrap());
    assert!(ab.contains_drive_file("file-1").await.unwrap());
    assert_eq!(
        ab.drive_file("file-1").await.unwrap().unwrap().name,
        "B doc"
    );
    assert!(ab.has_drive_credential().await.unwrap());
}

// ----------------------------------------------------------- members, guilds, roles

#[tokio::test]
async fn members_guilds_and_admin_roles_are_per_tenant() {
    let w = world().await;
    // A cannot touch B's owner.
    assert!(w.a.member("owner-b").await.unwrap().is_none());
    assert!(
        !w.a.set_member_role("owner-b", TenantRole::Admin)
            .await
            .unwrap()
    );
    assert!(!w.a.remove_member("owner-b").await.unwrap());
    assert_eq!(
        w.b.member("owner-b").await.unwrap().unwrap().role,
        TenantRole::Owner
    );

    // A user may be in both tenants with different roles.
    w.a.add_member("shared", TenantRole::Admin).await.unwrap();
    w.b.add_member("shared", TenantRole::Owner).await.unwrap();
    assert!(w.a.remove_member("shared").await.unwrap());
    assert_eq!(
        w.b.member("shared").await.unwrap().unwrap().role,
        TenantRole::Owner
    );

    // Guilds.
    assert!(w.a.allow_guild("g1").await.unwrap());
    assert!(w.b.allow_guild("g1").await.unwrap());
    assert!(w.b.allow_guild("g2").await.unwrap());
    assert!(!w.a.is_guild_allowed("g2").await.unwrap());
    assert!(!w.a.disallow_guild("g2").await.unwrap());
    assert!(w.a.disallow_guild("g1").await.unwrap());
    assert_eq!(w.a.guilds().await.unwrap(), Vec::<String>::new());
    let mut gb = w.b.guilds().await.unwrap();
    gb.sort();
    assert_eq!(gb, ["g1", "g2"]);

    // Admin roles.
    assert!(w.b.add_admin_role("g1", "r1").await.unwrap());
    assert!(w.a.admin_roles().await.unwrap().is_empty());
    assert!(!w.a.remove_admin_role("g1", "r1").await.unwrap());
    assert_eq!(w.b.admin_roles().await.unwrap().len(), 1);
}

// ----------------------------------------------------------- usage

#[tokio::test]
async fn tenant_usage_queries_see_only_own_rows() {
    let w = world().await;
    w.a.record_usage(&usage(w.a_key, 100)).await.unwrap();
    w.b.record_usage(&usage(w.b_key, 7)).await.unwrap();
    let from = Utc::now() - Duration::hours(1);
    let to = Utc::now() + Duration::hours(1);

    let sa = w.a.usage_summary(None, from, to).await.unwrap();
    assert_eq!((sa.calls, sa.cost_micros), (1, 100));
    // Asking for B's agent through A yields nothing.
    let foreign = w.a.usage_summary(Some(w.b_key), from, to).await.unwrap();
    assert_eq!((foreign.calls, foreign.cost_micros), (0, 0));
    let by_agent = w.a.usage_by_agent(from, to).await.unwrap();
    assert_eq!(by_agent.len(), 1);
    assert_eq!(by_agent[0].agent_key, w.a_key);
    assert_eq!(w.a.month_usage(Utc::now()).await.unwrap().cost_micros, 100);
    assert_eq!(w.b.month_usage(Utc::now()).await.unwrap().cost_micros, 7);
}
