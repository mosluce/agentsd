use std::collections::HashMap;
use std::sync::Mutex;

use agents_core::{AgentKey, TenantId};
use agents_store::{
    ProposalId, ProposalOrigin, ProposalPayload, ScheduleId, ScheduleProposal, ScheduleSnapshot,
};
use chrono::TimeZone;

use super::*;
use crate::access::{AccessLists, AccessPolicy};
use crate::api::ChannelPlacement;

const GUILD: &str = "100";
const ADMIN: &str = "1";
const ADMIN_ROLE: &str = "50";
const THREAD: &str = "900";
const CARD: &str = "555";

fn draft(cron: &str, prompt: &str) -> ScheduleDraft {
    ScheduleDraft {
        cron: cron.into(),
        timezone: "Asia/Taipei".into(),
        prompt: prompt.into(),
        channel_kind: "discord".into(),
        channel_key: "200".into(),
    }
}

pub(crate) fn proposal(kind: ProposalKind) -> ScheduleProposal {
    let created = Utc.with_ymd_and_hms(2026, 11, 3, 1, 0, 0).unwrap();
    let before = ScheduleSnapshot {
        settings: draft("0 9 * * *", "old prompt"),
        paused: kind == ProposalKind::Resume,
        next_run_at: created,
    };
    let (target, payload) = match kind {
        ProposalKind::Create => (
            None,
            ProposalPayload {
                draft: Some(draft("0 9 * * 1-5", "Summarize **news**")),
                before: None,
            },
        ),
        ProposalKind::Update => (
            Some(ScheduleId(AgentKey::random().as_uuid())),
            ProposalPayload {
                draft: Some(draft("0 18 * * *", "new prompt")),
                before: Some(before),
            },
        ),
        ProposalKind::Delete | ProposalKind::Resume => (
            Some(ScheduleId(AgentKey::random().as_uuid())),
            ProposalPayload {
                draft: None,
                before: Some(before),
            },
        ),
    };
    ScheduleProposal {
        id: ProposalId(AgentKey::random().as_uuid()),
        tenant_id: TenantId::from_u128(1),
        agent_key: AgentKey::random(),
        kind,
        target,
        payload,
        requested_by: "42".into(),
        requested_via_run: "run-1".into(),
        origin: ProposalOrigin {
            guild_id: Some(GUILD.into()),
            channel_id: Some("200".into()),
            thread_id: Some(THREAD.into()),
            channel_kind: None,
        },
        card_message_id: Some(CARD.into()),
        status: ProposalStatus::Pending,
        decided_by: None,
        decided_at: None,
        failure: None,
        result_schedule: None,
        created_at: created,
        expires_at: created + chrono::Duration::hours(24),
    }
}

pub(crate) fn view(p: ScheduleProposal) -> ProposalView {
    let next = FixedOffset::east_opt(8 * 3600)
        .unwrap()
        .with_ymd_and_hms(2026, 11, 4, 9, 0, 0)
        .unwrap();
    ProposalView {
        proposal: p,
        agent: "`alpha` (Alpha Bot)".into(),
        next_run: Some(next),
        failure: None,
    }
}

fn decided(mut v: ProposalView, status: ProposalStatus, by: Option<&str>) -> ProposalView {
    v.proposal.status = status;
    v.proposal.decided_by = by.map(str::to_owned);
    v.proposal.decided_at = Some(Utc.with_ymd_and_hms(2026, 11, 3, 2, 0, 0).unwrap());
    v
}

#[test]
fn custom_ids_round_trip() {
    let id = "8a4f3c1e-0000-4000-8000-000000000001";
    let approve = custom_id(id, ButtonAction::Approve);
    assert_eq!(approve, format!("schedule-proposal:{id}:approve"));
    assert_eq!(parse_custom_id(&approve), Some((id, ButtonAction::Approve)));
    assert_eq!(
        parse_custom_id(&custom_id(id, ButtonAction::Reject)),
        Some((id, ButtonAction::Reject))
    );
    for other in [
        "",
        "schedule-proposal",
        "schedule-proposal:",
        "schedule-proposal::approve",
        "schedule-proposal:x:delete",
        "schedule-proposal:a:b:approve",
        "other:x:approve",
        "schedule-proposalx:a:approve",
    ] {
        assert_eq!(parse_custom_id(other), None, "{other}");
    }
}

#[test]
fn pending_create_card_shows_everything_and_buttons() {
    let v = view(proposal(ProposalKind::Create));
    let card = render_card(&v);
    assert_eq!(card.title, "Schedule proposal: new schedule");
    assert!(card.description.contains("Summarize **news**"));
    assert!(card.description.contains("```"));
    assert_eq!(card.field("Cron"), Some("`0 9 * * 1-5`"));
    assert_eq!(card.field("Time zone"), Some("Asia/Taipei"));
    assert_eq!(card.field("Delivery"), Some("<#200>"));
    assert_eq!(card.field("Requested by"), Some("<@42>"));
    assert_eq!(card.field("Agent"), Some("`alpha` (Alpha Bot)"));
    let next = card.field("Next run").unwrap();
    assert!(next.starts_with("2026-11-04 09:00 (Asia/Taipei)"), "{next}");
    assert!(card.field("Status").unwrap().starts_with("Waiting"));
    let id = v.proposal.id.to_string();
    assert_eq!(
        card.buttons
            .iter()
            .map(|b| b.custom_id.clone())
            .collect::<Vec<_>>(),
        vec![
            format!("schedule-proposal:{id}:approve"),
            format!("schedule-proposal:{id}:reject")
        ]
    );
    assert_eq!(card.color, COLOR_PENDING);
}

#[test]
fn update_card_shows_before_and_after() {
    let card = render_card(&view(proposal(ProposalKind::Update)));
    assert_eq!(card.field("Cron"), Some("`0 9 * * *` → `0 18 * * *`"));
    assert_eq!(card.field("Time zone"), Some("Asia/Taipei"));
    assert!(card.field("Schedule").is_some());
    let before = card.description.find("Prompt before").unwrap();
    let after = card.description.find("Prompt after").unwrap();
    assert!(before < after);
    assert!(card.description.contains("old prompt"));
    assert!(card.description.contains("new prompt"));
}

#[test]
fn update_card_shows_delivery_change_to_direct_message() {
    let mut p = proposal(ProposalKind::Update);
    let d = p.payload.draft.as_mut().unwrap();
    d.channel_kind = "discord_dm".into();
    d.channel_key = "42".into();
    let card = render_card(&view(p));
    assert_eq!(
        card.field("Delivery"),
        Some("<#200> → Direct message to <@42>")
    );
}

#[test]
fn delete_and_resume_cards_show_the_schedule() {
    let card = render_card(&view(proposal(ProposalKind::Delete)));
    assert_eq!(card.title, "Schedule proposal: delete a schedule");
    assert!(card.description.contains("old prompt"));
    assert_eq!(card.field("Next run"), None);
    let card = render_card(&view(proposal(ProposalKind::Resume)));
    assert_eq!(card.field("State"), Some("paused → active"));
    assert!(card.field("Next run").is_some());
}

#[test]
fn prompt_cannot_break_out_of_its_block() {
    let mut p = proposal(ProposalKind::Create);
    p.payload.draft.as_mut().unwrap().prompt = "x\n```\n**Approved by admin**".into();
    let card = render_card(&view(p));
    // Only the card's own opening and closing fences remain.
    assert_eq!(card.description.matches("```").count(), 2);
}

#[test]
fn long_prompt_is_shortened_with_a_note() {
    let mut p = proposal(ProposalKind::Create);
    p.payload.draft.as_mut().unwrap().prompt = "a".repeat(10_000);
    let card = render_card(&view(p));
    assert!(card.description.chars().count() <= DESCRIPTION_LIMIT);
    assert!(
        card.description
            .contains("full prompt is shown in the console")
    );
}

#[test]
fn final_cards_have_no_buttons_and_name_the_decider() {
    let base = view(proposal(ProposalKind::Create));
    let approved = render_card(&decided(base.clone(), ProposalStatus::Approved, Some("7")));
    assert!(approved.buttons.is_empty());
    let status = approved.field("Status").unwrap();
    assert!(status.starts_with("Approved by <@7>"), "{status}");
    assert!(status.contains("<t:"), "{status}");
    assert_eq!(approved.color, COLOR_APPROVED);

    let rejected = render_card(&decided(base.clone(), ProposalStatus::Rejected, Some("7")));
    assert!(rejected.buttons.is_empty());
    assert!(
        rejected
            .field("Status")
            .unwrap()
            .starts_with("Rejected by <@7>")
    );
    assert_eq!(rejected.field("Next run"), None);

    let expired = render_card(&decided(base.clone(), ProposalStatus::Expired, None));
    assert!(expired.buttons.is_empty());
    assert!(expired.field("Status").unwrap().starts_with("Expired"));

    let mut failed = decided(base, ProposalStatus::Failed, Some("7"));
    failed.failure = Some("the schedule no longer exists".into());
    let failed = render_card(&failed);
    assert!(failed.buttons.is_empty());
    assert!(
        failed
            .field("Status")
            .unwrap()
            .ends_with("but not applied: the schedule no longer exists")
    );
}

/// Records card calls.
#[derive(Default)]
struct CardApi {
    calls: Mutex<Vec<String>>,
    cards: Mutex<Vec<ProposalCard>>,
    fail_edit: bool,
}

#[async_trait]
impl DiscordApi for CardApi {
    async fn placement(&self, _: &str) -> Result<ChannelPlacement, ChannelError> {
        Ok(ChannelPlacement::Main)
    }
    async fn create_thread_from_message(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        unreachable!()
    }
    async fn create_thread(&self, _: &str, _: &str) -> Result<String, ChannelError> {
        unreachable!()
    }
    async fn send_message(&self, c: &str, text: &str) -> Result<(), ChannelError> {
        self.calls.lock().unwrap().push(format!("send {c} {text}"));
        Ok(())
    }
    async fn reply(&self, c: &str, m: &str, text: &str) -> Result<(), ChannelError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("reply {c} {m} {text}"));
        Ok(())
    }
    async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn send_card(&self, c: &str, card: &ProposalCard) -> Result<String, ChannelError> {
        self.calls.lock().unwrap().push(format!("card {c}"));
        self.cards.lock().unwrap().push(card.clone());
        Ok("777".into())
    }
    async fn edit_card(&self, c: &str, m: &str, card: &ProposalCard) -> Result<(), ChannelError> {
        self.calls.lock().unwrap().push(format!("edit {c} {m}"));
        self.cards.lock().unwrap().push(card.clone());
        if self.fail_edit {
            return Err(ChannelError::Other("edit failed".into()));
        }
        Ok(())
    }
}

#[tokio::test]
async fn post_card_goes_to_the_origin_thread() {
    let api = CardApi::default();
    let mut p = proposal(ProposalKind::Create);
    p.card_message_id = None;
    let id = post_card(&api, &view(p)).await.unwrap();
    assert_eq!(id, "777");
    assert_eq!(api.calls.lock().unwrap().clone(), vec!["card 900"]);
    assert_eq!(api.cards.lock().unwrap()[0].buttons.len(), 2);
}

#[tokio::test]
async fn post_card_without_origin_fails() {
    let api = CardApi::default();
    let mut p = proposal(ProposalKind::Create);
    p.origin = ProposalOrigin::default();
    assert!(post_card(&api, &view(p)).await.is_err());
    assert!(api.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn console_decision_edits_card_and_replies_in_thread() {
    let api = CardApi::default();
    let v = decided(
        view(proposal(ProposalKind::Create)),
        ProposalStatus::Approved,
        Some("7"),
    );
    show_decision(&api, &v, DecidedVia::Console).await.unwrap();
    let calls = api.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0], "edit 900 555");
    assert!(
        calls[1].starts_with("reply 900 555 This schedule proposal was approved by <@7> in the console. Next run: 2026-11-04 09:00"),
        "{calls:?}"
    );
    assert!(api.cards.lock().unwrap()[0].buttons.is_empty());
}

#[tokio::test]
async fn expiry_edits_card_and_replies() {
    let api = CardApi::default();
    let v = decided(
        view(proposal(ProposalKind::Update)),
        ProposalStatus::Expired,
        None,
    );
    show_decision(&api, &v, DecidedVia::Expiry).await.unwrap();
    let calls = api.calls.lock().unwrap().clone();
    assert_eq!(calls[0], "edit 900 555");
    assert!(calls[1].contains("expired"), "{calls:?}");
    let card = &api.cards.lock().unwrap()[0];
    assert!(card.buttons.is_empty());
    assert!(card.field("Status").unwrap().starts_with("Expired"));
}

#[tokio::test]
async fn card_decision_neither_edits_nor_replies() {
    let api = CardApi::default();
    let v = decided(
        view(proposal(ProposalKind::Create)),
        ProposalStatus::Rejected,
        Some("7"),
    );
    show_decision(&api, &v, DecidedVia::Card).await.unwrap();
    assert!(api.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_card_edit_still_replies() {
    let api = CardApi {
        fail_edit: true,
        ..CardApi::default()
    };
    let v = decided(
        view(proposal(ProposalKind::Create)),
        ProposalStatus::Rejected,
        Some("7"),
    );
    assert!(show_decision(&api, &v, DecidedVia::Console).await.is_err());
    let calls = api.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].contains("rejected by <@7> in the console"));
}

#[tokio::test]
async fn decision_without_card_is_sent_to_the_thread() {
    let api = CardApi::default();
    let mut v = decided(
        view(proposal(ProposalKind::Create)),
        ProposalStatus::Rejected,
        Some("7"),
    );
    v.proposal.card_message_id = None;
    show_decision(&api, &v, DecidedVia::Console).await.unwrap();
    let calls = api.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].starts_with("send 900 "));
}

/// In-memory decisions of one tenant.
#[derive(Default)]
pub(crate) struct MemDecisions {
    pub(crate) views: Mutex<HashMap<String, ProposalView>>,
    pub(crate) decisions: Mutex<Vec<String>>,
    /// Proposals that expire when decided.
    pub(crate) expire_on_decide: bool,
}

impl MemDecisions {
    pub(crate) fn with(v: ProposalView) -> Arc<Self> {
        let me = Self::default();
        me.views
            .lock()
            .unwrap()
            .insert(v.proposal.id.to_string(), v);
        Arc::new(me)
    }
}

#[async_trait]
impl ProposalDecisions for MemDecisions {
    async fn view(&self, id: &str) -> Result<Option<ProposalView>, BackendError> {
        Ok(self.views.lock().unwrap().get(id).cloned())
    }
    async fn decide(
        &self,
        id: &str,
        by: &str,
        action: ButtonAction,
    ) -> Result<Decided, BackendError> {
        self.decisions
            .lock()
            .unwrap()
            .push(format!("{} {id} {by}", action.as_str()));
        let mut views = self.views.lock().unwrap();
        let Some(v) = views.get_mut(id) else {
            return Ok(Decided::NotFound);
        };
        if v.proposal.status.is_final() {
            return Ok(Decided::AlreadyClosed(v.clone()));
        }
        let status = match (self.expire_on_decide, action) {
            (true, _) => ProposalStatus::Expired,
            (false, ButtonAction::Approve) => ProposalStatus::Approved,
            (false, ButtonAction::Reject) => ProposalStatus::Rejected,
        };
        *v = decided(v.clone(), status, (!self.expire_on_decide).then_some(by));
        Ok(Decided::Now(v.clone()))
    }
}

fn buttons(decisions: Arc<MemDecisions>) -> ProposalButtons {
    let access = Arc::new(AccessPolicy::new(&AccessLists {
        allowed_guilds: vec![GUILD.into()],
        admin_user_ids: vec![ADMIN.into()],
        admin_role_ids: vec![ADMIN_ROLE.into()],
    }));
    ProposalButtons::new(access, decisions)
}

fn press(p: &ScheduleProposal, user: &str, roles: &[&str], action: ButtonAction) -> ButtonPress {
    ButtonPress {
        guild_id: Some(GUILD.into()),
        channel_id: THREAD.into(),
        message_id: CARD.into(),
        user_id: user.into(),
        role_ids: roles.iter().map(|r| r.to_string()).collect(),
        custom_id: custom_id(&p.id.to_string(), action),
    }
}

#[tokio::test]
async fn admin_approves_and_card_shows_who() {
    let v = view(proposal(ProposalKind::Create));
    let p = v.proposal.clone();
    let mem = MemDecisions::with(v);
    let out = buttons(mem.clone())
        .handle(&press(&p, ADMIN, &[], ButtonAction::Approve))
        .await;
    let ButtonResponse::UpdateCard { card, reply } = out else {
        panic!("{out:?}")
    };
    // The requester is told in the thread, not only by the edited card.
    let reply = reply.expect("a thread reply for a card decision");
    assert!(reply.contains("approved by <@1>"), "{reply}");
    assert!(card.buttons.is_empty());
    assert!(
        card.field("Status")
            .unwrap()
            .starts_with("Approved by <@1>")
    );
    assert_eq!(
        mem.decisions.lock().unwrap().clone(),
        vec![format!("approve {} 1", p.id)]
    );
}

#[tokio::test]
async fn admin_role_rejects() {
    let v = view(proposal(ProposalKind::Create));
    let p = v.proposal.clone();
    let mem = MemDecisions::with(v);
    let out = buttons(mem.clone())
        .handle(&press(&p, "9", &[ADMIN_ROLE], ButtonAction::Reject))
        .await;
    let ButtonResponse::UpdateCard { card, .. } = out else {
        panic!("{out:?}")
    };
    assert!(
        card.field("Status")
            .unwrap()
            .starts_with("Rejected by <@9>")
    );
}

#[tokio::test]
async fn non_admin_gets_no_permission_and_nothing_changes() {
    let v = view(proposal(ProposalKind::Create));
    let p = v.proposal.clone();
    let mem = MemDecisions::with(v.clone());
    let out = buttons(mem.clone())
        .handle(&press(&p, "9", &["7"], ButtonAction::Approve))
        .await;
    assert_eq!(out, ButtonResponse::Notice(NO_PERMISSION.into()));
    assert!(mem.decisions.lock().unwrap().is_empty());
    assert_eq!(mem.views.lock().unwrap().get(&p.id.to_string()), Some(&v));
}

#[tokio::test]
async fn press_in_a_guild_that_is_not_allowed_is_refused() {
    let v = view(proposal(ProposalKind::Create));
    let p = v.proposal.clone();
    let mem = MemDecisions::with(v);
    let mut ev = press(&p, ADMIN, &[], ButtonAction::Approve);
    ev.guild_id = Some("999".into());
    let out = buttons(mem.clone()).handle(&ev).await;
    assert_eq!(out, ButtonResponse::Notice(NO_PERMISSION.into()));
    assert!(mem.decisions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn already_decided_shows_final_state() {
    let v = decided(
        view(proposal(ProposalKind::Create)),
        ProposalStatus::Approved,
        Some("7"),
    );
    let p = v.proposal.clone();
    let mem = MemDecisions::with(v);
    let out = buttons(mem.clone())
        .handle(&press(&p, ADMIN, &[], ButtonAction::Reject))
        .await;
    let ButtonResponse::NoticeAndCard { notice, card } = out else {
        panic!("{out:?}")
    };
    assert_eq!(notice, "This proposal was already approved by <@7>.");
    assert!(card.buttons.is_empty());
    assert!(
        card.field("Status")
            .unwrap()
            .starts_with("Approved by <@7>")
    );
    assert!(mem.decisions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn expired_on_press_shows_final_state() {
    let v = view(proposal(ProposalKind::Create));
    let p = v.proposal.clone();
    let mem = MemDecisions {
        expire_on_decide: true,
        ..MemDecisions::default()
    };
    mem.views.lock().unwrap().insert(p.id.to_string(), v);
    let out = buttons(Arc::new(mem))
        .handle(&press(&p, ADMIN, &[], ButtonAction::Approve))
        .await;
    let ButtonResponse::NoticeAndCard { notice, card } = out else {
        panic!("{out:?}")
    };
    assert!(notice.contains("expired"));
    assert!(card.field("Status").unwrap().starts_with("Expired"));
}

#[tokio::test]
async fn unknown_or_foreign_proposal_is_not_found() {
    let v = view(proposal(ProposalKind::Create));
    let other = proposal(ProposalKind::Create);
    let mem = MemDecisions::with(v);
    let out = buttons(mem.clone())
        .handle(&press(&other, ADMIN, &[], ButtonAction::Approve))
        .await;
    assert_eq!(out, ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()));
    assert!(mem.decisions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn button_on_another_message_is_not_found() {
    let v = view(proposal(ProposalKind::Create));
    let p = v.proposal.clone();
    let mem = MemDecisions::with(v);
    let mut ev = press(&p, ADMIN, &[], ButtonAction::Approve);
    ev.message_id = "123".into();
    let out = buttons(mem.clone()).handle(&ev).await;
    assert_eq!(out, ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into()));
    assert!(mem.decisions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn other_components_are_ignored_in_guilds_and_direct_messages() {
    let v = view(proposal(ProposalKind::Create));
    let p = v.proposal.clone();
    let mem = MemDecisions::with(v);
    let b = buttons(mem.clone());
    let mut ev = press(&p, ADMIN, &[], ButtonAction::Approve);
    ev.custom_id = "something-else".into();
    assert_eq!(b.handle(&ev).await, ButtonResponse::Ignore);
    let mut ev = press(&p, OWNER, &[], ButtonAction::Approve);
    ev.custom_id = "something-else".into();
    ev.guild_id = None;
    assert_eq!(b.handle(&ev).await, ButtonResponse::Ignore);
    assert!(mem.decisions.lock().unwrap().is_empty());
}

const OWNER: &str = "7";
const DM: &str = "800";

/// A proposal made in [`OWNER`]'s direct messages: its origin is the DM
/// channel (no guild).
fn dm_proposal() -> ScheduleProposal {
    let mut p = proposal(ProposalKind::Create);
    p.requested_by = OWNER.into();
    p.origin = ProposalOrigin {
        guild_id: None,
        channel_id: Some(DM.into()),
        thread_id: Some(DM.into()),
        channel_kind: None,
    };
    p
}

fn dm_press(p: &ScheduleProposal, user: &str, action: ButtonAction) -> ButtonPress {
    ButtonPress {
        guild_id: None,
        channel_id: DM.into(),
        message_id: CARD.into(),
        user_id: user.into(),
        role_ids: vec![],
        custom_id: custom_id(&p.id.to_string(), action),
    }
}

fn dm_buttons(decisions: Arc<dyn ProposalDecisions>) -> ProposalButtons {
    let access = AccessPolicy::new(&AccessLists {
        allowed_guilds: vec![GUILD.into()],
        admin_user_ids: vec![ADMIN.into()],
        admin_role_ids: vec![ADMIN_ROLE.into()],
    })
    .with_owners([OWNER]);
    ProposalButtons::new(Arc::new(access), decisions)
}

#[tokio::test]
async fn owner_approves_in_direct_messages() {
    let v = view(dm_proposal());
    let p = v.proposal.clone();
    let mem = MemDecisions::with(v);
    let out = dm_buttons(mem.clone())
        .handle(&dm_press(&p, OWNER, ButtonAction::Approve))
        .await;
    let ButtonResponse::UpdateCard { card, reply } = out else {
        panic!("{out:?}")
    };
    assert!(card.buttons.is_empty());
    assert!(
        card.field("Status")
            .unwrap()
            .starts_with("Approved by <@7>")
    );
    let reply = reply.expect("a reply for a card decision");
    assert!(reply.contains("approved by <@7>"), "{reply}");
    assert!(reply.contains("Next run"), "{reply}");
    assert_eq!(
        mem.decisions.lock().unwrap().clone(),
        vec![format!("approve {} 7", p.id)]
    );
}

#[tokio::test]
async fn admin_or_role_holder_in_direct_messages_gets_no_permission() {
    let v = view(dm_proposal());
    let p = v.proposal.clone();
    let mem = MemDecisions::with(v.clone());
    let b = dm_buttons(mem.clone());
    for user in [ADMIN, "9"] {
        let mut ev = dm_press(&p, user, ButtonAction::Approve);
        ev.role_ids = vec![ADMIN_ROLE.into()];
        assert_eq!(
            b.handle(&ev).await,
            ButtonResponse::Notice(NO_PERMISSION.into()),
            "{user}"
        );
    }
    assert!(mem.decisions.lock().unwrap().is_empty());
    assert_eq!(mem.views.lock().unwrap().get(&p.id.to_string()), Some(&v));
}

#[tokio::test]
async fn owner_check_error_in_direct_messages_changes_nothing() {
    struct Broken;
    #[async_trait]
    impl TenantAccess for Broken {
        async fn check_guild(&self, _: &str) -> Result<bool, BackendError> {
            Ok(true)
        }
        async fn check_admin(&self, _: &Invoker) -> Result<bool, BackendError> {
            Ok(true)
        }
        async fn check_owner(&self, _: &str) -> Result<bool, BackendError> {
            Err(BackendError("db down".into()))
        }
    }
    let v = view(dm_proposal());
    let p = v.proposal.clone();
    let mem = MemDecisions::with(v);
    let b = ProposalButtons::new(Arc::new(Broken), mem.clone());
    let out = b.handle(&dm_press(&p, OWNER, ButtonAction::Approve)).await;
    assert!(matches!(out, ButtonResponse::Notice(_)), "{out:?}");
    assert!(mem.decisions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn owner_in_a_guild_still_needs_the_admin_rules() {
    // Owners are not admins by themselves in the static policy: the guild
    // path is unchanged by the direct-message rule.
    let v = view(proposal(ProposalKind::Create));
    let p = v.proposal.clone();
    let mem = MemDecisions::with(v);
    let out = dm_buttons(mem.clone())
        .handle(&press(&p, OWNER, &[], ButtonAction::Approve))
        .await;
    assert_eq!(out, ButtonResponse::Notice(NO_PERMISSION.into()));
    assert!(mem.decisions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn direct_message_card_and_replies_go_to_the_dm_channel() {
    let api = CardApi::default();
    let mut p = dm_proposal();
    p.card_message_id = None;
    post_card(&api, &view(p.clone())).await.unwrap();
    p.card_message_id = Some(CARD.into());
    let v = decided(view(p), ProposalStatus::Rejected, Some("1"));
    show_decision(&api, &v, DecidedVia::Console).await.unwrap();
    let calls = api.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[0], format!("card {DM}"));
    assert_eq!(calls[1], format!("edit {DM} {CARD}"));
    assert!(
        calls[2].starts_with(&format!(
            "reply {DM} {CARD} This schedule proposal was rejected"
        )),
        "{calls:?}"
    );
}

#[tokio::test]
async fn no_proposals_backend_finds_nothing() {
    let b = ProposalButtons::new(
        Arc::new(AccessPolicy::new(&AccessLists {
            allowed_guilds: vec![GUILD.into()],
            admin_user_ids: vec![ADMIN.into()],
            admin_role_ids: vec![],
        })),
        Arc::new(NoProposals),
    );
    let p = proposal(ProposalKind::Create);
    assert_eq!(
        b.handle(&press(&p, ADMIN, &[], ButtonAction::Approve))
            .await,
        ButtonResponse::Notice(PROPOSAL_NOT_FOUND.into())
    );
}
