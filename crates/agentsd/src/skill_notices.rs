//! Skill change notices (skill-direct-apply D6).
//!
//! After a skill was created, updated, deleted or restored in chat
//! (`skill_write`, `skill_revert`), every owner of the tenant except the
//! one who made the change (so every owner, when a guest of an `auto` LINE
//! group made it: their `line:` id never matches an owner's, and the notice
//! marks them as not a workspace member; line-group-skill-edit-mode D3)
//! gets a direct message: through Discord, and
//! through LINE for owners with a linked LINE account. It says what was
//! done to which skill of which agent, by whom and where, what changed and
//! links the skill's history in the console. Nothing is posted in the
//! conversation the change was made in (the agent's own reply says it),
//! and changes made in the console are never announced.
//!
//! Everything is sent with [`OutboundPurpose::Proposal`], so a LINE push
//! never takes a group's or chat's reply token (kept for the run's answer)
//! and is recorded as a notice push. Failures are logged with ids only and
//! never touch the change: it is already in effect and recorded.

use std::sync::{Arc, OnceLock};

use agents_core::channel::{
    ConversationRef, OutboundContext, OutboundMessage, OutboundPurpose, OutboundTarget,
    TenantChannels,
};
use agents_core::{AgentSpec, TenantId, TenantRole};
use agents_store::{
    IdentityKind, PersonId, SkillChatSource, SkillRevision, SkillRevisionAction, Store,
};
use agents_tenancy::AgentDirectory;
use async_trait::async_trait;

use crate::schedule_tools::ChatOrigin;
use crate::skill_tools::{SkillChangeNotices, change_summary, is_guest_revision};

/// Channel kind of owners' Discord direct messages.
const DISCORD: &str = agents_channel_discord::KIND;
/// Channel kind of owners' LINE pushes.
const LINE: &str = agents_channel_line::KIND;
/// Characters of change summary in a notice.
pub const NOTICE_DIFF_CHARS: usize = 1500;

/// Sends skill change notices through the tenants' channels.
pub struct SkillNotifier {
    store: Store,
    directory: Arc<AgentDirectory>,
    channels: Arc<dyn TenantChannels>,
    /// `public_url` without a trailing slash, for console links.
    console_url: OnceLock<String>,
}

fn action_text(action: SkillRevisionAction) -> (&'static str, &'static str) {
    match action {
        SkillRevisionAction::Create => ("新增了技能", "created skill"),
        SkillRevisionAction::Update => ("修改了技能", "updated skill"),
        SkillRevisionAction::Delete => ("刪除了技能", "deleted skill"),
        SkillRevisionAction::Restore | SkillRevisionAction::Baseline => {
            ("復原了技能", "restored skill")
        }
    }
}

/// The direct message to an owner about `revision`. `agent` and `origin`
/// are already described for people.
pub fn owner_notice(
    revision: &SkillRevision,
    agent: &str,
    origin: &str,
    url: Option<&str>,
) -> String {
    let (zh, en) = action_text(revision.action);
    let name = revision.skill_name();
    let actor = match revision.actor_name.as_deref() {
        Some(n) if !n.trim().is_empty() => format!("{n} ({})", revision.actor_id),
        _ => revision.actor_id.clone(),
    };
    // A guest of an `auto` LINE group is marked as not a workspace member
    // right after their name (line-group-skill-edit-mode D3).
    let guest = is_guest_revision(revision);
    let (zh_actor, en_actor) = if guest {
        (
            format!("{actor}（非工作區成員）"),
            format!("{actor} (not a workspace member)"),
        )
    } else {
        (actor.clone(), actor.clone())
    };
    let role = match revision.actor_role {
        Some(r) => format!(", {}", r.as_str()),
        None if guest => ", group member (not a workspace member)".to_owned(),
        None => String::new(),
    };
    let mut out = format!(
        "{zh_actor} 在聊天中{zh}「{name}」，已立即生效。\n{en_actor} {en} \"{name}\" in chat; it is already in effect.\nAgent: {agent}\nBy: {actor}{role}, {origin}"
    );
    if let Some(from) = revision.restored_from {
        out.push_str(&format!("\nRestored from revision {from}"));
    }
    let summary = change_summary(revision, NOTICE_DIFF_CHARS);
    if !summary.is_empty() {
        out.push_str(&format!("\n變動 / Change:\n{summary}"));
    }
    out.push_str("\n可以在 console 查看歷史並復原。\nSee the history and undo it in the console");
    match url {
        Some(url) => out.push_str(&format!(":\n{url}")),
        None => out.push('.'),
    }
    out
}

/// The console page of a skill's history, opened on `revision` compared
/// with the one before it.
pub fn skill_history_url(
    console_base: &str,
    tenant: TenantId,
    agent: &AgentSpec,
    revision: &SkillRevision,
) -> String {
    format!(
        "{console_base}/console/w/{tenant}/agents/{}/skills/{}/history?to={}#skill-compare",
        agent.id, revision.skill_id, revision.id
    )
}

fn context(revision: &SkillRevision) -> OutboundContext {
    OutboundContext {
        purpose: OutboundPurpose::Proposal,
        agent: Some(revision.agent_key),
    }
}

impl SkillNotifier {
    pub fn new(
        store: Store,
        directory: Arc<AgentDirectory>,
        channels: Arc<dyn TenantChannels>,
    ) -> Self {
        Self {
            store,
            directory,
            channels,
            console_url: OnceLock::new(),
        }
    }

    /// The console's base URL (`public_url`), linked from the notices.
    /// Only the first call takes effect.
    pub fn set_console_url(&self, url: &str) {
        if self
            .console_url
            .set(crate::line::console_base(url))
            .is_err()
        {
            tracing::debug!("console URL already set");
        }
    }

    /// The console page of `revision`'s skill history.
    pub fn history_url(&self, revision: &SkillRevision) -> Option<String> {
        let base = self.console_url.get()?;
        let spec = self
            .directory
            .get_in(revision.tenant_id, revision.agent_key)?;
        Some(skill_history_url(base, revision.tenant_id, &spec, revision))
    }

    fn agent_label(&self, revision: &SkillRevision) -> String {
        match self
            .directory
            .get_in(revision.tenant_id, revision.agent_key)
        {
            Some(spec) => format!("{} ({})", spec.id, spec.name),
            None => "(removed agent)".to_owned(),
        }
    }

    /// Where the change was made, for owners: the channel kind and the
    /// LINE group's name (cheap: the claim is in the store), else ids.
    async fn origin_label(&self, tenant: TenantId, chat: &SkillChatSource, direct: bool) -> String {
        let channel = chat.channel_id.as_deref().unwrap_or("?");
        if chat.channel_kind == LINE {
            if channel == agents_channel_line::DM_CHANNEL_KEY {
                return "LINE 1:1 chat".to_owned();
            }
            let name = match self.store.tenant(tenant).line_group_claim(channel).await {
                Ok(claim) => claim.map(|c| c.group_name),
                Err(e) => {
                    tracing::debug!(%tenant, error = %e, "cannot read the LINE group name");
                    None
                }
            };
            return match name {
                Some(n) if !n.trim().is_empty() => format!("LINE group \"{n}\""),
                _ => format!("LINE group {channel}"),
            };
        }
        if chat.channel_kind == agents_store::CONSOLE_CHANNEL_KIND && !direct {
            let name = match self.store.tenant(tenant).console_thread(channel).await {
                Ok(thread) => thread.and_then(|t| t.name),
                Err(e) => {
                    tracing::debug!(%tenant, error = %e, "cannot read the console session name");
                    None
                }
            };
            return match name {
                Some(n) => format!("Console session \"{n}\""),
                None => "Console session".to_owned(),
            };
        }
        if direct {
            return format!("{} direct message", kind_label(&chat.channel_kind));
        }
        let mut s = format!("{} channel {channel}", kind_label(&chat.channel_kind));
        if let Some(thread) = chat.thread_id.as_deref().filter(|t| *t != channel) {
            s.push_str(&format!(", thread {thread}"));
        }
        s
    }

    async fn send(
        &self,
        revision: &SkillRevision,
        kind: &str,
        target: OutboundTarget,
        text: String,
    ) -> Result<(), String> {
        let channel = self
            .channels
            .channel(revision.tenant_id, kind)
            .ok_or_else(|| format!("no {kind} channel is available for the workspace"))?;
        channel
            .send_with(target, OutboundMessage { text }, context(revision))
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Tells every owner except the actor about a change made in chat
    /// (`direct`: in an owner's direct message). Failures are logged only.
    /// Returns how many messages were sent.
    pub async fn skill_changed(&self, revision: &SkillRevision, direct: bool) -> usize {
        let tenant = self.store.tenant(revision.tenant_id);
        let owners = match tenant.members().await {
            Ok(members) => members
                .into_iter()
                .filter(|m| m.role == TenantRole::Owner && m.user_id != revision.actor_id)
                .map(|m| m.user_id)
                .collect::<Vec<_>>(),
            Err(e) => {
                tracing::warn!(tenant = %revision.tenant_id, revision = %revision.id, error = %e, "cannot list the workspace owners for a skill change notice");
                return 0;
            }
        };
        if owners.is_empty() {
            return 0;
        }
        let origin = match &revision.chat {
            Some(chat) => self.origin_label(revision.tenant_id, chat, direct).await,
            None => "console".to_owned(),
        };
        let text = owner_notice(
            revision,
            &self.agent_label(revision),
            &origin,
            self.history_url(revision).as_deref(),
        );
        let accounts = self.store.accounts();
        let mut sent = 0;
        for owner in owners {
            let mut reached = false;
            let person = PersonId::from_stored(owner.as_str());
            // Discord: the owner's Discord identity, never the person id
            // (console-line-login D1); none bound, no Discord message.
            match accounts.identity_of(&person, IdentityKind::Discord).await {
                Ok(Some(discord)) => {
                    let dm = OutboundTarget::DirectMessage {
                        channel_kind: DISCORD.to_owned(),
                        user_id: discord.ext_id,
                    };
                    match self.send(revision, DISCORD, dm, text.clone()).await {
                        Ok(()) => {
                            sent += 1;
                            reached = true;
                        }
                        Err(e) => {
                            tracing::warn!(tenant = %revision.tenant_id, revision = %revision.id, owner = %owner, error = %e, "cannot send the skill change notice to an owner on Discord");
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(tenant = %revision.tenant_id, revision = %revision.id, owner = %owner, error = %e, "cannot look up an owner's Discord identity");
                }
            }
            // LINE: the person's 1:1 chat (the adapter finds their LINE id).
            match accounts.identity_of(&person, IdentityKind::Line).await {
                Ok(Some(_)) => {
                    let push = OutboundTarget::Conversation(ConversationRef {
                        channel_kind: LINE.to_owned(),
                        channel_key: agents_channel_line::DM_CHANNEL_KEY.to_owned(),
                        conversation_key: owner.clone(),
                    });
                    match self.send(revision, LINE, push, text.clone()).await {
                        Ok(()) => {
                            sent += 1;
                            reached = true;
                        }
                        Err(e) => {
                            tracing::warn!(tenant = %revision.tenant_id, revision = %revision.id, owner = %owner, error = %e, "cannot send the skill change notice to an owner on LINE");
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(tenant = %revision.tenant_id, revision = %revision.id, owner = %owner, error = %e, "cannot look up an owner's LINE identity");
                }
            }
            if !reached {
                tracing::warn!(tenant = %revision.tenant_id, revision = %revision.id, owner = %owner, "no skill change notice reached an owner");
            }
        }
        sent
    }
}

fn kind_label(kind: &str) -> String {
    match kind {
        DISCORD => "Discord".to_owned(),
        LINE => "LINE".to_owned(),
        agents_store::CONSOLE_CHANNEL_KIND => "Console".to_owned(),
        other => other.to_owned(),
    }
}

#[async_trait]
impl SkillChangeNotices for SkillNotifier {
    async fn skill_changed(
        &self,
        _agent: &AgentSpec,
        revision: &SkillRevision,
        origin: &ChatOrigin,
    ) {
        SkillNotifier::skill_changed(self, revision, origin.is_direct()).await;
    }
}
