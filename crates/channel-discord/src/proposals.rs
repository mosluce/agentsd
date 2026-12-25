//! Schedule proposal cards and their Approve / Reject buttons
//! (agent-schedules design D5).
//!
//! * [`render_card`] turns a proposal into a [`ProposalCard`] (an embed with
//!   the kind, the full prompt, cron, time zone, delivery, next run and, for
//!   changes, the values before and after), with buttons while it is
//!   pending.
//! * [`post_card`] posts it in the thread the agent proposed in;
//!   [`show_decision`] edits it to its final state and, for decisions made
//!   elsewhere (console, expiry), replies in that thread.
//! * [`ProposalButtons`] handles a press of a card button for the tenant
//!   whose bot received it: in a guild only the tenant's admins (the same
//!   rule as the management commands) may decide, in an owner's direct
//!   messages only the tenant's owners; everyone else gets an ephemeral "no
//!   permission" reply and nothing changes.
//!
//! This crate does not depend on the scheduler: the platform implements
//! [`ProposalDecisions`] on top of it and builds the [`ProposalView`]s.

use std::sync::Arc;

use agents_core::channel::ChannelError;
use agents_store::{ProposalKind, ProposalStatus, ScheduleDraft, ScheduleProposal};
use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, Utc};

use crate::access::{Invoker, TenantAccess};
use crate::api::DiscordApi;
use crate::backend::BackendError;

/// Prefix of the buttons' `custom_id`:
/// `schedule-proposal:<proposal id>:approve|reject`.
pub const CUSTOM_ID_PREFIX: &str = "schedule-proposal";

/// Ephemeral reply to a button press by someone who is not an admin.
pub const NO_PERMISSION: &str =
    "You don't have permission to decide schedule proposals. Ask a workspace admin.";
/// Ephemeral reply when the proposal does not exist (in this workspace).
pub const PROPOSAL_NOT_FOUND: &str = "This schedule proposal no longer exists.";
const BACKEND_FAILED: &str = "Something went wrong; please try again later.";

/// Discord limits: embed description and field values.
const DESCRIPTION_LIMIT: usize = 4096;
const FIELD_LIMIT: usize = 1024;
/// Room left in the description for the prompt(s) after headings, fences
/// and the truncation note.
const PROMPT_BUDGET: usize = 3800;

const COLOR_PENDING: u32 = 0x5865F2;
const COLOR_APPROVED: u32 = 0x57F287;
const COLOR_DECLINED: u32 = 0xED4245;
const COLOR_EXPIRED: u32 = 0x99AAB5;

/// What a button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ButtonAction {
    Approve,
    Reject,
}

impl ButtonAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Reject => "reject",
        }
    }
}

/// `custom_id` of a proposal button.
pub fn custom_id(proposal_id: &str, action: ButtonAction) -> String {
    format!("{CUSTOM_ID_PREFIX}:{proposal_id}:{}", action.as_str())
}

/// Parses a proposal button's `custom_id` into the (unchecked) proposal id
/// and the action; `None` for any other component.
pub fn parse_custom_id(custom_id: &str) -> Option<(&str, ButtonAction)> {
    let rest = custom_id
        .strip_prefix(CUSTOM_ID_PREFIX)?
        .strip_prefix(':')?;
    let (id, action) = rest.rsplit_once(':')?;
    let action = match action {
        "approve" => ButtonAction::Approve,
        "reject" => ButtonAction::Reject,
        _ => return None,
    };
    (!id.is_empty() && !id.contains(':')).then_some((id, action))
}

/// A proposal as the card shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalView {
    pub proposal: ScheduleProposal,
    /// How the card names the agent, e.g. `` `alpha` (Alpha Bot) ``.
    pub agent: String,
    /// Pending: the next run if it were approved now. Approved: the next
    /// run of the schedule. In the schedule's time zone.
    pub next_run: Option<DateTime<FixedOffset>>,
    /// Why an approved proposal could not be applied (status failed).
    pub failure: Option<String>,
}

/// One embed field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardField {
    pub name: String,
    pub value: String,
    pub inline: bool,
}

/// A button on the card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardButton {
    pub custom_id: String,
    pub label: String,
    pub action: ButtonAction,
}

/// A proposal card: one embed plus, while pending, the two buttons. Sent
/// and edited through [`DiscordApi::send_card`] / [`DiscordApi::edit_card`];
/// an empty `buttons` removes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalCard {
    pub title: String,
    pub description: String,
    pub color: u32,
    pub fields: Vec<CardField>,
    pub footer: String,
    pub buttons: Vec<CardButton>,
}

impl ProposalCard {
    /// The field named `name`, if any (tests and logs).
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.value.as_str())
    }
}

fn kind_title(kind: ProposalKind) -> &'static str {
    match kind {
        ProposalKind::Create => "Schedule proposal: new schedule",
        ProposalKind::Update => "Schedule proposal: change a schedule",
        ProposalKind::Delete => "Schedule proposal: delete a schedule",
        ProposalKind::Resume => "Schedule proposal: resume a schedule",
    }
}

/// Where results go, as a Discord mention.
pub fn delivery_text(channel_kind: &str, channel_key: &str) -> String {
    let dm_kind = format!("{}_dm", crate::KIND);
    if channel_kind == crate::KIND {
        format!("<#{channel_key}>")
    } else if channel_kind == dm_kind {
        format!("Direct message to <@{channel_key}>")
    } else {
        format!("{channel_kind}:{channel_key}")
    }
}

/// `<t:…:f>`: shown in each viewer's own time zone.
fn discord_time(t: DateTime<Utc>) -> String {
    format!("<t:{}:f>", t.timestamp())
}

fn next_run_text(next: &DateTime<FixedOffset>, timezone: &str) -> String {
    format!(
        "{} ({timezone}) · <t:{}:R>",
        next.format("%Y-%m-%d %H:%M"),
        next.timestamp()
    )
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        let mut s: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

/// A value in inline code; backticks inside would end it early.
fn code(value: &str) -> String {
    format!("`{}`", value.replace('`', "ˋ"))
}

/// A value, or `old → new` when a change proposal changes it.
fn compare(before: Option<&str>, after: &str, fmt: impl Fn(&str) -> String) -> String {
    match before {
        Some(b) if b != after => format!("{} → {}", fmt(b), fmt(after)),
        _ => fmt(after),
    }
}

/// The prompt in a fenced block, so its Markdown is shown as typed (and
/// cannot imitate the card's own text).
fn fenced(prompt: &str, max_chars: usize) -> (String, bool) {
    let escaped = prompt.replace("```", "`\u{200b}``");
    let truncated = escaped.chars().count() > max_chars;
    (
        format!("```\n{}\n```", clip(&escaped, max_chars)),
        truncated,
    )
}

fn status_text(view: &ProposalView) -> String {
    let p = &view.proposal;
    let who = p
        .decided_by
        .as_deref()
        .map_or_else(|| "someone".to_owned(), |u| format!("<@{u}>"));
    let when = p.decided_at.map(discord_time).unwrap_or_default();
    match p.status {
        ProposalStatus::Pending => format!(
            "Waiting for an admin to approve or reject · expires <t:{}:R>",
            p.expires_at.timestamp()
        ),
        ProposalStatus::Approved => format!("Approved by {who} · {when}"),
        ProposalStatus::Rejected => format!("Rejected by {who} · {when}"),
        ProposalStatus::Failed => format!(
            "Approved by {who} · {when}, but not applied: {}",
            view.failure.as_deref().unwrap_or("it is no longer valid")
        ),
        ProposalStatus::Expired => format!("Expired without a decision · {when}"),
    }
}

fn status_color(status: ProposalStatus) -> u32 {
    match status {
        ProposalStatus::Pending => COLOR_PENDING,
        ProposalStatus::Approved => COLOR_APPROVED,
        ProposalStatus::Rejected | ProposalStatus::Failed => COLOR_DECLINED,
        ProposalStatus::Expired => COLOR_EXPIRED,
    }
}

/// The card of a proposal in its current state.
pub fn render_card(view: &ProposalView) -> ProposalCard {
    let p = &view.proposal;
    let before = p.payload.before.as_ref().map(|b| &b.settings);
    // `create` / `update`: the proposed settings; `delete` / `resume`: the
    // schedule as it was.
    let shown: Option<&ScheduleDraft> = p.payload.draft.as_ref().or(before);
    let compared = if p.kind == ProposalKind::Update {
        before
    } else {
        None
    };

    let mut fields = vec![CardField {
        name: "Agent".into(),
        value: clip(&view.agent, FIELD_LIMIT),
        inline: true,
    }];
    fields.push(CardField {
        name: "Requested by".into(),
        value: format!("<@{}>", p.requested_by),
        inline: true,
    });
    if let Some(target) = p.target {
        fields.push(CardField {
            name: "Schedule".into(),
            value: code(&target.to_string()),
            inline: false,
        });
    }

    let mut description = String::new();
    if let Some(s) = shown {
        fields.push(CardField {
            name: "Cron".into(),
            value: clip(
                &compare(compared.map(|b| b.cron.as_str()), &s.cron, code),
                FIELD_LIMIT,
            ),
            inline: true,
        });
        fields.push(CardField {
            name: "Time zone".into(),
            value: clip(
                &compare(compared.map(|b| b.timezone.as_str()), &s.timezone, |v| {
                    v.to_owned()
                }),
                FIELD_LIMIT,
            ),
            inline: true,
        });
        let delivery = match compared {
            Some(b)
                if (b.channel_kind.as_str(), b.channel_key.as_str())
                    != (s.channel_kind.as_str(), s.channel_key.as_str()) =>
            {
                format!(
                    "{} → {}",
                    delivery_text(&b.channel_kind, &b.channel_key),
                    delivery_text(&s.channel_kind, &s.channel_key)
                )
            }
            _ => delivery_text(&s.channel_kind, &s.channel_key),
        };
        fields.push(CardField {
            name: "Delivery".into(),
            value: clip(&delivery, FIELD_LIMIT),
            inline: false,
        });
        if p.kind == ProposalKind::Resume {
            fields.push(CardField {
                name: "State".into(),
                value: "paused → active".into(),
                inline: true,
            });
        }

        let truncated = match compared {
            Some(b) if b.prompt != s.prompt => {
                let (old, t1) = fenced(&b.prompt, PROMPT_BUDGET / 2);
                let (new, t2) = fenced(&s.prompt, PROMPT_BUDGET / 2);
                description = format!("**Prompt before**\n{old}\n**Prompt after**\n{new}");
                t1 || t2
            }
            _ => {
                let (prompt, t) = fenced(&s.prompt, PROMPT_BUDGET);
                description = format!("**Prompt**\n{prompt}");
                t
            }
        };
        if truncated {
            description.push_str(
                "\n*The prompt is too long for Discord and was shortened here; \
                 the full prompt is shown in the console.*",
            );
        }
    }

    let show_next = matches!(p.status, ProposalStatus::Pending | ProposalStatus::Approved)
        && p.kind != ProposalKind::Delete;
    if let (true, Some(next), Some(s)) = (show_next, view.next_run.as_ref(), shown) {
        fields.push(CardField {
            name: "Next run".into(),
            value: next_run_text(next, &s.timezone),
            inline: false,
        });
    }
    fields.push(CardField {
        name: "Status".into(),
        value: clip(&status_text(view), FIELD_LIMIT),
        inline: false,
    });

    let buttons = if p.status == ProposalStatus::Pending {
        let id = p.id.to_string();
        vec![
            CardButton {
                custom_id: custom_id(&id, ButtonAction::Approve),
                label: "Approve".into(),
                action: ButtonAction::Approve,
            },
            CardButton {
                custom_id: custom_id(&id, ButtonAction::Reject),
                label: "Reject".into(),
                action: ButtonAction::Reject,
            },
        ]
    } else {
        Vec::new()
    };

    ProposalCard {
        title: kind_title(p.kind).into(),
        description: clip(&description, DESCRIPTION_LIMIT),
        color: status_color(p.status),
        fields,
        footer: format!("Proposal {}", p.id),
        buttons,
    }
}

/// The thread a proposal's card and replies go to.
pub fn card_channel(proposal: &ScheduleProposal) -> Option<&str> {
    proposal
        .origin
        .thread_id
        .as_deref()
        .or(proposal.origin.channel_id.as_deref())
}

/// Posts the card of a pending proposal in the thread it was made in;
/// returns the card's message id (to be stored on the proposal).
pub async fn post_card(api: &dyn DiscordApi, view: &ProposalView) -> Result<String, ChannelError> {
    let channel = card_channel(&view.proposal).ok_or_else(|| {
        ChannelError::Other(format!(
            "proposal {} has no thread to post its card in",
            view.proposal.id
        ))
    })?;
    api.send_card(channel, &render_card(view)).await
}

/// Where a decision was made, for [`show_decision`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecidedVia {
    /// The card's own buttons: the interaction already updated the card.
    Card,
    Console,
    Expiry,
}

/// The thread reply announcing a decision made outside the card.
pub fn decision_reply(view: &ProposalView, via: DecidedVia) -> Option<String> {
    let p = &view.proposal;
    let who = p
        .decided_by
        .as_deref()
        .map_or_else(|| "an admin".to_owned(), |u| format!("<@{u}>"));
    let place = match via {
        DecidedVia::Card => "",
        DecidedVia::Console => " in the console",
        DecidedVia::Expiry => "",
    };
    let text = match p.status {
        ProposalStatus::Pending => return None,
        ProposalStatus::Approved => {
            let mut s = format!("This schedule proposal was approved by {who}{place}.");
            if let (Some(next), Some(d)) = (&view.next_run, p.payload.draft.as_ref()) {
                s.push_str(&format!(" Next run: {}.", next_run_text(next, &d.timezone)));
            } else if p.kind == ProposalKind::Delete {
                s.push_str(" The schedule was deleted.");
            }
            s
        }
        ProposalStatus::Rejected => {
            format!("This schedule proposal was rejected by {who}{place}. Nothing was changed.")
        }
        ProposalStatus::Failed => format!(
            "This schedule proposal was approved by {who}{place}, but could not be applied: {}. \
             Nothing was changed.",
            view.failure.as_deref().unwrap_or("it is no longer valid")
        ),
        ProposalStatus::Expired => "This schedule proposal expired: nobody approved it within \
             24 hours. Nothing was changed."
            .to_owned(),
    };
    Some(text)
}

/// Shows a proposal's final state in Discord: edits its card (buttons
/// removed) and, unless it was decided with the card's own buttons, replies
/// in its thread. Both are attempted; the first error is returned.
pub async fn show_decision(
    api: &dyn DiscordApi,
    view: &ProposalView,
    via: DecidedVia,
) -> Result<(), ChannelError> {
    let Some(channel) = card_channel(&view.proposal) else {
        return Ok(());
    };
    let mut result = Ok(());
    if let Some(card) = view.proposal.card_message_id.as_deref()
        && via != DecidedVia::Card
        && let Err(e) = api.edit_card(channel, card, &render_card(view)).await
    {
        result = Err(e);
    }
    // A card decision's reply is posted by the button handler itself.
    if via != DecidedVia::Card
        && let Some(text) = decision_reply(view, via)
    {
        let sent = match view.proposal.card_message_id.as_deref() {
            Some(card) => api.reply(channel, card, &text).await,
            None => api.send_message(channel, &text).await,
        };
        if let (Err(e), Ok(())) = (sent, &result) {
            result = Err(e);
        }
    }
    result
}

/// Result of [`ProposalDecisions::decide`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decided {
    /// This press decided it (approved, rejected, failed, or found expired).
    Now(ProposalView),
    /// It had been decided (or expired) before.
    AlreadyClosed(ProposalView),
    /// No such proposal in this tenant.
    NotFound,
}

/// The proposals of one tenant, implemented by the platform over the
/// scheduler. Proposals of other tenants are not found.
#[async_trait]
pub trait ProposalDecisions: Send + Sync {
    /// The proposal with id `id` (unvalidated user input) as its card shows
    /// it.
    async fn view(&self, id: &str) -> Result<Option<ProposalView>, BackendError>;
    /// Approves or rejects it on behalf of `decided_by` (an admin, checked
    /// by the caller).
    async fn decide(
        &self,
        id: &str,
        decided_by: &str,
        action: ButtonAction,
    ) -> Result<Decided, BackendError>;
}

/// [`ProposalDecisions`] of a tenant without proposals (tests, setups
/// without a scheduler).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProposals;

#[async_trait]
impl ProposalDecisions for NoProposals {
    async fn view(&self, _: &str) -> Result<Option<ProposalView>, BackendError> {
        Ok(None)
    }
    async fn decide(&self, _: &str, _: &str, _: ButtonAction) -> Result<Decided, BackendError> {
        Ok(Decided::NotFound)
    }
}

/// A click on a message component, already converted from serenity types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ButtonPress {
    /// `None` in direct messages.
    pub guild_id: Option<String>,
    pub channel_id: String,
    /// The message the button is on.
    pub message_id: String,
    pub user_id: String,
    /// The presser's roles in the guild.
    pub role_ids: Vec<String>,
    pub custom_id: String,
}

/// How to answer a button press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ButtonResponse {
    /// Not a proposal button: no answer at all.
    Ignore,
    /// An ephemeral reply to the presser only; the card is unchanged.
    Notice(String),
    /// Update the card in place (the interaction's own message) and post
    /// `reply` in the thread so the requester is told the outcome.
    UpdateCard {
        card: ProposalCard,
        reply: Option<String>,
    },
    /// An ephemeral reply, and the card is edited to its final state.
    NoticeAndCard { notice: String, card: ProposalCard },
}

/// Handles proposal button presses for one tenant's bot.
#[derive(Clone)]
pub struct ProposalButtons {
    access: Arc<dyn TenantAccess>,
    decisions: Arc<dyn ProposalDecisions>,
}

fn closed_notice(view: &ProposalView) -> String {
    let p = &view.proposal;
    let who = p
        .decided_by
        .as_deref()
        .map(|u| format!(" by <@{u}>"))
        .unwrap_or_default();
    match p.status {
        ProposalStatus::Approved | ProposalStatus::Failed => {
            format!("This proposal was already approved{who}.")
        }
        ProposalStatus::Rejected => format!("This proposal was already rejected{who}."),
        ProposalStatus::Expired => {
            "This proposal expired: nobody approved it within 24 hours.".to_owned()
        }
        ProposalStatus::Pending => "This proposal is still pending.".to_owned(),
    }
}

impl ProposalButtons {
    pub fn new(access: Arc<dyn TenantAccess>, decisions: Arc<dyn ProposalDecisions>) -> Self {
        Self { access, decisions }
    }

    /// Decides what a button press does. Order: only proposal buttons are
    /// handled; in a guild, the guild must be allowed and the presser an
    /// admin of the tenant; in a direct message, the presser must be an
    /// owner of the tenant (otherwise an ephemeral "no permission" and no
    /// change); then the proposal is loaded within the tenant and decided.
    pub async fn handle(&self, press: &ButtonPress) -> ButtonResponse {
        let Some((id, action)) = parse_custom_id(&press.custom_id) else {
            return ButtonResponse::Ignore;
        };
        match press.guild_id.as_deref() {
            // A card in an owner's direct messages: owners only.
            None => match self.access.check_owner(&press.user_id).await {
                Ok(true) => {}
                Ok(false) => return ButtonResponse::Notice(NO_PERMISSION.into()),
                Err(e) => return failed("owner check", &e),
            },
            Some(guild) => {
                let invoker = Invoker {
                    guild_id: guild.to_owned(),
                    user_id: press.user_id.clone(),
                    role_ids: press.role_ids.clone(),
                };
                match self.access.check_guild(guild).await {
                    Ok(true) => {}
                    Ok(false) => return ButtonResponse::Notice(NO_PERMISSION.into()),
                    Err(e) => return failed("guild check", &e),
                }
                match self.access.check_admin(&invoker).await {
                    Ok(true) => {}
                    Ok(false) => return ButtonResponse::Notice(NO_PERMISSION.into()),
                    Err(e) => return failed("admin check", &e),
                }
            }
        }
        let view = match self.decisions.view(id).await {
            Ok(Some(view)) => view,
            Ok(None) => return ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()),
            Err(e) => return failed("proposal lookup", &e),
        };
        // The button must be on this proposal's own card.
        if view
            .proposal
            .card_message_id
            .as_deref()
            .is_some_and(|m| m != press.message_id)
        {
            return ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into());
        }
        if view.proposal.status.is_final() {
            return ButtonResponse::NoticeAndCard {
                notice: closed_notice(&view),
                card: render_card(&view),
            };
        }
        match self.decisions.decide(id, &press.user_id, action).await {
            Ok(Decided::Now(view)) if view.proposal.status == ProposalStatus::Expired => {
                ButtonResponse::NoticeAndCard {
                    notice: closed_notice(&view),
                    card: render_card(&view),
                }
            }
            Ok(Decided::Now(view)) => ButtonResponse::UpdateCard {
                card: render_card(&view),
                reply: decision_reply(&view, DecidedVia::Card),
            },
            Ok(Decided::AlreadyClosed(view)) => ButtonResponse::NoticeAndCard {
                notice: closed_notice(&view),
                card: render_card(&view),
            },
            Ok(Decided::NotFound) => ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()),
            Err(e) => failed("proposal decision", &e),
        }
    }
}

fn failed(what: &str, e: &BackendError) -> ButtonResponse {
    tracing::error!(error = %e, "{what} failed");
    ButtonResponse::Notice(BACKEND_FAILED.into())
}

#[cfg(test)]
pub(crate) mod tests;
