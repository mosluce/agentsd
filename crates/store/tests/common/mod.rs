//! Test adapter for the pre-tenancy tests: addresses agents by slug inside
//! the test tenant (registering them on first use) and forwards every
//! call to the tenant-scoped API, so the conversation, usage and crypto
//! semantics those tests pin down are still checked through `AgentStore`
//! and `TenantStore`.

#![allow(dead_code)]

use std::path::Path;

use agents_core::testing::TEST_TENANT_ID;
use agents_core::{AgentId, AgentKey};
use agents_store::{
    AgentStore, ChannelBinding, Conversation, ConversationId, DriveCredential, DriveFile,
    DriveFileSource, MasterKey, MessageRole, NewSchedule, RunStatus, Schedule, ScheduleId,
    ScheduleRun, ScheduleRunId, SecretString, Store, StoreError, StoredMessage, TenantStore,
    UsageRecord, UsageSummary,
};
use chrono::{DateTime, Utc};

pub fn key_of(agent: &AgentId) -> AgentKey {
    AgentKey::derive(TEST_TENANT_ID, agent)
}

#[derive(Clone)]
pub struct Legacy {
    pub store: Store,
}

type R<T> = Result<T, StoreError>;

impl Legacy {
    pub async fn open_in_memory() -> R<Self> {
        Ok(Self {
            store: Store::open_in_memory().await?,
        })
    }

    pub async fn open(path: impl AsRef<Path>) -> R<Self> {
        Ok(Self {
            store: Store::open(path).await?,
        })
    }

    pub fn tenant(&self) -> TenantStore {
        self.store.tenant(TEST_TENANT_ID)
    }

    /// The agent's store, registering the agent on first use.
    pub async fn agent(&self, agent: &AgentId) -> AgentStore {
        let spec = agents_core::testing::agent_spec(agent.as_str());
        match self.tenant().agent(spec.key).await {
            Ok(a) => a,
            Err(_) => {
                agents_store::testing::register_test_agents(
                    &self.store,
                    std::slice::from_ref(&spec),
                )
                .await
                .unwrap();
                self.tenant().agent(spec.key).await.unwrap()
            }
        }
    }

    pub async fn active_conversation(
        &self,
        agent: &AgentId,
        kind: &str,
        key: &str,
    ) -> R<Option<Conversation>> {
        self.agent(agent).await.active_conversation(kind, key).await
    }

    pub async fn create_conversation(
        &self,
        agent: &AgentId,
        kind: &str,
        key: &str,
    ) -> R<Conversation> {
        self.agent(agent).await.create_conversation(kind, key).await
    }

    pub async fn get_or_create_conversation(
        &self,
        agent: &AgentId,
        kind: &str,
        key: &str,
    ) -> R<Conversation> {
        self.agent(agent)
            .await
            .get_or_create_conversation(kind, key)
            .await
    }

    pub async fn supersede_conversation(&self, agent: &AgentId, id: ConversationId) -> R<bool> {
        self.agent(agent).await.supersede_conversation(id).await
    }

    pub async fn move_conversation(
        &self,
        agent: &AgentId,
        id: ConversationId,
        key: &str,
    ) -> R<bool> {
        self.agent(agent).await.move_conversation(id, key).await
    }

    pub async fn append_message(
        &self,
        agent: &AgentId,
        id: ConversationId,
        role: MessageRole,
        content: &serde_json::Value,
    ) -> R<u32> {
        self.agent(agent)
            .await
            .append_message(id, role, content)
            .await
    }

    pub async fn conversation_messages(
        &self,
        agent: &AgentId,
        id: ConversationId,
    ) -> R<Vec<StoredMessage>> {
        self.agent(agent).await.conversation_messages(id).await
    }

    pub async fn record_usage(&self, record: &UsageRecord) -> R<()> {
        self.tenant().record_usage(record).await
    }

    pub async fn usage_summary(
        &self,
        agent: &AgentId,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> R<UsageSummary> {
        self.tenant()
            .usage_summary(Some(key_of(agent)), from, to)
            .await
    }

    pub async fn save_drive_credential(
        &self,
        agent: &AgentId,
        key: &MasterKey,
        token: &SecretString,
        scopes: &[String],
    ) -> R<()> {
        self.agent(agent)
            .await
            .save_drive_credential(key, token, scopes)
            .await
    }

    pub async fn drive_credential(
        &self,
        agent: &AgentId,
        key: &MasterKey,
    ) -> R<Option<DriveCredential>> {
        self.agent(agent).await.drive_credential(key).await
    }

    pub async fn has_drive_credential(&self, agent: &AgentId) -> R<bool> {
        self.agent(agent).await.has_drive_credential().await
    }

    pub async fn delete_drive_credential(&self, agent: &AgentId) -> R<bool> {
        self.agent(agent).await.delete_drive_credential().await
    }

    pub async fn disconnect_drive(&self, agent: &AgentId) -> R<bool> {
        self.agent(agent).await.disconnect_drive().await
    }

    pub async fn add_drive_file(
        &self,
        agent: &AgentId,
        file_id: &str,
        name: &str,
        mime: &str,
        source: DriveFileSource,
    ) -> R<()> {
        self.agent(agent)
            .await
            .add_drive_file(file_id, name, mime, source)
            .await
    }

    pub async fn list_drive_files(&self, agent: &AgentId) -> R<Vec<DriveFile>> {
        self.agent(agent).await.list_drive_files().await
    }

    pub async fn drive_file(&self, agent: &AgentId, file_id: &str) -> R<Option<DriveFile>> {
        self.agent(agent).await.drive_file(file_id).await
    }

    pub async fn contains_drive_file(&self, agent: &AgentId, file_id: &str) -> R<bool> {
        self.agent(agent).await.contains_drive_file(file_id).await
    }

    pub async fn remove_all_drive_files(&self, agent: &AgentId) -> R<u64> {
        self.agent(agent).await.remove_all_drive_files().await
    }

    pub async fn bind_channel(
        &self,
        kind: &str,
        key: &str,
        agent: &AgentId,
        by: &str,
    ) -> R<Option<AgentId>> {
        let a = self.agent(agent).await;
        Ok(self
            .tenant()
            .bind_channel(kind, key, a.key(), by)
            .await?
            .map(|p| p.slug))
    }

    pub async fn unbind_channel(&self, kind: &str, key: &str) -> R<Option<AgentId>> {
        Ok(self
            .tenant()
            .unbind_channel(kind, key)
            .await?
            .map(|p| p.slug))
    }

    pub async fn channel_binding(&self, kind: &str, key: &str) -> R<Option<ChannelBinding>> {
        self.tenant().channel_binding(kind, key).await
    }

    pub async fn list_channel_bindings(&self, agent: &AgentId) -> R<Vec<ChannelBinding>> {
        self.tenant().list_channel_bindings(key_of(agent)).await
    }

    pub async fn create_schedule(&self, agent: &AgentId, new: NewSchedule) -> R<Schedule> {
        let a = self.agent(agent).await;
        self.tenant().create_schedule(a.key(), new).await
    }

    pub async fn list_schedules(&self, agent: &AgentId) -> R<Vec<Schedule>> {
        self.tenant().list_schedules(key_of(agent)).await
    }

    pub async fn due_schedules(&self, agent: &AgentId, at: DateTime<Utc>) -> R<Vec<Schedule>> {
        self.tenant().due_schedules(key_of(agent), at).await
    }

    pub async fn schedule(&self, agent: &AgentId, id: ScheduleId) -> R<Option<Schedule>> {
        self.tenant().schedule(key_of(agent), id).await
    }

    pub async fn set_schedule_paused(
        &self,
        agent: &AgentId,
        id: ScheduleId,
        paused: bool,
    ) -> R<bool> {
        self.tenant()
            .set_schedule_paused(key_of(agent), id, paused)
            .await
    }

    pub async fn set_schedule_next_run(
        &self,
        agent: &AgentId,
        id: ScheduleId,
        at: DateTime<Utc>,
    ) -> R<bool> {
        self.tenant()
            .set_schedule_next_run(key_of(agent), id, at)
            .await
    }

    pub async fn delete_schedule(&self, agent: &AgentId, id: ScheduleId) -> R<bool> {
        self.tenant().delete_schedule(key_of(agent), id).await
    }

    pub async fn start_run(&self, agent: &AgentId, id: ScheduleId) -> R<Option<ScheduleRunId>> {
        self.tenant().start_run(key_of(agent), id).await
    }

    pub async fn record_skipped_run(
        &self,
        agent: &AgentId,
        id: ScheduleId,
        detail: &str,
    ) -> R<Option<ScheduleRunId>> {
        self.tenant()
            .record_skipped_run(key_of(agent), id, detail)
            .await
    }

    pub async fn finish_run(
        &self,
        agent: &AgentId,
        run: ScheduleRunId,
        status: RunStatus,
        detail: &str,
    ) -> R<bool> {
        self.tenant()
            .finish_run(key_of(agent), run, status, detail)
            .await
    }

    pub async fn has_unfinished_run(&self, agent: &AgentId, id: ScheduleId) -> R<bool> {
        self.tenant().has_unfinished_run(key_of(agent), id).await
    }

    pub async fn fail_unfinished_runs(&self, agent: &AgentId, detail: &str) -> R<u64> {
        self.tenant()
            .fail_unfinished_runs(key_of(agent), detail)
            .await
    }

    pub async fn list_runs(
        &self,
        agent: &AgentId,
        id: ScheduleId,
        limit: u32,
    ) -> R<Vec<ScheduleRun>> {
        self.tenant().list_runs(key_of(agent), id, limit).await
    }
}
