//! Test helpers (feature `testing`): a slug-addressed API on top of the
//! tenant-scoped one.
//!
//! Tests that identify agents by slug use [`TestTenantExt`] to read and
//! write the data of agents in [`TEST_TENANT_ID`] under slug-derived keys
//! ([`key_of`]). Every call goes through [`TenantStore`] / [`AgentStore`];
//! nothing here bypasses the scoping. Agents are registered (with
//! `agents_core::testing::agent_spec` defaults) on first use, or up front
//! with [`register_test_agents`].

#![allow(async_fn_in_trait)]

use agents_core::testing::TEST_TENANT_ID;
use agents_core::{AgentId, AgentKey, AgentSpec};
use chrono::{DateTime, Utc};

use crate::{
    AgentDefinition, AgentStore, ChannelBinding, Conversation, ConversationId, DriveCredential,
    DriveFile, DriveFileSource, MasterKey, MessageRole, NewSchedule, RunStatus, Schedule,
    ScheduleId, ScheduleRun, ScheduleRunId, SecretString, Store, StoreError, StoredMessage,
    TenantStore, UsageRecord, UsageSummary,
};

/// Key of a test agent (test tenant, derived from the slug).
pub fn key_of(agent: &AgentId) -> AgentKey {
    AgentKey::derive(TEST_TENANT_ID, agent)
}

/// Name given to tenants created by [`register_test_agents`].
pub const TEST_TENANT_NAME: &str = "test";

/// Ensures every spec's tenant exists and creates or updates each agent
/// under `spec.key`, so the tenant-scoped APIs (and an `AgentDirectory`
/// loaded afterwards) find them.
pub async fn register_test_agents(store: &Store, specs: &[AgentSpec]) -> Result<(), StoreError> {
    for spec in specs {
        store
            .operator()
            .ensure_tenant(spec.tenant_id, TEST_TENANT_NAME)
            .await?;
        store
            .tenant(spec.tenant_id)
            .upsert_agent(
                spec.key,
                AgentDefinition {
                    slug: spec.id.clone(),
                    name: spec.name.clone(),
                    model: spec.model.clone(),
                    effort: spec.effort,
                    network: spec.network,
                    instructions: spec.instructions.clone(),
                    connectors: spec.connectors.clone(),
                    resources: Some(spec.resources),
                    disabled: spec.disabled,
                },
            )
            .await?;
    }
    Ok(())
}

type R<T> = Result<T, StoreError>;

/// Slug-addressed access to test-tenant agents, for tests only.
pub trait TestTenantExt {
    fn store_ref(&self) -> &Store;

    fn test_tenant_store(&self) -> TenantStore {
        self.store_ref().tenant(TEST_TENANT_ID)
    }

    /// The agent's store, registering the agent on first use.
    async fn test_agent_store(&self, agent: &AgentId) -> AgentStore {
        let spec = agents_core::testing::agent_spec(agent.as_str());
        match self.test_tenant_store().agent(spec.key).await {
            Ok(a) => a,
            Err(_) => {
                register_test_agents(self.store_ref(), std::slice::from_ref(&spec))
                    .await
                    .expect("register test agent");
                self.test_tenant_store()
                    .agent(spec.key)
                    .await
                    .expect("registered test agent")
            }
        }
    }

    async fn active_conversation(
        &self,
        agent: &AgentId,
        kind: &str,
        key: &str,
    ) -> R<Option<Conversation>> {
        self.test_agent_store(agent)
            .await
            .active_conversation(kind, key)
            .await
    }

    async fn create_conversation(&self, agent: &AgentId, kind: &str, key: &str) -> R<Conversation> {
        self.test_agent_store(agent)
            .await
            .create_conversation(kind, key)
            .await
    }

    async fn get_or_create_conversation(
        &self,
        agent: &AgentId,
        kind: &str,
        key: &str,
    ) -> R<Conversation> {
        self.test_agent_store(agent)
            .await
            .get_or_create_conversation(kind, key)
            .await
    }

    async fn supersede_conversation(&self, agent: &AgentId, id: ConversationId) -> R<bool> {
        self.test_agent_store(agent)
            .await
            .supersede_conversation(id)
            .await
    }

    async fn move_conversation(&self, agent: &AgentId, id: ConversationId, key: &str) -> R<bool> {
        self.test_agent_store(agent)
            .await
            .move_conversation(id, key)
            .await
    }

    async fn append_message(
        &self,
        agent: &AgentId,
        id: ConversationId,
        role: MessageRole,
        content: &serde_json::Value,
    ) -> R<u32> {
        self.test_agent_store(agent)
            .await
            .append_message(id, role, content)
            .await
    }

    async fn conversation_messages(
        &self,
        agent: &AgentId,
        id: ConversationId,
    ) -> R<Vec<StoredMessage>> {
        self.test_agent_store(agent)
            .await
            .conversation_messages(id)
            .await
    }

    async fn record_usage(&self, record: &UsageRecord) -> R<()> {
        self.test_tenant_store().record_usage(record).await
    }

    async fn usage_summary(
        &self,
        agent: &AgentId,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> R<UsageSummary> {
        self.test_tenant_store()
            .usage_summary(Some(key_of(agent)), from, to)
            .await
    }

    async fn save_drive_credential(
        &self,
        agent: &AgentId,
        key: &MasterKey,
        token: &SecretString,
        scopes: &[String],
    ) -> R<()> {
        self.test_agent_store(agent)
            .await
            .save_drive_credential(key, token, scopes)
            .await
    }

    async fn drive_credential(
        &self,
        agent: &AgentId,
        key: &MasterKey,
    ) -> R<Option<DriveCredential>> {
        self.test_agent_store(agent)
            .await
            .drive_credential(key)
            .await
    }

    async fn has_drive_credential(&self, agent: &AgentId) -> R<bool> {
        self.test_agent_store(agent)
            .await
            .has_drive_credential()
            .await
    }

    async fn delete_drive_credential(&self, agent: &AgentId) -> R<bool> {
        self.test_agent_store(agent)
            .await
            .delete_drive_credential()
            .await
    }

    async fn disconnect_drive(&self, agent: &AgentId) -> R<bool> {
        self.test_agent_store(agent).await.disconnect_drive().await
    }

    async fn add_drive_file(
        &self,
        agent: &AgentId,
        file_id: &str,
        name: &str,
        mime: &str,
        source: DriveFileSource,
    ) -> R<()> {
        self.test_agent_store(agent)
            .await
            .add_drive_file(file_id, name, mime, source)
            .await
    }

    async fn list_drive_files(&self, agent: &AgentId) -> R<Vec<DriveFile>> {
        self.test_agent_store(agent).await.list_drive_files().await
    }

    async fn drive_file(&self, agent: &AgentId, file_id: &str) -> R<Option<DriveFile>> {
        self.test_agent_store(agent).await.drive_file(file_id).await
    }

    async fn contains_drive_file(&self, agent: &AgentId, file_id: &str) -> R<bool> {
        self.test_agent_store(agent)
            .await
            .contains_drive_file(file_id)
            .await
    }

    async fn remove_all_drive_files(&self, agent: &AgentId) -> R<u64> {
        self.test_agent_store(agent)
            .await
            .remove_all_drive_files()
            .await
    }

    async fn bind_channel(
        &self,
        kind: &str,
        key: &str,
        agent: &AgentId,
        by: &str,
    ) -> R<Option<AgentId>> {
        let a = self.test_agent_store(agent).await;
        Ok(self
            .test_tenant_store()
            .bind_channel(kind, key, a.key(), by)
            .await?
            .map(|p| p.slug))
    }

    async fn unbind_channel(&self, kind: &str, key: &str) -> R<Option<AgentId>> {
        Ok(self
            .test_tenant_store()
            .unbind_channel(kind, key)
            .await?
            .map(|p| p.slug))
    }

    async fn channel_binding(&self, kind: &str, key: &str) -> R<Option<ChannelBinding>> {
        self.test_tenant_store().channel_binding(kind, key).await
    }

    async fn list_channel_bindings(&self, agent: &AgentId) -> R<Vec<ChannelBinding>> {
        self.test_tenant_store()
            .list_channel_bindings(key_of(agent))
            .await
    }

    async fn create_schedule(&self, agent: &AgentId, new: NewSchedule) -> R<Schedule> {
        let a = self.test_agent_store(agent).await;
        self.test_tenant_store().create_schedule(a.key(), new).await
    }

    async fn list_schedules(&self, agent: &AgentId) -> R<Vec<Schedule>> {
        self.test_tenant_store().list_schedules(key_of(agent)).await
    }

    async fn due_schedules(&self, agent: &AgentId, at: DateTime<Utc>) -> R<Vec<Schedule>> {
        self.test_tenant_store()
            .due_schedules(key_of(agent), at)
            .await
    }

    async fn schedule(&self, agent: &AgentId, id: ScheduleId) -> R<Option<Schedule>> {
        self.test_tenant_store().schedule(key_of(agent), id).await
    }

    async fn set_schedule_paused(&self, agent: &AgentId, id: ScheduleId, paused: bool) -> R<bool> {
        self.test_tenant_store()
            .set_schedule_paused(key_of(agent), id, paused)
            .await
    }

    async fn set_schedule_next_run(
        &self,
        agent: &AgentId,
        id: ScheduleId,
        at: DateTime<Utc>,
    ) -> R<bool> {
        self.test_tenant_store()
            .set_schedule_next_run(key_of(agent), id, at)
            .await
    }

    async fn delete_schedule(&self, agent: &AgentId, id: ScheduleId) -> R<bool> {
        self.test_tenant_store()
            .delete_schedule(key_of(agent), id)
            .await
    }

    async fn start_run(&self, agent: &AgentId, id: ScheduleId) -> R<Option<ScheduleRunId>> {
        self.test_tenant_store().start_run(key_of(agent), id).await
    }

    async fn record_skipped_run(
        &self,
        agent: &AgentId,
        id: ScheduleId,
        detail: &str,
    ) -> R<Option<ScheduleRunId>> {
        self.test_tenant_store()
            .record_skipped_run(key_of(agent), id, detail)
            .await
    }

    async fn finish_run(
        &self,
        agent: &AgentId,
        run: ScheduleRunId,
        status: RunStatus,
        detail: &str,
    ) -> R<bool> {
        self.test_tenant_store()
            .finish_run(key_of(agent), run, status, detail)
            .await
    }

    async fn has_unfinished_run(&self, agent: &AgentId, id: ScheduleId) -> R<bool> {
        self.test_tenant_store()
            .has_unfinished_run(key_of(agent), id)
            .await
    }

    async fn fail_unfinished_runs(&self, agent: &AgentId, detail: &str) -> R<u64> {
        self.test_tenant_store()
            .fail_unfinished_runs(key_of(agent), detail)
            .await
    }

    async fn list_runs(&self, agent: &AgentId, id: ScheduleId, limit: u32) -> R<Vec<ScheduleRun>> {
        self.test_tenant_store()
            .list_runs(key_of(agent), id, limit)
            .await
    }
}

impl TestTenantExt for Store {
    fn store_ref(&self) -> &Store {
        self
    }
}

/// Binds LINE user `line_user` (display name `name`) to the person
/// `person` (a member id; members always have a person), replacing that
/// person's earlier LINE identity: what linking a LINE account used to do
/// before console-line-login. Panics if the LINE user is someone else's.
pub async fn bind_line(store: &Store, person: &str, line_user: &str, name: &str) {
    let accounts = store.accounts();
    let p = crate::PersonId::from_stored(person);
    let current = accounts
        .identity_of(&p, crate::IdentityKind::Line)
        .await
        .expect("identity lookup");
    if current.is_some_and(|i| i.ext_id != line_user) {
        accounts
            .unbind_identity(&p, crate::IdentityKind::Line)
            .await
            .expect("unbind");
    }
    let outcome = accounts
        .bind_identity(
            &p,
            &crate::IdentityProfile {
                kind: crate::IdentityKind::Line,
                ext_id: line_user.to_owned(),
                display_name: name.to_owned(),
                username: String::new(),
            },
            chrono::Utc::now(),
        )
        .await
        .expect("bind");
    assert!(
        matches!(
            outcome,
            crate::BindOutcome::Bound | crate::BindOutcome::AlreadyYours
        ),
        "{outcome:?}"
    );
}

/// Deletes a person's TOTP row behind the store's back, leaving any operator
/// role in place: the inconsistent state the console's operator check must
/// refuse (console-operator-tools D2). Tests only.
pub async fn drop_totp_row(store: &Store, person: &str) -> Result<(), StoreError> {
    sqlx::query("DELETE FROM person_totp WHERE person_id = ?")
        .bind(person)
        .execute(&store.pool)
        .await?;
    Ok(())
}
