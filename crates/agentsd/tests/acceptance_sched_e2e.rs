//! agent-schedules task 5.1: end-to-end acceptance of the assembled daemon
//! (independent adversarial tester, round 1). See `acc_sched_e2e` for the
//! harness: `app::assemble` with a fake Discord client per bot, a scripted
//! model, the fake sandbox and the console over HTTP.
//!
//! This file: the proposal flow from a Discord chat run (card posted in the
//! thread), approval with the card's buttons and the scheduled delivery to
//! a bound channel and by direct message (including a failed direct
//! message), refusals for non-admins, the tool list of scheduled runs and
//! of agents with the schedule tools off, and decisions made in the
//! console or by expiry shown in Discord.

mod acc_sched_e2e;

use std::time::Duration;

use acc_sched_e2e::*;
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_channel_discord::{ButtonAction, ButtonResponse, proposals};
use agents_scheduler::{Actor, ScheduleDelivery, ScheduleDraftInput, ScheduleStatus};
use agents_store::{DeliveryStatus, ProposalKind, ProposalStatus, ScheduleProposal};
use agentsd::schedule_tools::SCHEDULE_TOOL_NAMES;
use axum::http::StatusCode;
use chrono::{Duration as ChronoDuration, TimeZone, Utc};
use serde_json::json;

const WAIT: Duration = Duration::from_secs(10);

fn has_schedule_tools(names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|n| SCHEDULE_TOOL_NAMES.contains(&n.as_str()))
        .cloned()
        .collect()
}

/// The proposal created by the only pending proposal of A's writer.
async fn only_pending(d: &Daemon) -> ScheduleProposal {
    let pending = d.pending(d.a.id).await;
    assert_eq!(pending.len(), 1, "{pending:?}");
    pending.into_iter().next().unwrap()
}

/// ALICE asks A's writer (in CHAN_A) for a daily 09:00 Taipei schedule;
/// the scripted model calls `schedule_propose` with `input`. Returns the
/// conversation (thread) of the run.
async fn alice_proposes(
    d: &Daemon,
    input: serde_json::Value,
) -> agents_core::channel::ConversationRef {
    d.provider.push_response(tool_use_response(&[(
        "tu-propose",
        "schedule_propose",
        input,
    )]));
    d.provider
        .push_response(text_response("PROPOSAL-SUBMITTED-REPLY"));
    d.chat(
        d.a.id,
        GUILD_A,
        CHAN_A,
        ALICE,
        "Every morning at 9, summarize the news for me",
    )
    .await
}

fn daily_dm() -> serde_json::Value {
    json!({
        "kind": "create",
        "cron": "0 9 * * *",
        "timezone": "Asia/Taipei",
        "prompt": "DAILY-NEWS-PROMPT summarize the news",
        "delivery": "direct_message"
    })
}

fn daily_channel(channel: &str) -> serde_json::Value {
    json!({
        "kind": "create",
        "cron": "0 9 * * *",
        "timezone": "Asia/Taipei",
        "prompt": "DAILY-CHANNEL-PROMPT post the digest",
        "delivery": "channel",
        "channel_id": channel
    })
}

/// 2026-11-03 01:00:30 UTC: just after 09:00 in Taipei the day after start.
fn first_due() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 3, 1, 0, 30).unwrap()
}

// ---------------------------------------------------------------- 1

/// A chat run whose model calls `schedule_propose` creates a pending
/// proposal and the assembled daemon posts its card, with Approve / Reject
/// buttons, in the run's own thread through the tenant's own bot.
#[tokio::test]
async fn e2e_chat_proposal_posts_a_card_with_buttons_in_the_origin_thread() {
    let d = Daemon::start().await;
    let conv = alice_proposes(&d, daily_dm()).await;
    assert_eq!(conv.channel_key, CHAN_A);
    let thread = conv.conversation_key.clone();
    assert_eq!(d.discord.parent_of(&thread).as_deref(), Some(CHAN_A));

    // The run offered the schedule tools and the tool succeeded.
    let names = d.tool_names(0);
    assert_eq!(
        has_schedule_tools(&names),
        SCHEDULE_TOOL_NAMES.map(str::to_owned).to_vec(),
        "{names:?}"
    );
    let results = d.tool_results(1);
    let (text, is_error) = &results["tu-propose"];
    assert!(!is_error, "{text}");
    assert!(text.contains("Proposal"), "{text}");

    // One pending proposal, attributed to ALICE, delivered to ALICE only,
    // recorded with the run's thread.
    let p = only_pending(&d).await;
    assert_eq!(p.status, ProposalStatus::Pending);
    assert_eq!(p.kind, ProposalKind::Create);
    assert_eq!(p.agent_key, d.a.writer);
    assert_eq!(p.requested_by, ALICE);
    assert_eq!(p.origin.thread_id.as_deref(), Some(thread.as_str()));
    let draft = p.payload.draft.clone().unwrap();
    assert_eq!(draft.channel_key, ALICE);
    assert_eq!(
        ScheduleDelivery::from_stored(&draft.channel_kind, &draft.channel_key),
        ScheduleDelivery::direct_message(agents_channel_discord::KIND, ALICE)
    );
    // Nothing is scheduled until an admin approves.
    assert!(d.svc(d.a.id).list(&id(WRITER)).await.unwrap().is_empty());

    // The card: posted in the run's thread by A's bot, remembered on the
    // proposal, with the full prompt and two buttons bound to this proposal.
    let cards: Vec<_> = d
        .discord
        .outbound()
        .into_iter()
        .filter(|o| o.op == "send_card")
        .collect();
    assert_eq!(cards.len(), 1, "{cards:?}");
    let posted = &cards[0];
    assert_eq!(posted.tenant, d.a.id);
    assert_eq!(posted.token, d.a.token);
    assert_eq!(posted.channel, thread);
    assert_eq!(p.card_message_id.as_deref(), Some(posted.content.as_str()));
    let card = posted.card.clone().unwrap();
    assert!(
        card.description
            .contains("DAILY-NEWS-PROMPT summarize the news"),
        "{card:?}"
    );
    assert_eq!(card.field("Time zone"), Some("Asia/Taipei"));
    assert!(card.field("Cron").unwrap().contains("0 9 * * *"));
    assert!(
        card.field("Requested by").unwrap().contains(ALICE),
        "{card:?}"
    );
    let ids: Vec<&str> = card.buttons.iter().map(|b| b.custom_id.as_str()).collect();
    let pid = p.id.to_string();
    assert_eq!(card.buttons.len(), 2, "{card:?}");
    assert!(ids.contains(&proposals::custom_id(&pid, ButtonAction::Approve).as_str()));
    assert!(ids.contains(&proposals::custom_id(&pid, ButtonAction::Reject).as_str()));

    // The chat reply went to the same thread; B's bot sent nothing.
    assert!(d.discord.outbound().iter().any(|o| o.op == "send_message"
        && o.channel == thread
        && o.content.contains("PROPOSAL-SUBMITTED-REPLY")));
    assert!(d.discord.outbound_of(d.b.id).is_empty());
    for o in d.discord.outbound() {
        assert_eq!(o.token, d.a.token);
    }
}

// ---------------------------------------------------------------- 2

/// An admin approves two proposals with the card buttons (one to another
/// bound channel, one by direct message); each card shows the final state
/// and the next run; at the due time both run and are delivered: a new
/// thread in the bound channel, and a direct message to the requester.
#[tokio::test]
async fn e2e_admin_approves_in_thread_then_due_runs_reach_channel_thread_and_dm() {
    let d = Daemon::start().await;
    d.provider.push_response(tool_use_response(&[
        ("tu-chan", "schedule_propose", daily_channel(CHAN_A2)),
        ("tu-dm", "schedule_propose", daily_dm()),
    ]));
    d.provider.push_response(text_response("TWO-PROPOSALS"));
    let conv = d
        .chat(d.a.id, GUILD_A, CHAN_A, ALICE, "two schedules please")
        .await;
    let thread = conv.conversation_key;
    let pending = d.pending(d.a.id).await;
    assert_eq!(pending.len(), 2, "{pending:?}");

    let before = d.discord.outbound().len();
    for p in &pending {
        assert!(p.card_message_id.is_some(), "no card for {p:?}");
        // The owner (console member) presses Approve in the thread.
        let out = d
            .press(d.a.id, &press(p, GUILD_A, A1, &[], ButtonAction::Approve))
            .await;
        let ButtonResponse::UpdateCard { card, .. } = out else {
            panic!("expected the card to be updated, got {out:?}")
        };
        assert!(card.buttons.is_empty(), "{card:?}");
        let status = card.field("Status").unwrap();
        assert!(
            status.starts_with(&format!("Approved by <@{A1}>")),
            "{status}"
        );
        let next = card.field("Next run").unwrap();
        assert!(next.contains("09:00 (Asia/Taipei)"), "{next}");
        let stored = d.svc(d.a.id).proposal(p.id).await.unwrap();
        assert_eq!(stored.status, ProposalStatus::Approved);
        assert_eq!(stored.decided_by.as_deref(), Some(A1));
        assert!(stored.result_schedule.is_some());
    }
    // A decision on the card is not announced a second time.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let extra: Vec<_> = d.discord.outbound()[before..].to_vec();
    assert!(
        extra.iter().all(|o| o.op != "send_card"),
        "unexpected new cards: {extra:?}"
    );

    let schedules = d.svc(d.a.id).list(&id(WRITER)).await.unwrap();
    assert_eq!(schedules.len(), 2);
    let chan_sched = schedules
        .iter()
        .find(|s| s.delivery == ScheduleDelivery::channel(agents_channel_discord::KIND, CHAN_A2))
        .expect("the channel schedule");
    let dm_sched = schedules
        .iter()
        .find(|s| {
            s.delivery == ScheduleDelivery::direct_message(agents_channel_discord::KIND, ALICE)
        })
        .expect("the direct message schedule");
    for s in &schedules {
        assert_eq!(s.status, ScheduleStatus::Active);
        assert_eq!(s.created_by, ALICE);
        assert_eq!(
            s.next_run_at.with_timezone(&Utc),
            Utc.with_ymd_and_hms(2026, 11, 3, 1, 0, 0).unwrap()
        );
    }

    // Not due yet: nothing fires.
    let report = d.fire_due().await;
    assert_eq!(report.started, 0);

    // Due.
    d.provider
        .push_response(text_response("SCHEDULED-RESULT-TEXT"));
    d.provider
        .push_response(text_response("SCHEDULED-RESULT-TEXT"));
    d.clock.set(first_due());
    let report = d.fire_due().await;
    assert_eq!(report.started, 2, "{report:?}");
    let out = d.discord.outbound();

    // (a) The bound channel: a new thread in CHAN_A2, the result in it.
    let created: Vec<_> = out
        .iter()
        .filter(|o| o.op == "create_thread" && o.channel == CHAN_A2)
        .collect();
    assert_eq!(created.len(), 1, "{out:?}");
    let new_thread = created[0].content.split(':').next().unwrap().to_owned();
    assert_ne!(new_thread, thread);
    let in_thread: Vec<_> = out
        .iter()
        .filter(|o| o.op == "send_message" && o.channel == new_thread)
        .collect();
    assert!(
        in_thread
            .iter()
            .any(|o| o.content.contains("SCHEDULED-RESULT-TEXT")
                && o.content.contains(&chan_sched.id.to_string())),
        "{in_thread:?}"
    );
    assert!(
        !out.iter()
            .any(|o| o.op == "send_message" && o.channel == CHAN_A2),
        "result posted in the channel itself instead of a thread"
    );

    // (b) The direct message: opened with ALICE, the result sent there.
    assert!(
        out.iter().any(|o| o.op == "open_dm" && o.channel == ALICE),
        "{out:?}"
    );
    let dms: Vec<_> = out
        .iter()
        .filter(|o| o.op == "send_message" && o.channel == dm_channel(ALICE))
        .collect();
    assert_eq!(dms.len(), 1, "{dms:?}");
    assert!(dms[0].content.contains("SCHEDULED-RESULT-TEXT"));
    assert!(dms[0].content.contains(&dm_sched.id.to_string()));
    // Nobody else got a direct message; all went through A's bot.
    assert!(
        out.iter()
            .filter(|o| o.op == "open_dm")
            .all(|o| o.channel == ALICE)
    );
    assert!(out.iter().all(|o| o.token == d.a.token));

    // Both runs are recorded as delivered.
    for s in [chan_sched, dm_sched] {
        let runs = d.svc(d.a.id).runs(&id(WRITER), s.id, 5).await.unwrap();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(
            runs[0].delivery,
            Some(DeliveryStatus::Delivered),
            "{runs:?}"
        );
    }
}

/// A direct message that cannot be delivered (Discord 50007) is recorded
/// as a failed delivery, shown in the console, never posted to any channel
/// or thread instead, and the schedule stays active.
#[tokio::test]
async fn e2e_failed_dm_is_recorded_and_never_redirected_to_a_channel() {
    let d = Daemon::start().await;
    let conv = alice_proposes(&d, daily_dm()).await;
    let p = only_pending(&d).await;
    let out = d
        .press(
            d.a.id,
            &press(
                &p,
                GUILD_A,
                ROLE_ADMIN_USER,
                &[ROLE_A],
                ButtonAction::Approve,
            ),
        )
        .await;
    assert!(matches!(out, ButtonResponse::UpdateCard { .. }), "{out:?}");
    let s = d.svc(d.a.id).list(&id(WRITER)).await.unwrap().remove(0);

    d.discord.close_dms(ALICE);
    let before = d.discord.outbound().len();
    d.provider
        .push_response(text_response("SECRET-DM-ONLY-RESULT"));
    d.clock.set(first_due());
    let report = d.fire_due().await;
    assert_eq!(report.started, 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let after: Vec<_> = d.discord.outbound()[before..].to_vec();

    // Only the failed attempt to ALICE's DM carries the result.
    let carrying: Vec<_> = after
        .iter()
        .filter(|o| o.content.contains("SECRET-DM-ONLY-RESULT"))
        .collect();
    assert_eq!(carrying.len(), 1, "{after:?}");
    assert_eq!(carrying[0].op, "send_message_failed");
    assert_eq!(carrying[0].channel, dm_channel(ALICE));
    // No fallback: no message, thread or reply anywhere else.
    for o in &after {
        assert!(
            matches!(o.op, "open_dm" | "send_message_failed"),
            "unexpected outbound after a failed DM: {o:?}"
        );
    }
    assert!(!after.iter().any(|o| o.channel == conv.conversation_key
        || o.channel == CHAN_A
        || o.channel == CHAN_A2));

    // Recorded, the schedule stays active, the console shows it.
    let runs = d.svc(d.a.id).runs(&id(WRITER), s.id, 5).await.unwrap();
    assert_eq!(runs.len(), 1);
    match &runs[0].delivery {
        Some(DeliveryStatus::Failed { error }) => {
            assert!(error.contains("50007"), "{error}")
        }
        other => panic!("expected a failed delivery, got {other:?}"),
    }
    let info = d.svc(d.a.id).get(&id(WRITER), s.id).await.unwrap();
    assert_eq!(info.status, ScheduleStatus::Active);
    assert!(info.next_run_at.with_timezone(&Utc) > first_due());

    let mut br = d.login(A1, "Owner A").await;
    let page = br
        .get(&format!("/console/w/{}/agents/{WRITER}/schedules", d.a.id))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.body.contains("50007"),
        "console does not show the failure"
    );
}

// ---------------------------------------------------------------- 3

/// A member who is not an admin (ALICE herself, and a holder of another
/// tenant's admin role) gets only the ephemeral refusal; the proposal, the
/// card and the schedules do not change.
#[tokio::test]
async fn e2e_non_admin_press_is_refused_ephemerally_and_changes_nothing() {
    let d = Daemon::start().await;
    alice_proposes(&d, daily_dm()).await;
    let p = only_pending(&d).await;
    let before = d.discord.outbound().len();
    let refused = ButtonResponse::Notice(proposals::NO_PERMISSION.into());
    for (user, roles) in [
        (ALICE, vec![]),
        (BOB, vec![ROLE_B]),
        (B1, vec![]),
        (ROLE_ADMIN_USER, vec![ROLE_B]),
    ] {
        for action in [ButtonAction::Approve, ButtonAction::Reject] {
            let out = d
                .press(d.a.id, &press(&p, GUILD_A, user, &roles, action))
                .await;
            assert_eq!(out, refused, "{user} {roles:?} {action:?}");
        }
    }
    // A's admin role in another guild does not count either.
    let mut pr = press(
        &p,
        GUILD_SHARED,
        ROLE_ADMIN_USER,
        &[ROLE_A],
        ButtonAction::Approve,
    );
    pr.guild_id = Some(GUILD_SHARED.into());
    let out = d.press(d.a.id, &pr).await;
    assert_eq!(out, refused);

    tokio::time::sleep(Duration::from_millis(200)).await;
    let stored = d.svc(d.a.id).proposal(p.id).await.unwrap();
    assert_eq!(stored.status, ProposalStatus::Pending);
    assert_eq!(stored.decided_by, None);
    assert!(d.svc(d.a.id).list(&id(WRITER)).await.unwrap().is_empty());
    assert_eq!(d.discord.outbound().len(), before, "the card was touched");
}

// ---------------------------------------------------------------- 4

/// A scheduled run is offered no schedule tools (the provider's request
/// carries none), and when its model asks for one anyway nothing is
/// proposed or changed.
#[tokio::test]
async fn e2e_scheduled_run_has_no_schedule_tools() {
    let d = Daemon::start().await;
    let s = d
        .svc(d.a.id)
        .create(
            &id(WRITER),
            &Actor::Member(A1.into()),
            ScheduleDraftInput {
                cron: "0 9 * * *".into(),
                timezone: "Asia/Taipei".into(),
                prompt: "SCHEDULED-PROMPT-MARK".into(),
                delivery: ScheduleDelivery::channel(agents_channel_discord::KIND, CHAN_A),
            },
        )
        .await
        .unwrap();
    // The scheduled model tries the tools it saw in chat.
    d.provider.push_response(tool_use_response(&[
        (
            "tu-s1",
            "schedule_propose",
            json!({"kind": "create", "cron": "*/5 * * * *", "prompt": "more", "delivery": "channel"}),
        ),
        ("tu-s2", "schedule_pause", json!({"schedule_id": s.id.to_string()})),
        ("tu-s3", "schedule_list", json!({})),
    ]));
    d.provider.push_response(text_response("SCHEDULED-DONE"));
    d.clock.set(first_due());
    let report = d.fire_due().await;
    assert_eq!(report.started, 1);

    let reqs = d.provider.requests();
    assert_eq!(reqs.len(), 2);
    for i in 0..reqs.len() {
        assert!(d.request_text(i).contains("SCHEDULED-PROMPT-MARK"));
        let names = d.tool_names(i);
        assert!(
            has_schedule_tools(&names).is_empty(),
            "scheduled run offered {names:?}"
        );
        assert!(!names.is_empty(), "the sandbox tools are still offered");
    }
    let results = d.tool_results(1);
    for id_ in ["tu-s1", "tu-s2", "tu-s3"] {
        let (text, is_error) = &results[id_];
        assert!(is_error, "{id_}: {text}");
    }
    assert!(d.pending(d.a.id).await.is_empty());
    let info = d.svc(d.a.id).get(&id(WRITER), s.id).await.unwrap();
    assert_eq!(
        info.status,
        ScheduleStatus::Active,
        "the scheduled run paused it"
    );
    assert_eq!(d.svc(d.a.id).list(&id(WRITER)).await.unwrap().len(), 1);
}

/// With "let the agent help manage schedules" off, a chat run has no
/// schedule tools and a call to one changes nothing; the other agent of the
/// tenant still has them. Turning it back on restores them.
#[tokio::test]
async fn e2e_agent_with_schedule_tools_off_gets_none() {
    let d = Daemon::start().await;
    assert!(
        d.store
            .tenant(d.a.id)
            .set_schedule_tools_enabled(d.a.writer, false)
            .await
            .unwrap()
    );
    d.provider.push_response(tool_use_response(&[(
        "tu-off",
        "schedule_propose",
        daily_dm(),
    )]));
    d.provider.push_response(text_response("OFF-REPLY"));
    d.chat(d.a.id, GUILD_A, CHAN_A, ALICE, "schedule something")
        .await;
    for i in 0..2 {
        let names = d.tool_names(i);
        assert!(has_schedule_tools(&names).is_empty(), "{names:?}");
    }
    let (text, is_error) = d.tool_results(1)["tu-off"].clone();
    assert!(is_error, "{text}");
    assert!(d.pending(d.a.id).await.is_empty());
    assert!(
        !d.discord.outbound().iter().any(|o| o.op == "send_card"),
        "a card was posted"
    );

    // The tenant's other agent is unaffected.
    d.provider.push_response(text_response("ANALYST-REPLY"));
    d.chat(d.a.id, GUILD_SHARED, CHAN_SHARED_A, ALICE, "hi")
        .await;
    assert_eq!(
        has_schedule_tools(&d.tool_names(2)),
        SCHEDULE_TOOL_NAMES.map(str::to_owned).to_vec()
    );

    // Back on: offered again on the next run.
    d.store
        .tenant(d.a.id)
        .set_schedule_tools_enabled(d.a.writer, true)
        .await
        .unwrap();
    d.provider.push_response(text_response("ON-REPLY"));
    d.chat(d.a.id, GUILD_A, CHAN_A, ALICE, "again").await;
    assert_eq!(
        has_schedule_tools(&d.tool_names(3)),
        SCHEDULE_TOOL_NAMES.map(str::to_owned).to_vec()
    );
}

/// The console switch on the agent edit form turns the tools off (the
/// path an admin really uses).
#[tokio::test]
async fn e2e_console_switch_turns_schedule_tools_off() {
    let d = Daemon::start().await;
    let mut br = d.login(A1, "Owner A").await;
    let edit = format!("/console/w/{}/agents/{WRITER}", d.a.id);
    let page = br.get(&edit).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let csrf = page.csrf();
    let r = br
        .post(
            &edit,
            &csrf,
            &[
                ("name", "writer agent"),
                ("slug", WRITER),
                ("model", MODEL),
                ("effort", "medium"),
                ("instructions", "You help tenant A. INSTR-MARK-A-writer"),
                ("network", "none"),
                ("schedule_tools", "0"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        d.store
            .tenant(d.a.id)
            .schedule_tools_enabled(d.a.writer)
            .await
            .unwrap(),
        Some(false)
    );
    d.provider.push_response(text_response("OFF"));
    d.chat(d.a.id, GUILD_A, CHAN_A, ALICE, "hello").await;
    let names = d.tool_names(0);
    assert!(has_schedule_tools(&names).is_empty(), "{names:?}");
}

// ---------------------------------------------------------------- 7

/// Approval in the console: the proposal is applied, the Discord card is
/// edited to "approved" (buttons removed) and the thread gets a reply; a
/// later press reports that it was already approved.
#[tokio::test]
async fn e2e_console_approval_updates_card_and_replies_in_thread() {
    let d = Daemon::start().await;
    let conv = alice_proposes(&d, daily_dm()).await;
    let thread = conv.conversation_key;
    let p = only_pending(&d).await;
    let card_id = p.card_message_id.clone().unwrap();

    let mut br = d.login(A1, "Owner A").await;
    let agent_page = format!("/console/w/{}/agents/{WRITER}", d.a.id);
    // Schedules and proposals live on the agent's schedules tab.
    let page = br.get(&format!("{agent_page}/schedules")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains(&p.id.to_string()),
        "pending proposal not listed"
    );
    assert!(page.body.contains("DAILY-NEWS-PROMPT"));
    let r = br
        .post(
            &format!("{agent_page}/proposals/{}/approve", p.id),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let stored = d.svc(d.a.id).proposal(p.id).await.unwrap();
    assert_eq!(stored.status, ProposalStatus::Approved);
    assert_eq!(stored.decided_by.as_deref(), Some(A1));
    assert_eq!(d.svc(d.a.id).list(&id(WRITER)).await.unwrap().len(), 1);

    wait_until("card edit and thread reply", WAIT, || {
        let out = d.discord.outbound();
        out.iter().any(|o| o.op == "edit_card")
            && out.iter().any(|o| o.op == "reply" && o.channel == thread)
    })
    .await;
    let out = d.discord.outbound();
    let edit = out.iter().find(|o| o.op == "edit_card").unwrap();
    assert_eq!(edit.channel, thread);
    assert_eq!(edit.content, card_id);
    assert_eq!(edit.token, d.a.token);
    let card = edit.card.clone().unwrap();
    assert!(card.buttons.is_empty());
    assert!(
        card.field("Status")
            .unwrap()
            .starts_with(&format!("Approved by <@{A1}>"))
    );
    let reply = out
        .iter()
        .find(|o| o.op == "reply" && o.channel == thread)
        .unwrap();
    assert!(
        reply.content.starts_with(&format!("{card_id}:")),
        "{reply:?}"
    );
    assert!(reply.content.contains("approved"), "{reply:?}");
    assert!(reply.content.contains("Next run"), "{reply:?}");

    // A stale press afterwards: already approved, card final, nothing new.
    let stored = d.svc(d.a.id).proposal(p.id).await.unwrap();
    let out = d
        .press(
            d.a.id,
            &press(&stored, GUILD_A, A1, &[], ButtonAction::Reject),
        )
        .await;
    let ButtonResponse::NoticeAndCard { notice, card } = out else {
        panic!("{out:?}")
    };
    assert!(notice.contains("already approved"), "{notice}");
    assert!(card.buttons.is_empty());
    assert_eq!(
        d.svc(d.a.id).proposal(p.id).await.unwrap().status,
        ProposalStatus::Approved
    );
}

/// Rejection in the console is shown the same way, and nothing is created.
#[tokio::test]
async fn e2e_console_rejection_updates_card_and_replies_in_thread() {
    let d = Daemon::start().await;
    let conv = alice_proposes(&d, daily_dm()).await;
    let thread = conv.conversation_key;
    let p = only_pending(&d).await;
    let mut br = d.login(A1, "Owner A").await;
    let agent_page = format!("/console/w/{}/agents/{WRITER}", d.a.id);
    let csrf = br.csrf(&agent_page).await;
    let r = br
        .post(
            &format!("{agent_page}/proposals/{}/reject", p.id),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    wait_until("rejection shown", WAIT, || {
        let out = d.discord.outbound();
        out.iter().any(|o| o.op == "edit_card")
            && out
                .iter()
                .any(|o| o.op == "reply" && o.channel == thread && o.content.contains("rejected"))
    })
    .await;
    let edit = d
        .discord
        .outbound()
        .into_iter()
        .find(|o| o.op == "edit_card")
        .unwrap();
    let card = edit.card.unwrap();
    assert!(card.buttons.is_empty());
    assert!(card.field("Status").unwrap().starts_with("Rejected"));
    assert!(d.svc(d.a.id).list(&id(WRITER)).await.unwrap().is_empty());
}

/// After 24 hours (the injected clock) the scheduler's tick expires the
/// proposal: the card is edited, the thread gets a reply, and neither the
/// buttons nor the console can approve it any more.
#[tokio::test]
async fn e2e_expiry_after_24h_updates_card_replies_and_blocks_approval() {
    let d = Daemon::start().await;
    let conv = alice_proposes(&d, daily_dm()).await;
    let thread = conv.conversation_key;
    let p = only_pending(&d).await;
    assert_eq!(p.expires_at - p.created_at, ChronoDuration::hours(24));

    // Just before the deadline: still pending.
    d.clock.set(p.expires_at - ChronoDuration::minutes(1));
    d.fire_due().await;
    assert_eq!(
        d.svc(d.a.id).proposal(p.id).await.unwrap().status,
        ProposalStatus::Pending
    );
    assert!(!d.discord.outbound().iter().any(|o| o.op == "edit_card"));

    d.clock.set(p.expires_at + ChronoDuration::minutes(1));
    let report = d.fire_due().await;
    assert_eq!(report.proposals_expired, 1, "{report:?}");
    let stored = d.svc(d.a.id).proposal(p.id).await.unwrap();
    assert_eq!(stored.status, ProposalStatus::Expired);

    wait_until("expiry shown", WAIT, || {
        let out = d.discord.outbound();
        out.iter().any(|o| o.op == "edit_card")
            && out
                .iter()
                .any(|o| o.op == "reply" && o.channel == thread && o.content.contains("expired"))
    })
    .await;
    let edit = d
        .discord
        .outbound()
        .into_iter()
        .find(|o| o.op == "edit_card")
        .unwrap();
    assert_eq!(edit.channel, thread);
    let card = edit.card.unwrap();
    assert!(card.buttons.is_empty());
    assert!(card.field("Status").unwrap().starts_with("Expired"));

    // The buttons cannot approve it.
    let out = d
        .press(
            d.a.id,
            &press(&stored, GUILD_A, A1, &[], ButtonAction::Approve),
        )
        .await;
    let ButtonResponse::NoticeAndCard { notice, .. } = out else {
        panic!("{out:?}")
    };
    assert!(notice.contains("expired"), "{notice}");
    // Neither can the console.
    let mut br = d.login(A1, "Owner A").await;
    let agent_page = format!("/console/w/{}/agents/{WRITER}", d.a.id);
    let csrf = br.csrf(&agent_page).await;
    let r = br
        .post(
            &format!("{agent_page}/proposals/{}/approve", p.id),
            &csrf,
            &[],
        )
        .await;
    assert!(
        r.status == StatusCode::SEE_OTHER || r.status.is_client_error(),
        "{}",
        r.status
    );
    assert_eq!(
        d.svc(d.a.id).proposal(p.id).await.unwrap().status,
        ProposalStatus::Expired
    );
    assert!(d.svc(d.a.id).list(&id(WRITER)).await.unwrap().is_empty());
    // And it is not counted as a decision by anyone.
    assert_eq!(d.svc(d.a.id).proposal(p.id).await.unwrap().decided_by, None);
}

/// A proposal that is overdue but not yet swept cannot be approved in the
/// console either (expiry is checked at decision time, not only by the
/// tick), and the card is updated.
#[tokio::test]
async fn e2e_console_cannot_approve_an_overdue_unswept_proposal() {
    let d = Daemon::start().await;
    let conv = alice_proposes(&d, daily_dm()).await;
    let p = only_pending(&d).await;
    d.clock.set(p.expires_at + ChronoDuration::seconds(1));
    let mut br = d.login(A1, "Owner A").await;
    let agent_page = format!("/console/w/{}/agents/{WRITER}", d.a.id);
    let csrf = br.csrf(&agent_page).await;
    let r = br
        .post(
            &format!("{agent_page}/proposals/{}/approve", p.id),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        d.svc(d.a.id).proposal(p.id).await.unwrap().status,
        ProposalStatus::Expired
    );
    assert!(d.svc(d.a.id).list(&id(WRITER)).await.unwrap().is_empty());
    wait_until("expiry shown after the console attempt", WAIT, || {
        d.discord.outbound().iter().any(|o| {
            o.op == "reply" && o.channel == conv.conversation_key && o.content.contains("expired")
        })
    })
    .await;
}
