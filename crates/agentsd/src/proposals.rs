//! Schedule proposals in Discord (agent-schedules design D5): the bridge
//! between the scheduler's proposals and the Discord adapter's cards.
//!
//! * [`TenantProposals`] is a tenant's [`ProposalDecisions`]: the card
//!   buttons load and decide proposals of that tenant only, through its
//!   [`ScheduleService`].
//! * [`ProposalCards`] posts a new proposal's card in the thread the agent
//!   proposed in ([`ProposalCards::post`]) and, for every decision made in
//!   the console or by expiry ([`ProposalEvent`]), edits the card to its
//!   final state and replies in that thread ([`ProposalCards::run`]).
//!   Decisions made with the card's own buttons already updated the card.
//!
//! Proposals made in a LINE conversation (line-shared-oa D11) get no card:
//! a plain-text notice (kind, agent, prompt excerpt, cron, time zone, next
//! run) with the console link where an admin approves or rejects it is
//! sent into that conversation instead, and decisions from the console and
//! expiry are announced there the same way. Everything sent to LINE uses
//! the `Proposal` purpose (a push is recorded as such). See
//! [`is_line_origin`] for how a proposal's channel is told apart.
//!
//! Card failures are logged (ids only) and never undo a decision: the
//! proposal's state in the database is authoritative.

use std::future::Future;
use std::sync::{Arc, OnceLock};

use agents_channel_discord::proposals::{self, DecidedVia};
use agents_channel_discord::{
    BackendError, ButtonAction, Decided, DiscordApi, DiscordApis, ProposalDecisions, ProposalView,
};
use agents_core::TenantId;
use agents_core::channel::{
    ConversationRef, OutboundContext, OutboundMessage, OutboundPurpose, OutboundTarget,
    TenantChannels,
};
use agents_scheduler::{
    CronSchedule, DecisionSource, ProposalEvent, ProposalOutcome, ScheduleError, ScheduleService,
    Scheduler, failure_text,
};
use agents_store::{ProposalKind, ProposalOrigin, ProposalStatus, ScheduleProposal, Store};
use agents_tenancy::AgentDirectory;
use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, Utc};
use chrono_tz::Tz;
use tokio::sync::broadcast;

use crate::platform::BotChannels;

/// A proposal as its card shows it. `next_run` is the applied schedule's
/// next run (approved proposals); for a pending one it is computed from
/// the proposed settings as of `now`.
pub fn view(
    directory: &AgentDirectory,
    proposal: ScheduleProposal,
    next_run: Option<DateTime<Tz>>,
    now: DateTime<Utc>,
) -> ProposalView {
    let agent = match directory.get_in(proposal.tenant_id, proposal.agent_key) {
        Some(spec) => format!("`{}` ({})", spec.id, spec.name),
        None => "(removed agent)".to_owned(),
    };
    let next_run = match proposal.status {
        ProposalStatus::Approved => next_run.map(|t| t.fixed_offset()),
        ProposalStatus::Pending => pending_next_run(&proposal, now),
        _ => None,
    };
    let failure = proposal.failure.map(|f| failure_text(f).to_owned());
    ProposalView {
        proposal,
        agent,
        next_run,
        failure,
    }
}

/// When the proposed schedule would run next if it were approved now.
fn pending_next_run(p: &ScheduleProposal, now: DateTime<Utc>) -> Option<DateTime<FixedOffset>> {
    let settings = match p.kind {
        ProposalKind::Create | ProposalKind::Update => p.payload.draft.as_ref()?,
        ProposalKind::Resume => &p.payload.before.as_ref()?.settings,
        ProposalKind::Delete => return None,
    };
    let cron = CronSchedule::parse(&settings.cron, &settings.timezone).ok()?;
    cron.next_after(now).map(|t| t.fixed_offset())
}

/// One tenant's proposals for the card buttons.
pub struct TenantProposals {
    service: ScheduleService,
    directory: Arc<AgentDirectory>,
}

impl TenantProposals {
    pub fn new(service: ScheduleService, directory: Arc<AgentDirectory>) -> Self {
        Self { service, directory }
    }

    fn view(&self, p: ScheduleProposal, next: Option<DateTime<Tz>>) -> ProposalView {
        view(&self.directory, p, next, Utc::now())
    }
}

fn backend_error(e: ScheduleError) -> BackendError {
    BackendError(e.to_string())
}

#[async_trait]
impl ProposalDecisions for TenantProposals {
    async fn view(&self, id: &str) -> Result<Option<ProposalView>, BackendError> {
        let Ok(id) = ScheduleService::parse_proposal_id(id) else {
            return Ok(None);
        };
        match self.service.proposal(id).await {
            Ok(p) => Ok(Some(self.view(p, None))),
            Err(ScheduleError::ProposalNotFound) => Ok(None),
            Err(e) => Err(backend_error(e)),
        }
    }

    async fn decide(
        &self,
        id: &str,
        decided_by: &str,
        action: ButtonAction,
    ) -> Result<Decided, BackendError> {
        let Ok(id) = ScheduleService::parse_proposal_id(id) else {
            return Ok(Decided::NotFound);
        };
        let outcome = match action {
            ButtonAction::Approve => {
                self.service
                    .approve(id, decided_by, DecisionSource::Discord)
                    .await
            }
            ButtonAction::Reject => {
                self.service
                    .reject(id, decided_by, DecisionSource::Discord)
                    .await
            }
        };
        Ok(match outcome {
            Ok(ProposalOutcome::Approved {
                proposal,
                next_run_at,
            }) => Decided::Now(self.view(proposal, next_run_at)),
            Ok(
                ProposalOutcome::Rejected(p)
                | ProposalOutcome::Failed(p)
                | ProposalOutcome::Expired(p),
            ) => Decided::Now(self.view(p, None)),
            Ok(ProposalOutcome::AlreadyClosed(p)) => Decided::AlreadyClosed(self.view(p, None)),
            Err(ScheduleError::ProposalNotFound) => Decided::NotFound,
            Err(e) => return Err(backend_error(e)),
        })
    }
}

/// REST access to a tenant's bot (its own, or the shared bot confined to
/// the tenant); no gateway connection is needed (inbound-ingress-split D9).
pub trait TenantApis: Send + Sync {
    fn api(&self, tenant: TenantId) -> Option<Arc<dyn DiscordApi>>;
}

impl TenantApis for BotChannels {
    fn api(&self, tenant: TenantId) -> Option<Arc<dyn DiscordApi>> {
        BotChannels::api(self, tenant)
    }
}

impl TenantApis for DiscordApis {
    fn api(&self, tenant: TenantId) -> Option<Arc<dyn DiscordApi>> {
        DiscordApis::api(self, tenant)
    }
}

/// Characters of the prompt shown in a LINE proposal notice.
pub const LINE_PROMPT_EXCERPT_CHARS: usize = 200;

/// Whether `origin` (where an agent proposed) is a LINE conversation of
/// `tenant`. Proposals do not store the channel kind, so it is told from
/// the ids: a LINE 1:1 conversation's channel is
/// [`agents_channel_line::DM_CHANNEL_KEY`] (`dm`, never a Discord channel
/// id), a LINE group id is `C` (rooms `R`) followed by 32 lowercase hex
/// digits (Discord ids are decimal numbers), and any group the tenant
/// claims counts too.
pub async fn is_line_origin(store: &Store, tenant: TenantId, origin: &ProposalOrigin) -> bool {
    let Some(channel) = origin.channel_id.as_deref() else {
        return false;
    };
    if channel == agents_channel_line::DM_CHANNEL_KEY || looks_like_line_group(channel) {
        return true;
    }
    if channel.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match store.tenant(tenant).line_group_claim(channel).await {
        Ok(claim) => claim.is_some(),
        Err(e) => {
            tracing::warn!(%tenant, error = %e, "cannot look up the LINE group of a proposal");
            false
        }
    }
}

fn looks_like_line_group(id: &str) -> bool {
    let mut chars = id.chars();
    matches!(chars.next(), Some('C' | 'R'))
        && id.len() == 33
        && chars.all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// The conversation a LINE proposal's notices go to.
fn line_conversation(origin: &ProposalOrigin) -> Option<ConversationRef> {
    let channel = origin.channel_id.clone()?;
    let conversation = origin.thread_id.clone().unwrap_or_else(|| channel.clone());
    Some(ConversationRef {
        channel_kind: agents_channel_line::KIND.to_owned(),
        channel_key: channel,
        conversation_key: conversation,
    })
}

/// A plain-text notice as Markdown for the console: every line break kept
/// (hard breaks) and the console link (`decide_url`) as a link.
pub fn console_markdown(text: &str, decide_url: Option<&str>) -> String {
    let mut out = text
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("  \n");
    if let Some(url) = decide_url {
        out.push_str(&format!("\n\n[{url}]({url})"));
    }
    out
}

fn kind_text(kind: ProposalKind) -> (&'static str, &'static str) {
    match kind {
        ProposalKind::Create => ("建立排程", "create a schedule"),
        ProposalKind::Update => ("修改排程", "change a schedule"),
        ProposalKind::Delete => ("刪除排程", "delete a schedule"),
        ProposalKind::Resume => ("恢復排程", "resume a schedule"),
    }
}

fn next_run_plain(next: &DateTime<FixedOffset>) -> String {
    next.format("%Y-%m-%d %H:%M (UTC%:z)").to_string()
}

/// The plain-text notice of a new proposal made in LINE: kind, agent, the
/// first [`LINE_PROMPT_EXCERPT_CHARS`] characters of the prompt, cron, time
/// zone, next run (if approved now) and where to decide it (`decide_url`).
pub fn line_proposal_notice(view: &ProposalView, decide_url: Option<&str>) -> String {
    let p = &view.proposal;
    let (zh, en) = kind_text(p.kind);
    let mut out = format!(
        "排程提案等待管理者核准：{zh}\nA schedule proposal is waiting for an admin's approval: {en}.\nAgent: {}",
        view.agent.replace('`', "")
    );
    let settings = match p.kind {
        ProposalKind::Create | ProposalKind::Update => p.payload.draft.as_ref(),
        ProposalKind::Delete | ProposalKind::Resume => {
            p.payload.before.as_ref().map(|b| &b.settings)
        }
    };
    if let Some(target) = p.target {
        out.push_str(&format!("\nSchedule: {target}"));
    }
    if let Some(d) = settings {
        let prompt: String = d.prompt.chars().take(LINE_PROMPT_EXCERPT_CHARS).collect();
        let more = if d.prompt.chars().count() > LINE_PROMPT_EXCERPT_CHARS {
            "…"
        } else {
            ""
        };
        out.push_str(&format!(
            "\nPrompt: {prompt}{more}\nCron: {}\nTime zone: {}",
            d.cron, d.timezone
        ));
    }
    if let Some(next) = &view.next_run {
        out.push_str(&format!("\nNext run: {}", next_run_plain(next)));
    }
    out.push_str("\n請到 console 核准或拒絕。\nApprove or reject it in the console");
    match decide_url {
        Some(url) => out.push_str(&format!(":\n{url}")),
        None => out.push('.'),
    }
    out
}

/// The LINE announcement of a decision made in the console or by expiry;
/// `None` while pending.
pub fn line_decision_notice(view: &ProposalView) -> Option<String> {
    let p = &view.proposal;
    Some(match p.status {
        ProposalStatus::Pending => return None,
        ProposalStatus::Approved => {
            let mut s =
                "排程提案已核准。\nThe schedule proposal was approved in the console.".to_owned();
            if let Some(next) = &view.next_run {
                s.push_str(&format!(" Next run: {}.", next_run_plain(next)));
            } else if p.kind == ProposalKind::Delete {
                s.push_str(" The schedule was deleted.");
            }
            s
        }
        ProposalStatus::Rejected => "排程提案已被拒絕，沒有任何變更。\nThe schedule proposal was rejected in the console. Nothing was changed.".to_owned(),
        ProposalStatus::Failed => format!(
            "排程提案已核准，但無法套用，沒有任何變更。\nThe schedule proposal was approved, but could not be applied: {}. Nothing was changed.",
            view.failure.as_deref().unwrap_or("it is no longer valid")
        ),
        ProposalStatus::Expired => "排程提案已過期，沒有任何變更。\nThe schedule proposal expired: nobody approved it within 24 hours. Nothing was changed.".to_owned(),
    })
}

/// Posts proposal cards and shows decisions made outside the card.
pub struct ProposalCards {
    scheduler: Scheduler,
    directory: Arc<AgentDirectory>,
    apis: Arc<dyn TenantApis>,
    /// LINE notices ([`ProposalCards::with_line`]); `None`: Discord only.
    line: Option<LineNotices>,
    /// `public_url` without a trailing slash, for console links.
    console_url: OnceLock<String>,
}

/// What LINE notices need: the tenants' channels and the store (to tell
/// LINE origins apart).
struct LineNotices {
    channels: Arc<dyn TenantChannels>,
    store: Store,
}

impl ProposalCards {
    pub fn new(
        scheduler: Scheduler,
        directory: Arc<AgentDirectory>,
        apis: Arc<dyn TenantApis>,
    ) -> Self {
        Self {
            scheduler,
            directory,
            apis,
            line: None,
            console_url: OnceLock::new(),
        }
    }

    /// Sends notices of proposals made in LINE conversations through
    /// `channels` (instead of cards).
    pub fn with_line(mut self, channels: Arc<dyn TenantChannels>, store: Store) -> Self {
        self.line = Some(LineNotices { channels, store });
        self
    }

    /// The console's base URL (`public_url`), linked from LINE notices.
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

    /// The console page where `proposal` is approved or rejected.
    fn decide_url(&self, proposal: &ScheduleProposal) -> Option<String> {
        let base = self.console_url.get()?;
        let spec = self
            .directory
            .get_in(proposal.tenant_id, proposal.agent_key)?;
        Some(format!(
            "{base}/console/w/{}/agents/{}/schedules#proposals",
            proposal.tenant_id, spec.id
        ))
    }

    /// Whether `proposal` was made in a LINE conversation (and LINE notices
    /// are configured). The recorded channel kind decides; proposals made
    /// before it was recorded are told from their ids.
    async fn in_line(&self, proposal: &ScheduleProposal) -> Option<&LineNotices> {
        let line = self.line.as_ref()?;
        if let Some(kind) = proposal.origin.channel_kind.as_deref() {
            return (kind == agents_channel_line::KIND).then_some(line);
        }
        is_line_origin(&line.store, proposal.tenant_id, &proposal.origin)
            .await
            .then_some(line)
    }

    /// Whether `proposal` was made in a console session (console-webchat
    /// D10), with the channels to notify it through.
    fn in_console(&self, proposal: &ScheduleProposal) -> Option<&LineNotices> {
        let notices = self.line.as_ref()?;
        (proposal.origin.channel_kind.as_deref() == Some(agents_channel_console::KIND))
            .then_some(notices)
    }

    /// Sends `text` (Markdown) into the console session `proposal` was made
    /// in.
    async fn send_console(
        &self,
        notices: &LineNotices,
        proposal: &ScheduleProposal,
        text: String,
        purpose: OutboundPurpose,
    ) -> Result<(), String> {
        let channel = proposal
            .origin
            .channel_id
            .clone()
            .ok_or_else(|| "the proposal has no conversation".to_owned())?;
        let conversation = ConversationRef {
            channel_kind: agents_channel_console::KIND.to_owned(),
            conversation_key: proposal
                .origin
                .thread_id
                .clone()
                .unwrap_or_else(|| channel.clone()),
            channel_key: channel,
        };
        let adapter = notices
            .channels
            .channel(proposal.tenant_id, agents_channel_console::KIND)
            .ok_or_else(|| "the console channel is not available".to_owned())?;
        adapter
            .send_with(
                OutboundTarget::Conversation(conversation),
                OutboundMessage { text },
                OutboundContext {
                    purpose,
                    agent: Some(proposal.agent_key),
                },
            )
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// The notice of a new proposal made in a console session: the same
    /// text as LINE's, as Markdown, with a link to decide it.
    pub async fn post_console_notice(&self, proposal: &ScheduleProposal) -> Result<(), String> {
        let notices = self
            .in_console(proposal)
            .ok_or_else(|| "not a console proposal".to_owned())?;
        let view = view(&self.directory, proposal.clone(), None, Utc::now());
        let text = console_markdown(
            &line_proposal_notice(&view, None),
            self.decide_url(proposal).as_deref(),
        );
        self.send_console(notices, proposal, text, OutboundPurpose::Proposal)
            .await
    }

    /// Sends `text` into the LINE conversation `proposal` was made in.
    async fn send_line(
        &self,
        line: &LineNotices,
        proposal: &ScheduleProposal,
        text: String,
    ) -> Result<(), String> {
        let conversation = line_conversation(&proposal.origin)
            .ok_or_else(|| "the proposal has no conversation".to_owned())?;
        let channel = line
            .channels
            .channel(proposal.tenant_id, agents_channel_line::KIND)
            .ok_or_else(|| "LINE is not available".to_owned())?;
        channel
            .send_with(
                OutboundTarget::Conversation(conversation),
                OutboundMessage { text },
                OutboundContext {
                    purpose: OutboundPurpose::Proposal,
                    agent: Some(proposal.agent_key),
                },
            )
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// The notice of a new proposal made in LINE (no card, no buttons).
    pub async fn post_line_notice(&self, proposal: &ScheduleProposal) -> Result<(), String> {
        let line = self
            .line
            .as_ref()
            .ok_or_else(|| "LINE notices are not configured".to_owned())?;
        let view = view(&self.directory, proposal.clone(), None, Utc::now());
        let text = line_proposal_notice(&view, self.decide_url(proposal).as_deref());
        self.send_line(line, proposal, text).await
    }

    /// Posts the card of a new (pending) proposal in the thread it was made
    /// in and stores the card's message id on it. Call this right after
    /// [`ScheduleService::propose`]. A failure is returned (and nothing is
    /// stored); the proposal stays pending and can still be decided in the
    /// console.
    pub async fn post(&self, proposal: &ScheduleProposal) -> Result<String, String> {
        let tenant = proposal.tenant_id;
        let api = self
            .apis
            .api(tenant)
            .ok_or_else(|| "the workspace's bot is not connected".to_owned())?;
        let view = view(&self.directory, proposal.clone(), None, Utc::now());
        let message = proposals::post_card(&*api, &view)
            .await
            .map_err(|e| e.to_string())?;
        self.scheduler
            .service(tenant)
            .set_proposal_card(proposal.id, &message)
            .await
            .map_err(|e| e.to_string())?;
        Ok(message)
    }

    /// Shows a decision in Discord: decisions from the console and expiry
    /// edit the card and reply in the proposal's thread; decisions made
    /// with the card's buttons are already shown.
    pub async fn on_event(&self, event: &ProposalEvent) {
        let p = &event.proposal;
        if let Some(notices) = self.in_console(p) {
            // Console sessions have no buttons: every decision is announced.
            let view = view(&self.directory, p.clone(), event.next_run_at, Utc::now());
            if let Some(text) = line_decision_notice(&view)
                && let Err(e) = self
                    .send_console(
                        notices,
                        p,
                        console_markdown(&text, None),
                        OutboundPurpose::Notice,
                    )
                    .await
            {
                tracing::warn!(
                    tenant_id = %event.tenant_id,
                    proposal = %p.id,
                    error = %e,
                    "cannot announce a schedule proposal decision in the console"
                );
            }
            return;
        }
        if let Some(line) = self.in_line(p).await {
            // LINE proposals have no buttons: every decision is announced.
            let view = view(&self.directory, p.clone(), event.next_run_at, Utc::now());
            if let Some(text) = line_decision_notice(&view)
                && let Err(e) = self.send_line(line, p, text).await
            {
                tracing::warn!(
                    tenant_id = %event.tenant_id,
                    proposal = %p.id,
                    error = %e,
                    "cannot announce a schedule proposal decision in LINE"
                );
            }
            return;
        }
        let via = match event.source {
            DecisionSource::Discord => return,
            DecisionSource::Console => DecidedVia::Console,
            DecisionSource::Expiry => DecidedVia::Expiry,
        };
        if proposals::card_channel(p).is_none() {
            return;
        }
        let Some(api) = self.apis.api(event.tenant_id) else {
            tracing::warn!(
                tenant_id = %event.tenant_id,
                proposal = %p.id,
                "cannot show a schedule proposal decision: the workspace's bot is not connected"
            );
            return;
        };
        let view = view(&self.directory, p.clone(), event.next_run_at, Utc::now());
        if let Err(e) = proposals::show_decision(&*api, &view, via).await {
            tracing::warn!(
                tenant_id = %event.tenant_id,
                proposal = %p.id,
                error = %e,
                "cannot update a schedule proposal card"
            );
        }
    }

    /// Shows every decision broadcast on `events` until `stop` resolves.
    /// Subscribe (`Scheduler::proposal_events`) before the scheduler and
    /// the console start, so no decision is missed.
    pub async fn run(
        self: Arc<Self>,
        mut events: broadcast::Receiver<ProposalEvent>,
        stop: impl Future<Output = ()>,
    ) {
        tokio::pin!(stop);
        loop {
            tokio::select! {
                () = &mut stop => return,
                ev = events.recv() => match ev {
                    Ok(ev) => self.on_event(&ev).await,
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(missed = n, "schedule proposal cards fell behind; some cards were not updated");
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    }
}

#[async_trait::async_trait]
impl crate::schedule_tools::ProposalCards for ProposalCards {
    async fn proposal_created(&self, agent: &agents_core::AgentSpec, proposal: &ScheduleProposal) {
        if self.in_console(proposal).is_some() {
            if let Err(e) = self.post_console_notice(proposal).await {
                // The proposal stays pending and can still be decided in the console.
                tracing::warn!(agent = %agent.id, proposal = %proposal.id, error = %e, "cannot send the proposal notice to the console");
            }
            return;
        }
        if self.in_line(proposal).await.is_some() {
            if let Err(e) = self.post_line_notice(proposal).await {
                // The proposal stays pending and can still be decided in the console.
                tracing::warn!(agent = %agent.id, proposal = %proposal.id, error = %e, "cannot send the proposal notice to LINE");
            }
            return;
        }
        if let Err(e) = self.post(proposal).await {
            // The proposal stays pending and can still be decided in the console.
            tracing::warn!(agent = %agent.id, proposal = %proposal.id, error = %e, "cannot post the proposal card");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(channel: &str, thread: &str) -> ProposalOrigin {
        ProposalOrigin {
            guild_id: None,
            channel_id: Some(channel.to_owned()),
            thread_id: Some(thread.to_owned()),
            channel_kind: None,
        }
    }

    #[tokio::test]
    async fn line_origins_are_told_apart_from_discord() {
        let store = Store::open_in_memory().await.unwrap();
        let tenant = TenantId::random();
        let group = format!("C{}", "0123456789abcdef".repeat(2));
        assert!(is_line_origin(&store, tenant, &origin(&group, &group)).await);
        assert!(is_line_origin(&store, tenant, &origin("dm", "4242")).await);
        for discord in ["123456789012345678", "ch-alpha"] {
            assert!(
                !is_line_origin(&store, tenant, &origin(discord, "1")).await,
                "{discord}"
            );
        }
        // Uppercase hex or a wrong length is not a LINE id.
        assert!(!looks_like_line_group(&format!(
            "C{}",
            "0123456789ABCDEF".repeat(2)
        )));
        assert!(!looks_like_line_group("C123"));
        assert!(!is_line_origin(&store, tenant, &ProposalOrigin::default()).await);
    }
}
