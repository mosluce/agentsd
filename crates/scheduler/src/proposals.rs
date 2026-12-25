//! Schedule proposals: agents ask, admins decide (agent-schedules design
//! D3).
//!
//! A proposal is validated like a direct change when it is made (cron, time
//! zone, minimum interval, destination, per-agent limit with pending
//! `create` proposals counted), stored as pending for
//! [`PROPOSAL_LIFETIME`], and applied only when an admin approves it:
//! [`ScheduleService::approve`] re-validates and applies it in one store
//! transaction, or marks it failed with the reason. Every decision (also
//! expiry, swept by the scheduler's tick) is broadcast as a
//! [`ProposalEvent`] so the Discord side can update the proposal card and
//! reply in the thread it came from.

use agents_core::{AgentId, AgentSpec, TenantId};
use agents_store::{
    Decision, NewProposal, NewSchedule, ProposalApply, ProposalFailure, ProposalId, ProposalKind,
    ProposalOrigin, ProposalPayload, ProposalStatus, ScheduleChecks, ScheduleProposal,
    ScheduleSnapshot, ScheduleUpdate,
};
use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;

use crate::service::{Validated, merge};
use crate::{
    Actor, ScheduleChanges, ScheduleDelivery, ScheduleDraftInput, ScheduleError, ScheduleService,
};

/// How long a proposal waits for a decision.
pub const PROPOSAL_LIFETIME: Duration = Duration::hours(24);

/// A change an agent proposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleChange {
    Create(ScheduleDraftInput),
    Update {
        id: agents_store::ScheduleId,
        changes: ScheduleChanges,
    },
    Delete {
        id: agents_store::ScheduleId,
    },
    Resume {
        id: agents_store::ScheduleId,
    },
}

/// Where a decision was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecisionSource {
    /// The buttons on the proposal card in Discord.
    Discord,
    /// The console's pending proposals.
    Console,
    /// Nobody decided within [`PROPOSAL_LIFETIME`].
    Expiry,
}

/// A proposal reached a final state. Sent to every subscriber of
/// [`crate::Scheduler::proposal_events`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalEvent {
    pub tenant_id: TenantId,
    /// The agent's tenant-local id (as of the decision).
    pub agent: AgentId,
    /// The proposal in its final state (approved, rejected, failed or
    /// expired), including the origin thread and card message.
    pub proposal: ScheduleProposal,
    pub source: DecisionSource,
    /// For an approved `create`, `update` or `resume`: the schedule's next
    /// run, in its time zone.
    pub next_run_at: Option<DateTime<Tz>>,
}

/// Result of [`ScheduleService::approve`] and [`ScheduleService::reject`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalOutcome {
    /// Approved and applied.
    Approved {
        proposal: ScheduleProposal,
        next_run_at: Option<DateTime<Tz>>,
    },
    Rejected(ScheduleProposal),
    /// Approved, but no longer valid: nothing was changed. The reason is in
    /// [`ScheduleProposal::failure`] (see [`failure_text`]).
    Failed(ScheduleProposal),
    /// It expired before this decision; nothing was changed.
    Expired(ScheduleProposal),
    /// Someone else decided it before (or it expired earlier); `proposal`
    /// shows the final state.
    AlreadyClosed(ScheduleProposal),
}

impl ProposalOutcome {
    pub fn proposal(&self) -> &ScheduleProposal {
        match self {
            Self::Approved { proposal, .. }
            | Self::Rejected(proposal)
            | Self::Failed(proposal)
            | Self::Expired(proposal)
            | Self::AlreadyClosed(proposal) => proposal,
        }
    }
}

/// English text of a stored failure reason (Discord replies; the console
/// localizes the code itself).
pub fn failure_text(failure: ProposalFailure) -> &'static str {
    match failure {
        ProposalFailure::TargetMissing => "the schedule no longer exists",
        ProposalFailure::LimitReached => {
            "the agent already has the maximum number of schedules (pending proposals included)"
        }
        ProposalFailure::ChannelNotBound => "the delivery channel is no longer bound to this agent",
        ProposalFailure::Invalid => "the proposed schedule is no longer valid",
    }
}

impl ScheduleService {
    /// Parses a user-supplied proposal id; malformed ids are "not found".
    pub fn parse_proposal_id(id: &str) -> Result<ProposalId, ScheduleError> {
        id.parse().map_err(|_| ScheduleError::ProposalNotFound)
    }

    /// Records a proposal by an agent run (`actor` must be
    /// [`Actor::Agent`]; its requester becomes the proposal's requester and
    /// the only allowed direct-message recipient). Validated like a direct
    /// change, with pending `create` proposals counted towards the limit.
    /// `origin` is where the proposal card and replies go.
    pub async fn propose(
        &self,
        agent: &AgentId,
        actor: &Actor,
        change: ScheduleChange,
        origin: ProposalOrigin,
    ) -> Result<ScheduleProposal, ScheduleError> {
        let spec = self.agent(agent)?;
        let Actor::Agent { run_id, requester } = actor else {
            return Err(ScheduleError::MemberCannotPropose);
        };
        let (kind, target, payload, checks) = match change {
            ScheduleChange::Create(input) => {
                let v = self.validate(&input, Some(requester), true)?;
                (
                    ProposalKind::Create,
                    None,
                    ProposalPayload {
                        draft: Some(v.settings),
                        before: None,
                    },
                    v.checks,
                )
            }
            ScheduleChange::Update { id, changes } => {
                let current = self.schedule(&spec, id).await?;
                let (input, delivery_changed) = merge(&current, changes);
                let v = self.validate(
                    &input,
                    delivery_changed.then_some(requester.as_str()),
                    false,
                )?;
                let before = snapshot(&current);
                if v.settings == before.settings {
                    return Err(ScheduleError::NothingToChange);
                }
                (
                    ProposalKind::Update,
                    Some(id),
                    ProposalPayload {
                        draft: Some(v.settings),
                        before: Some(before),
                    },
                    v.checks,
                )
            }
            ScheduleChange::Delete { id } => {
                let current = self.schedule(&spec, id).await?;
                (
                    ProposalKind::Delete,
                    Some(id),
                    ProposalPayload {
                        draft: None,
                        before: Some(snapshot(&current)),
                    },
                    ScheduleChecks::default(),
                )
            }
            ScheduleChange::Resume { id } => {
                let current = self.schedule(&spec, id).await?;
                if !current.paused {
                    return Err(ScheduleError::NotPaused);
                }
                self.next_fire(&current)?;
                (
                    ProposalKind::Resume,
                    Some(id),
                    ProposalPayload {
                        draft: None,
                        before: Some(snapshot(&current)),
                    },
                    ScheduleChecks::default(),
                )
            }
        };
        let now = self.inner.clock.now();
        self.store(&spec)
            .create_proposal(
                spec.key,
                NewProposal {
                    kind,
                    target,
                    payload,
                    requested_by: requester.clone(),
                    requested_via_run: run_id.clone(),
                    origin,
                    created_at: now,
                    expires_at: now + PROPOSAL_LIFETIME,
                },
                &checks,
            )
            .await?
            .map_err(ScheduleError::from_check)
    }

    /// One of this tenant's proposals. Proposals of other tenants (and
    /// malformed ids) are [`ScheduleError::ProposalNotFound`].
    pub async fn proposal(&self, id: ProposalId) -> Result<ScheduleProposal, ScheduleError> {
        self.inner
            .store
            .tenant(self.tenant)
            .proposal(id)
            .await?
            .ok_or(ScheduleError::ProposalNotFound)
    }

    /// Pending proposals of `agent` (or of the whole tenant), oldest first.
    pub async fn pending_proposals(
        &self,
        agent: Option<&AgentId>,
    ) -> Result<Vec<ScheduleProposal>, ScheduleError> {
        let key = agent.map(|a| self.agent(a).map(|s| s.key)).transpose()?;
        Ok(self
            .inner
            .store
            .tenant(self.tenant)
            .pending_proposals(key)
            .await?)
    }

    /// Number of the tenant's pending proposals.
    pub async fn count_pending_proposals(&self) -> Result<u64, ScheduleError> {
        Ok(self
            .inner
            .store
            .tenant(self.tenant)
            .count_pending_proposals()
            .await?)
    }

    /// Decided and expired proposals of `agent` (or of the whole tenant)
    /// created at or after `since`, newest first.
    pub async fn proposal_history(
        &self,
        agent: Option<&AgentId>,
        since: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<ScheduleProposal>, ScheduleError> {
        let key = agent.map(|a| self.agent(a).map(|s| s.key)).transpose()?;
        Ok(self
            .inner
            .store
            .tenant(self.tenant)
            .proposal_history(key, since, limit)
            .await?)
    }

    /// Remembers the message id of a proposal's card in its thread.
    pub async fn set_proposal_card(
        &self,
        id: ProposalId,
        message_id: &str,
    ) -> Result<(), ScheduleError> {
        if self
            .inner
            .store
            .tenant(self.tenant)
            .set_proposal_card(id, message_id)
            .await?
        {
            Ok(())
        } else {
            Err(ScheduleError::ProposalNotFound)
        }
    }

    /// The tenant-local id of a proposal's agent.
    pub fn proposal_agent(&self, proposal: &ScheduleProposal) -> Option<AgentId> {
        self.agent_by_key(proposal.agent_key).map(|s| s.id)
    }

    /// Approves a pending proposal by `decided_by` (a Discord user id; the
    /// caller has checked that they are an admin). The proposal is
    /// re-validated (the target still exists, the limit, the destination,
    /// cron and interval) and applied in one transaction; if it is no
    /// longer valid it is marked failed and nothing changes.
    pub async fn approve(
        &self,
        id: ProposalId,
        decided_by: &str,
        source: DecisionSource,
    ) -> Result<ProposalOutcome, ScheduleError> {
        let proposal = self.proposal(id).await?;
        let Some(spec) = self.agent_by_key(proposal.agent_key) else {
            return Err(ScheduleError::ProposalNotFound);
        };
        let now = self.inner.clock.now();
        if proposal.status.is_final() {
            return Ok(ProposalOutcome::AlreadyClosed(proposal));
        }
        if proposal.expires_at <= now {
            return self.expire_one(&spec, proposal, now).await;
        }
        let store = self.store(&spec);
        let prepared = match self.prepare(&spec, &proposal).await {
            Ok(p) => p,
            Err(failure) => {
                let decision = store
                    .fail_proposal(id, decided_by, failure, now)
                    .await?
                    .ok_or(ScheduleError::ProposalNotFound)?;
                return Ok(self.settle(&spec, decision, source, None));
            }
        };
        let decision = store
            .apply_proposal(id, prepared.apply, &prepared.checks, decided_by, now)
            .await?
            .ok_or(ScheduleError::ProposalNotFound)?;
        Ok(self.settle(&spec, decision, source, prepared.next_run_at))
    }

    /// Rejects a pending proposal by `decided_by` (an admin, checked by the
    /// caller). Nothing changes on the schedules.
    pub async fn reject(
        &self,
        id: ProposalId,
        decided_by: &str,
        source: DecisionSource,
    ) -> Result<ProposalOutcome, ScheduleError> {
        let proposal = self.proposal(id).await?;
        let Some(spec) = self.agent_by_key(proposal.agent_key) else {
            return Err(ScheduleError::ProposalNotFound);
        };
        let decision = self
            .store(&spec)
            .reject_proposal(id, decided_by, self.inner.clock.now())
            .await?
            .ok_or(ScheduleError::ProposalNotFound)?;
        Ok(self.settle(&spec, decision, source, None))
    }

    async fn expire_one(
        &self,
        spec: &AgentSpec,
        proposal: ScheduleProposal,
        now: DateTime<Utc>,
    ) -> Result<ProposalOutcome, ScheduleError> {
        let expired = self.store(spec).expire_proposals(spec.key, now).await?;
        let mut outcome = None;
        for p in expired {
            if p.id == proposal.id {
                outcome = Some(ProposalOutcome::Expired(p.clone()));
            }
            self.inner.emit(ProposalEvent {
                tenant_id: self.tenant,
                agent: spec.id.clone(),
                proposal: p,
                source: DecisionSource::Expiry,
                next_run_at: None,
            });
        }
        match outcome {
            Some(o) => Ok(o),
            // Swept concurrently: report the state it ended in.
            None => Ok(ProposalOutcome::AlreadyClosed(
                self.proposal(proposal.id).await?,
            )),
        }
    }

    /// Turns a store decision into an outcome, broadcasting new final states.
    fn settle(
        &self,
        spec: &AgentSpec,
        decision: Decision,
        source: DecisionSource,
        next_run_at: Option<DateTime<Tz>>,
    ) -> ProposalOutcome {
        let (outcome, event_source) = match decision {
            Decision::AlreadyDecided(p) => return ProposalOutcome::AlreadyClosed(p),
            Decision::Expired(p) => (ProposalOutcome::Expired(p), DecisionSource::Expiry),
            Decision::Decided(p) => match p.status {
                ProposalStatus::Approved => (
                    ProposalOutcome::Approved {
                        proposal: p,
                        next_run_at,
                    },
                    source,
                ),
                ProposalStatus::Rejected => (ProposalOutcome::Rejected(p), source),
                ProposalStatus::Expired => (ProposalOutcome::Expired(p), DecisionSource::Expiry),
                ProposalStatus::Failed | ProposalStatus::Pending => {
                    (ProposalOutcome::Failed(p), source)
                }
            },
        };
        let next = match &outcome {
            ProposalOutcome::Approved { next_run_at, .. } => *next_run_at,
            _ => None,
        };
        self.inner.emit(ProposalEvent {
            tenant_id: self.tenant,
            agent: spec.id.clone(),
            proposal: outcome.proposal().clone(),
            source: event_source,
            next_run_at: next,
        });
        outcome
    }

    /// What applying `proposal` would do, from its payload and the current
    /// schedule. Validation failures that do not depend on other rows are
    /// reported here; the rest is checked by the store transaction.
    async fn prepare(
        &self,
        spec: &AgentSpec,
        proposal: &ScheduleProposal,
    ) -> Result<Prepared, ProposalFailure> {
        let from_draft = |limit: bool| -> Result<Validated, ProposalFailure> {
            let draft = proposal
                .payload
                .draft
                .as_ref()
                .ok_or(ProposalFailure::Invalid)?;
            let input = ScheduleDraftInput {
                cron: draft.cron.clone(),
                timezone: draft.timezone.clone(),
                prompt: draft.prompt.clone(),
                delivery: ScheduleDelivery::from_stored(&draft.channel_kind, &draft.channel_key),
            };
            // A direct message may only go to the requester; an update that
            // kept an existing direct message destination is not re-checked.
            let recipient = match (&proposal.payload.before, proposal.kind) {
                (Some(before), ProposalKind::Update)
                    if before.settings.channel_kind == draft.channel_kind
                        && before.settings.channel_key == draft.channel_key =>
                {
                    None
                }
                _ => Some(proposal.requested_by.as_str()),
            };
            self.validate(&input, recipient, limit)
                .map_err(|e| match e {
                    ScheduleError::LimitReached { .. } => ProposalFailure::LimitReached,
                    ScheduleError::ChannelNotBound => ProposalFailure::ChannelNotBound,
                    _ => ProposalFailure::Invalid,
                })
        };
        Ok(match proposal.kind {
            ProposalKind::Create => {
                let v = from_draft(true)?;
                Prepared {
                    next_run_at: Some(v.first),
                    apply: ProposalApply::Create(NewSchedule {
                        cron: v.settings.cron,
                        timezone: v.settings.timezone,
                        prompt: v.settings.prompt,
                        channel_kind: v.settings.channel_kind,
                        channel_key: v.settings.channel_key,
                        next_run_at: v.first.with_timezone(&Utc),
                        created_by: proposal.requested_by.clone(),
                    }),
                    checks: v.checks,
                }
            }
            ProposalKind::Update => {
                let v = from_draft(false)?;
                Prepared {
                    next_run_at: Some(v.first),
                    apply: ProposalApply::Update(ScheduleUpdate {
                        cron: v.settings.cron,
                        timezone: v.settings.timezone,
                        prompt: v.settings.prompt,
                        channel_kind: v.settings.channel_kind,
                        channel_key: v.settings.channel_key,
                        next_run_at: v.first.with_timezone(&Utc),
                    }),
                    checks: v.checks,
                }
            }
            ProposalKind::Delete => Prepared {
                next_run_at: None,
                apply: ProposalApply::Delete,
                checks: ScheduleChecks::default(),
            },
            ProposalKind::Resume => {
                let target = proposal.target.ok_or(ProposalFailure::Invalid)?;
                let schedule = self
                    .schedule(spec, target)
                    .await
                    .map_err(|_| ProposalFailure::TargetMissing)?;
                let next = self
                    .next_fire(&schedule)
                    .map_err(|_| ProposalFailure::Invalid)?;
                Prepared {
                    next_run_at: Some(next),
                    apply: ProposalApply::Resume {
                        next_run_at: next.with_timezone(&Utc),
                    },
                    checks: ScheduleChecks::default(),
                }
            }
        })
    }
}

struct Prepared {
    apply: ProposalApply,
    checks: ScheduleChecks,
    next_run_at: Option<DateTime<Tz>>,
}

fn snapshot(s: &agents_store::Schedule) -> ScheduleSnapshot {
    ScheduleSnapshot {
        settings: agents_store::ScheduleDraft {
            cron: s.cron.clone(),
            timezone: s.timezone.clone(),
            prompt: s.prompt.clone(),
            channel_kind: s.channel_kind.clone(),
            channel_key: s.channel_key.clone(),
        },
        paused: s.paused,
        next_run_at: s.next_run_at,
    }
}

/// Sweeps expired proposals of `agent` (scheduler tick).
pub(crate) async fn expire_due(
    inner: &crate::scheduler::Inner,
    agent: &AgentSpec,
    now: DateTime<Utc>,
) -> Result<usize, agents_store::StoreError> {
    let expired = inner
        .store
        .tenant(agent.tenant_id)
        .expire_proposals(agent.key, now)
        .await?;
    let n = expired.len();
    for p in expired {
        tracing::info!(agent = %agent.id, proposal = %p.id, "schedule proposal expired");
        inner.emit(ProposalEvent {
            tenant_id: agent.tenant_id,
            agent: agent.id.clone(),
            proposal: p,
            source: DecisionSource::Expiry,
            next_run_at: None,
        });
    }
    Ok(n)
}
