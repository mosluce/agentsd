//! Conversations and their append-only message history of one agent
//! ([`AgentStore`]).
//!
//! A conversation is identified by `(agent, channel_kind, conversation_key)`;
//! at most one of them is *active* (not superseded) at a time. Superseding a
//! conversation (context lost, channel rebound) keeps its rows but makes the
//! next [`AgentStore::get_or_create_conversation`] start with an empty history.
//!
//! Messages are only ever inserted. There is no API that updates or deletes a
//! message, so what the model returned (including thinking blocks and their
//! signatures) is sent back byte for byte on later calls.

use std::fmt;
use std::str::FromStr;

use agents_core::{AgentKey, TenantId};
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::agents::AgentStore;
use crate::{Result, StoreError, is_unique_violation, now};

/// Identifier of a conversation. Stored as hyphenated UUID text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConversationId(pub Uuid);

impl ConversationId {
    pub(crate) fn to_db(self) -> String {
        self.0.hyphenated().to_string()
    }

    pub(crate) fn from_db(raw: &str) -> Result<Self> {
        Uuid::from_str(raw)
            .map(Self)
            .map_err(|_| StoreError::Corrupt(format!("invalid conversation id {raw:?}")))
    }
}

impl fmt::Display for ConversationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    pub id: ConversationId,
    pub tenant_id: TenantId,
    pub agent_key: AgentKey,
    pub channel_kind: String,
    pub conversation_key: String,
    pub created_at: DateTime<Utc>,
    /// `None` while the conversation is active.
    pub superseded_at: Option<DateTime<Utc>>,
}

/// Author of a stored message, as in the Messages API. Tool results are
/// `user` messages whose content holds `tool_result` blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageRole {
    User,
    Assistant,
}

impl MessageRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }

    pub(crate) fn from_db(raw: &str) -> Result<Self> {
        match raw {
            "user" => Ok(Self::User),
            "assistant" => Ok(Self::Assistant),
            other => Err(StoreError::Corrupt(format!(
                "unknown message role {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredMessage {
    /// Position in the conversation, starting at 1 and increasing by 1.
    pub seq: u32,
    pub role: MessageRole,
    /// The message content exactly as appended.
    pub content: serde_json::Value,
}

#[derive(sqlx::FromRow)]
struct ConversationRow {
    id: String,
    channel_kind: String,
    conversation_key: String,
    created_at: DateTime<Utc>,
    superseded_at: Option<DateTime<Utc>>,
}

impl ConversationRow {
    fn into_conversation(self, agent: &AgentStore) -> Result<Conversation> {
        Ok(Conversation {
            id: ConversationId::from_db(&self.id)?,
            tenant_id: agent.tenant_id(),
            agent_key: agent.key(),
            channel_kind: self.channel_kind,
            conversation_key: self.conversation_key,
            created_at: self.created_at,
            superseded_at: self.superseded_at,
        })
    }
}

impl AgentStore {
    /// Returns `agent`'s active conversation for the channel conversation key.
    pub async fn active_conversation(
        &self,
        channel_kind: &str,
        conversation_key: &str,
    ) -> Result<Option<Conversation>> {
        let row: Option<ConversationRow> = sqlx::query_as(
            "SELECT id, channel_kind, conversation_key, created_at, superseded_at
             FROM conversations
             WHERE tenant_id = ? AND agent_key = ? AND channel_kind = ? AND conversation_key = ?
               AND superseded_at IS NULL",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(channel_kind)
        .bind(conversation_key)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| r.into_conversation(self)).transpose()
    }

    /// Creates a new, empty active conversation.
    ///
    /// Fails with [`StoreError::Conflict`] if `agent` already has an active
    /// conversation for this key; supersede it first.
    pub async fn create_conversation(
        &self,
        channel_kind: &str,
        conversation_key: &str,
    ) -> Result<Conversation> {
        let conversation = Conversation {
            id: ConversationId(Uuid::new_v4()),
            tenant_id: self.tenant_id(),
            agent_key: self.key(),
            channel_kind: channel_kind.to_owned(),
            conversation_key: conversation_key.to_owned(),
            created_at: now(),
            superseded_at: None,
        };
        let res = sqlx::query(
            "INSERT INTO conversations
                (id, tenant_id, agent_key, channel_kind, conversation_key, created_at, superseded_at)
             VALUES (?, ?, ?, ?, ?, ?, NULL)",
        )
        .bind(conversation.id.to_db())
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(channel_kind)
        .bind(conversation_key)
        .bind(conversation.created_at)
        .execute(&self.pool)
        .await;
        match res {
            Ok(_) => Ok(conversation),
            Err(e) if is_unique_violation(&e) => Err(StoreError::Conflict(format!(
                "agent {} already has an active conversation for {channel_kind}/{conversation_key}",
                self.key()
            ))),
            Err(e) => Err(e.into()),
        }
    }

    /// Returns the active conversation, creating an empty one if none exists.
    pub async fn get_or_create_conversation(
        &self,
        channel_kind: &str,
        conversation_key: &str,
    ) -> Result<Conversation> {
        if let Some(c) = self
            .active_conversation(channel_kind, conversation_key)
            .await?
        {
            return Ok(c);
        }
        match self
            .create_conversation(channel_kind, conversation_key)
            .await
        {
            Ok(c) => Ok(c),
            // Lost a race with a concurrent creator: use theirs.
            Err(StoreError::Conflict(msg)) => self
                .active_conversation(channel_kind, conversation_key)
                .await?
                .ok_or(StoreError::Conflict(msg)),
            Err(e) => Err(e),
        }
    }

    /// Marks `agent`'s conversation as superseded. Returns whether an active
    /// conversation of `agent` was superseded (`false` for an unknown id,
    /// another agent's conversation, or one already superseded).
    pub async fn supersede_conversation(&self, conversation_id: ConversationId) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE conversations SET superseded_at = ?
             WHERE id = ? AND tenant_id = ? AND agent_key = ? AND superseded_at IS NULL",
        )
        .bind(now())
        .bind(conversation_id.to_db())
        .bind(&self.tid)
        .bind(&self.akey)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Moves `agent`'s active conversation to another conversation key of
    /// the same channel kind (e.g. a scheduled run's conversation to the
    /// thread its result was posted in). Returns whether it was moved
    /// (`false` for an unknown id, another agent's or a superseded
    /// conversation). Fails with [`StoreError::Conflict`] if `agent` already
    /// has an active conversation under `conversation_key`.
    pub async fn move_conversation(
        &self,
        conversation_id: ConversationId,
        conversation_key: &str,
    ) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE conversations SET conversation_key = ?
             WHERE id = ? AND tenant_id = ? AND agent_key = ? AND superseded_at IS NULL",
        )
        .bind(conversation_key)
        .bind(conversation_id.to_db())
        .bind(&self.tid)
        .bind(&self.akey)
        .execute(&self.pool)
        .await;
        match res {
            Ok(done) => Ok(done.rows_affected() > 0),
            Err(e) if is_unique_violation(&e) => Err(StoreError::Conflict(format!(
                "agent {} already has an active conversation for key {conversation_key}",
                self.key()
            ))),
            Err(e) => Err(e.into()),
        }
    }

    /// Appends a message to `agent`'s active conversation and returns its
    /// sequence number (1 for the first message).
    ///
    /// The content is stored as its exact `serde_json` serialization. Fails
    /// with [`StoreError::NotFound`] if the conversation does not exist,
    /// belongs to another agent, or has been superseded.
    pub async fn append_message(
        &self,
        conversation_id: ConversationId,
        role: MessageRole,
        content: &serde_json::Value,
    ) -> Result<u32> {
        let content_json = serde_json::to_string(content)
            .map_err(|e| StoreError::InvalidArgument(format!("unserializable content: {e}")))?;
        // A single statement is atomic in SQLite, so the ownership check and
        // the next-seq computation cannot interleave with another append; a
        // concurrent duplicate seq would hit the primary key instead.
        let seq: Option<i64> = sqlx::query_scalar(
            "INSERT INTO messages (conversation_id, tenant_id, agent_key, seq, role, content_json, created_at)
             SELECT c.id, c.tenant_id, c.agent_key,
                    COALESCE((SELECT MAX(m.seq) FROM messages m WHERE m.conversation_id = c.id), 0) + 1,
                    ?, ?, ?
             FROM conversations c
             WHERE c.id = ? AND c.tenant_id = ? AND c.agent_key = ? AND c.superseded_at IS NULL
             RETURNING seq",
        )
        .bind(role.as_str())
        .bind(content_json)
        .bind(now())
        .bind(conversation_id.to_db())
        .bind(&self.tid)
        .bind(&self.akey)
        .fetch_optional(&self.pool)
        .await?;
        let seq = seq.ok_or_else(|| {
            StoreError::NotFound(format!(
                "no active conversation {conversation_id} for agent {}",
                self.key()
            ))
        })?;
        u32::try_from(seq)
            .map_err(|_| StoreError::Corrupt(format!("message seq {seq} out of range")))
    }

    /// Returns the full history of `agent`'s conversation in `seq` order.
    ///
    /// Works for superseded conversations too. Another agent's (or an
    /// unknown) conversation yields an empty history.
    pub async fn conversation_messages(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Vec<StoredMessage>> {
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT m.seq, m.role, m.content_json
             FROM messages m
             WHERE m.conversation_id = ? AND m.tenant_id = ? AND m.agent_key = ?
             ORDER BY m.seq",
        )
        .bind(conversation_id.to_db())
        .bind(&self.tid)
        .bind(&self.akey)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(seq, role, content_json)| {
                Ok(StoredMessage {
                    seq: u32::try_from(seq).map_err(|_| {
                        StoreError::Corrupt(format!("message seq {seq} out of range"))
                    })?,
                    role: MessageRole::from_db(&role)?,
                    content: serde_json::from_str(&content_json).map_err(|e| {
                        StoreError::Corrupt(format!("message {seq} content is not JSON: {e}"))
                    })?,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn content_is_stored_as_exact_serialization() {
        let (store, a) = crate::test_util::agent("a").await;
        let c = a.create_conversation("discord", "t").await.unwrap();
        let content = json!([{"type": "text", "text": "hé \u{1F600}"}, {"b": [1, 2.5, null]}]);
        a.append_message(c.id, MessageRole::User, &content)
            .await
            .unwrap();
        let raw: String = sqlx::query_scalar("SELECT content_json FROM messages")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(raw, serde_json::to_string(&content).unwrap());
        let id: String = sqlx::query_scalar("SELECT id FROM conversations")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(id, c.id.0.hyphenated().to_string());
    }
}
