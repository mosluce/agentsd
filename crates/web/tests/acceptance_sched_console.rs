//! Black-box acceptance tests for the console side of agent schedules
//! (agent-schedules tasks 4.1–4.3, design D2 / D3 / D6, web-console and
//! scheduled-tasks delta specs).
//!
//! Everything is driven through the public console router with a signed-in
//! browser; schedules and proposals made by "the other side" (an agent run,
//! another workspace) are created through the public scheduler API.

mod acceptance_mt3_common;

use std::sync::{Arc, Mutex};

use acceptance_mt3_common::*;
use agents_core::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, OutboundMessage, OutboundTarget,
    TenantChannels,
};
use agents_core::{AgentId, AgentSpec, TenantId};
use agents_scheduler::{
    Actor, AllowAll, DecisionSource, ProposalEvent, ScheduleAgents, ScheduleChange,
    ScheduleChanges, ScheduleDelivery, ScheduleDraftInput, ScheduleService, ScheduledRun,
    ScheduledRunner, Scheduler, SchedulerDeps, SchedulerSettings,
};
use agents_store::{
    DeliveryStatus, ProposalOrigin, ProposalStatus, RunStatus, Schedule, ScheduleId,
    ScheduleProposal,
};
use agents_tenancy::AgentDirectory;
use agents_web::console::{Lang, Tr};
use async_trait::async_trait;
use axum::http::{StatusCode, header};
use chrono::{DateTime, Duration, Utc};

/// Channel bound to `writer` in the main workspace.
const CH_WRITER: &str = "510000000000000001";
/// Channel bound to `keeper` (another agent of the same workspace).
const CH_KEEPER: &str = "510000000000000002";
/// Channel bound to `writer` of the foreign workspace.
const CH_FOREIGN: &str = "510000000000000003";
/// A channel bound to nobody.
const CH_LOOSE: &str = "510000000000000004";
/// The Discord user who asked the agent for a proposal.
const REQUESTER: &str = "200000000000000077";

fn en() -> Tr {
    Tr::new(Lang::En)
}

struct W {
    h: H,
    /// Alice, owner of `ws`.
    b: B,
    ws: TenantId,
    writer: AgentSpec,
    keeper: AgentSpec,
}

/// Alice owns "Acme" with agents `writer` (bound to [`CH_WRITER`]) and
/// `keeper` (bound to [`CH_KEEPER`]).
async fn world_with(h: H) -> W {
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    for (name, slug) in [("Writer", "writer"), ("Keeper", "keeper")] {
        let r = make_agent(&mut b, ws, name, slug).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    }
    let writer = h.agent(ws, "writer").unwrap();
    let keeper = h.agent(ws, "keeper").unwrap();
    let t = h.store.tenant(ws);
    t.bind_channel("discord", CH_WRITER, writer.key, ALICE)
        .await
        .unwrap();
    t.bind_channel("discord", CH_KEEPER, keeper.key, ALICE)
        .await
        .unwrap();
    W {
        h,
        b,
        ws,
        writer,
        keeper,
    }
}

impl W {
    /// Signs Alice in again (after the test clock moved past the session's
    /// idle limit).
    async fn relogin(&mut self) {
        self.b = self.h.login(ALICE, "Alice").await;
    }
}

async fn world() -> W {
    world_with(H::new().await).await
}

/// A second workspace "Elsewhere" owned by Carol, with its own `writer`
/// agent bound to [`CH_FOREIGN`].
async fn foreign(w: &W) -> (TenantId, AgentSpec, B) {
    let ws = w.h.ws("Elsewhere", CAROL).await;
    let mut b = w.h.login(CAROL, "Carol").await;
    let r = make_agent(&mut b, ws, "Writer", "writer").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let spec = w.h.agent(ws, "writer").unwrap();
    w.h.store
        .tenant(ws)
        .bind_channel("discord", CH_FOREIGN, spec.key, CAROL)
        .await
        .unwrap();
    (ws, spec, b)
}

fn agent_page(ws: TenantId, slug: &str) -> String {
    format!("/console/w/{ws}/agents/{slug}")
}

/// The agent page's schedules tab, where schedules and proposals are
/// listed (console-visual-redesign D10).
fn schedules_tab(ws: TenantId, slug: &str) -> String {
    format!("{}/schedules", agent_page(ws, slug))
}

fn svc(w: &W, ws: TenantId) -> ScheduleService {
    w.h.scheduler.service(ws)
}

fn draft(cron: &str, delivery: ScheduleDelivery) -> ScheduleDraftInput {
    ScheduleDraftInput {
        cron: cron.into(),
        timezone: "Asia/Taipei".into(),
        prompt: format!("Prompt for {cron}"),
        delivery,
    }
}

fn ch(id: &str) -> ScheduleDelivery {
    ScheduleDelivery::channel("discord", id)
}

async fn direct(
    w: &W,
    ws: TenantId,
    agent: &AgentSpec,
    cron: &str,
    d: ScheduleDelivery,
) -> ScheduleId {
    svc(w, ws)
        .create(&agent.id, &Actor::Member(ALICE.into()), draft(cron, d))
        .await
        .unwrap()
        .id
}

fn agent_actor() -> Actor {
    Actor::Agent {
        run_id: "run-acc-1".into(),
        requester: REQUESTER.into(),
    }
}

fn origin() -> ProposalOrigin {
    ProposalOrigin {
        guild_id: Some("900000000000000001".into()),
        channel_id: Some(CH_WRITER.into()),
        thread_id: Some("910000000000000001".into()),
        channel_kind: None,
    }
}

async fn propose(
    w: &W,
    ws: TenantId,
    agent: &AgentSpec,
    change: ScheduleChange,
) -> ScheduleProposal {
    svc(w, ws)
        .propose(&agent.id, &agent_actor(), change, origin())
        .await
        .unwrap()
}

async fn schedules(w: &W, ws: TenantId, agent: &AgentSpec) -> Vec<Schedule> {
    w.h.store
        .tenant(ws)
        .list_schedules(agent.key)
        .await
        .unwrap()
}

async fn proposal(w: &W, ws: TenantId, p: &ScheduleProposal) -> ScheduleProposal {
    svc(w, ws).proposal(p.id).await.unwrap()
}

fn fields<'a>(
    prompt: &'a str,
    cron: &'a str,
    tz: &'a str,
    delivery: &'a str,
) -> Vec<(&'a str, &'a str)> {
    vec![
        ("prompt", prompt),
        ("cron", cron),
        ("timezone", tz),
        ("delivery", delivery),
    ]
}

/// GETs the agent page for a token, then POSTs.
async fn post_from_page(b: &mut B, page: &str, path: &str, f: &[(&str, &str)]) -> R {
    b.submit(page, path, f).await
}

/// Follows a 303 and returns the page it leads to.
async fn follow(b: &mut B, r: &R) -> R {
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let loc = r.location();
    let path = loc.split('#').next().unwrap().to_owned();
    b.get(&path).await
}

async fn next_event(rx: &mut tokio::sync::broadcast::Receiver<ProposalEvent>) -> ProposalEvent {
    tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("a proposal event in time")
        .expect("proposal event")
}

fn no_event(rx: &mut tokio::sync::broadcast::Receiver<ProposalEvent>) {
    assert!(
        matches!(
            rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ),
        "no proposal event expected"
    );
}

// ===========================================================================
// 4.1 schedules
// ===========================================================================

/// Spec 在 console 建立排程 / 管理 Agent 的排程: a channel schedule created
/// from the agent page applies at once, the redirect carries a flash with
/// the next run, and the list shows cron, zone, prompt, destination,
/// status and next run.
#[tokio::test]
async fn create_channel_schedule_and_list_it() {
    let mut w = world().await;
    let page = agent_page(w.ws, "writer");
    let form = w.b.get(&format!("{page}/schedules/new")).await;
    assert_eq!(form.status, StatusCode::OK, "{}", form.body);
    // The destination select offers this agent's channel and "DM me" only.
    assert!(
        form.body
            .contains(&format!("value=\"channel:{CH_WRITER}\""))
    );
    assert!(form.body.contains("value=\"dm\""));
    assert!(
        !form.body.contains(CH_KEEPER),
        "other agent's channel offered"
    );

    let r =
        w.b.post(
            &format!("{page}/schedules"),
            &form.csrf(),
            &fields(
                "Summarize yesterday's tickets",
                "0 9 * * 1-5",
                "Asia/Taipei",
                &format!("channel:{CH_WRITER}"),
            ),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(r.location().contains(&page), "{}", r.location());

    let all = schedules(&w, w.ws, &w.writer).await;
    assert_eq!(all.len(), 1);
    let s = &all[0];
    assert_eq!(s.cron, "0 9 * * 1-5");
    assert_eq!(s.timezone, "Asia/Taipei");
    assert_eq!(s.channel_kind, "discord");
    assert_eq!(s.channel_key, CH_WRITER);
    assert_eq!(s.created_by, ALICE, "operator recorded");
    assert!(!s.paused);
    assert!(s.next_run_at > w.h.clock_now());

    let shown = follow(&mut w.b, &r).await;
    assert_eq!(shown.status, StatusCode::OK);
    let body = &shown.body;
    assert!(shows(body, "Summarize yesterday's tickets"));
    assert!(body.contains("0 9 * * 1-5"));
    assert!(body.contains("Asia/Taipei"));
    assert!(shows(
        body,
        &en().t1("schedules-delivery-channel", "channel", CH_WRITER)
    ));
    assert!(shows(body, &en().t("schedules-status-active")));
    assert!(shows(body, &en().t("schedules-last-none")));
    assert!(
        body.contains("class=\"flash") || body.contains("role=\"status\""),
        "flash shown"
    );
    // The other agent's page does not list it.
    let other = w.b.get(&schedules_tab(w.ws, "keeper")).await;
    assert!(!shows(&other.body, "Summarize yesterday's tickets"));
}

/// Spec 建立以私訊送達的排程: "DM me" makes the signed-in member the
/// recipient, whatever else the form carries.
#[tokio::test]
async fn dm_me_is_always_the_operator() {
    let mut w = world().await;
    w.h.add_admin(w.ws, BOB).await;
    let mut bob = w.h.login(BOB, "Bob").await;
    let page = agent_page(w.ws, "writer");
    let mut f = fields("Ping me", "0 8 * * *", "UTC", "dm");
    // Extra fields that try to name a recipient are ignored.
    f.push(("user_id", ALICE));
    f.push(("recipient", ALICE));
    f.push(("channel_key", ALICE));
    f.push(("channel_kind", "discord_dm"));
    let r = post_from_page(&mut bob, &page, &format!("{page}/schedules"), &f).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let all = schedules(&w, w.ws, &w.writer).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].channel_kind, "discord_dm");
    assert_eq!(all[0].channel_key, BOB, "recipient is the operator");
    assert_eq!(all[0].created_by, BOB);
    // Alice sees it as a DM to Bob, Bob as a DM to himself.
    let alice_view = w.b.get(&format!("{page}/schedules")).await;
    assert!(shows(
        &alice_view.body,
        &en().t1("schedules-delivery-dm", "name", "Bob")
    ));
    let bob_view = bob.get(&format!("{page}/schedules")).await;
    assert!(shows(&bob_view.body, &en().t("schedules-delivery-dm-you")));
}

/// Spec: no way to target another user with a direct message, and no
/// channel that is not bound to this agent.
#[tokio::test]
async fn destinations_outside_the_agent_or_operator_are_rejected() {
    let mut w = world().await;
    let _ = foreign(&w).await;
    let page = agent_page(w.ws, "writer");
    let attempts = [
        format!("dm:{BOB}"),
        format!("dm {BOB}"),
        format!("discord_dm:{BOB}"),
        format!("user:{BOB}"),
        format!("channel:{BOB}"),
        format!("channel:{CH_KEEPER}"),
        format!("channel:{CH_FOREIGN}"),
        format!("channel:{CH_LOOSE}"),
        CH_WRITER.to_string(),
        "keep".to_owned(),
        "channel:".to_owned(),
        String::new(),
    ];
    for d in &attempts {
        let r = post_from_page(
            &mut w.b,
            &page,
            &format!("{page}/schedules"),
            &fields("Leak", "0 9 * * *", "UTC", d),
        )
        .await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "delivery {d:?}: {}",
            r.body
        );
        assert!(
            r.body.contains("id=\"delivery-error\""),
            "field error for {d:?}"
        );
        assert!(shows(&r.body, "Leak"), "values kept for {d:?}");
    }
    assert!(schedules(&w, w.ws, &w.writer).await.is_empty());
    assert!(schedules(&w, w.ws, &w.keeper).await.is_empty());
}

/// Editing cannot redirect a schedule to another user either; "keep"
/// keeps the existing recipient, "dm" means the editor.
#[tokio::test]
async fn edit_cannot_target_another_user() {
    let w = world().await;
    w.h.add_admin(w.ws, BOB).await;
    let mut bob = w.h.login(BOB, "Bob").await;
    let id = direct(
        &w,
        w.ws,
        &w.writer,
        "0 9 * * *",
        ScheduleDelivery::direct_message("discord", ALICE),
    )
    .await;
    let edit = format!("{}/schedules/{id}", agent_page(w.ws, "writer"));
    let form = bob.get(&edit).await;
    assert_eq!(form.status, StatusCode::OK);
    // Bob cannot choose "DM to Alice"; only keep it.
    assert!(form.body.contains("value=\"keep\""));
    for d in [format!("dm:{ALICE}"), format!("channel:{ALICE}")] {
        let r = bob
            .post(&edit, &form.csrf(), &fields("x", "0 9 * * *", "UTC", &d))
            .await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{d}");
    }
    let s = &schedules(&w, w.ws, &w.writer).await[0];
    assert_eq!(
        (s.channel_kind.as_str(), s.channel_key.as_str()),
        ("discord_dm", ALICE)
    );

    let r = bob
        .post(
            &edit,
            &form.csrf(),
            &fields("kept", "0 9 * * *", "UTC", "keep"),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let s = &schedules(&w, w.ws, &w.writer).await[0];
    assert_eq!(s.channel_key, ALICE, "keep keeps the recipient");
    assert_eq!(s.prompt, "kept");

    let r = bob
        .post(
            &edit,
            &form.csrf(),
            &fields("mine", "0 9 * * *", "UTC", "dm"),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let s = &schedules(&w, w.ws, &w.writer).await[0];
    assert_eq!(s.channel_key, BOB, "dm means the editor");
}

/// Field validation: 422 with field errors, nothing created.
#[tokio::test]
async fn invalid_forms_are_422_with_field_errors() {
    let mut w = world().await;
    let page = agent_page(w.ws, "writer");
    let chan = format!("channel:{CH_WRITER}");
    let long = "x".repeat(4_001);
    let cases: Vec<(Vec<(&str, &str)>, &str)> = vec![
        (fields("p", "not a cron", "UTC", &chan), "cron"),
        (fields("p", "", "UTC", &chan), "cron"),
        (fields("p", "61 9 * * *", "UTC", &chan), "cron"),
        (fields("p", "* * * * *", "UTC", &chan), "cron"),
        (fields("p", "0 9 31 2 *", "UTC", &chan), "cron"),
        (fields("p", "0 9 * * *", "Mars/Olympus", &chan), "timezone"),
        (fields("p", "0 9 * * *", "", &chan), "timezone"),
        (fields("   ", "0 9 * * *", "UTC", &chan), "prompt"),
        (fields(&long, "0 9 * * *", "UTC", &chan), "prompt"),
    ];
    for (f, field) in &cases {
        let r = post_from_page(&mut w.b, &page, &format!("{page}/schedules"), f).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{f:?}: {}",
            r.body
        );
        assert!(
            r.body.contains(&format!("id=\"{field}-error\"")),
            "{field} error for {f:?}"
        );
        assert!(r.body.contains("aria-invalid=\"true\""));
    }
    assert!(schedules(&w, w.ws, &w.writer).await.is_empty());

    // The same on edit; the schedule is unchanged.
    let id = direct(&w, w.ws, &w.writer, "0 9 * * *", ch(CH_WRITER)).await;
    let before = schedules(&w, w.ws, &w.writer).await;
    let edit = format!("{page}/schedules/{id}");
    for (f, field) in &cases {
        let r = post_from_page(&mut w.b, &edit, &edit, f).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "edit {f:?}");
        assert!(r.body.contains(&format!("id=\"{field}-error\"")));
    }
    assert_eq!(schedules(&w, w.ws, &w.writer).await, before);
}

/// Validation messages follow the console language.
#[tokio::test]
async fn field_errors_are_localized() {
    let mut w = world().await;
    let page = agent_page(w.ws, "writer");
    for (al, lang) in [("ja", Lang::Ja), ("zh-TW", Lang::ZhHant), ("en", Lang::En)] {
        w.b.accept_language = Some(al.to_owned());
        let r = post_from_page(
            &mut w.b,
            &page,
            &format!("{page}/schedules"),
            &fields("", "0 9 * * *", "UTC", "dm"),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
        let tr = Tr::new(lang);
        assert!(
            shows(&r.body, &tr.t("schedules-error-prompt-required")),
            "{al}"
        );
    }
}

/// Spec 在 console 修改排程: changing the cron recomputes the next run.
#[tokio::test]
async fn edit_recomputes_next_run() {
    let mut w = world().await;
    // 2026-11-10 00:30 UTC = 08:30 Asia/Taipei.
    let t0: DateTime<Utc> = "2026-11-10T00:30:00Z".parse().unwrap();
    w.h.clock.set(t0);
    w.relogin().await;
    let id = direct(&w, w.ws, &w.writer, "0 9 * * *", ch(CH_WRITER)).await;
    let s0 = schedules(&w, w.ws, &w.writer).await[0].clone();
    assert_eq!(
        s0.next_run_at,
        "2026-11-10T01:00:00Z".parse::<DateTime<Utc>>().unwrap()
    );
    let edit = format!("{}/schedules/{id}", agent_page(w.ws, "writer"));
    let r = post_from_page(
        &mut w.b,
        &edit,
        &edit,
        &fields(
            "p",
            "0 8 * * *",
            "Asia/Taipei",
            &format!("channel:{CH_WRITER}"),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let s = schedules(&w, w.ws, &w.writer).await[0].clone();
    assert_eq!(s.cron, "0 8 * * *");
    // 08:00 Taipei has passed today: tomorrow 08:00 = 00:00 UTC on the 11th.
    assert_eq!(
        s.next_run_at,
        "2026-11-11T00:00:00Z".parse::<DateTime<Utc>>().unwrap()
    );
}

/// Pause, resume, run now and delete (through the confirmation page).
#[tokio::test]
async fn pause_resume_run_now_delete() {
    let mut w = world().await;
    let id = direct(&w, w.ws, &w.writer, "0 9 * * *", ch(CH_WRITER)).await;
    let base = format!("{}/schedules/{id}", agent_page(w.ws, "writer"));
    let page = agent_page(w.ws, "writer");
    let next0 = schedules(&w, w.ws, &w.writer).await[0].next_run_at;

    let r = post_from_page(&mut w.b, &page, &format!("{base}/pause"), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(schedules(&w, w.ws, &w.writer).await[0].paused);
    let shown = follow(&mut w.b, &r).await;
    assert!(shows(&shown.body, &en().t("schedules-status-paused")));
    assert!(shown.body.contains(&format!("{base}/resume")));

    let r = post_from_page(&mut w.b, &page, &format!("{base}/resume"), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(!schedules(&w, w.ws, &w.writer).await[0].paused);

    let r = post_from_page(&mut w.b, &page, &format!("{base}/run"), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    w.h.scheduler.wait_idle().await;
    let s = schedules(&w, w.ws, &w.writer).await[0].clone();
    assert_eq!(s.next_run_at, next0, "run now keeps the next run");
    let runs =
        w.h.store
            .tenant(w.ws)
            .list_runs(w.writer.key, id, 10)
            .await
            .unwrap();
    assert_eq!(runs.len(), 1, "one run started");

    let confirm = w.b.get(&format!("{base}/delete")).await;
    assert_eq!(confirm.status, StatusCode::OK);
    assert!(shows(&confirm.body, &en().t("schedules-delete-title")));
    assert!(shows(&confirm.body, "Prompt for 0 9 * * *"));
    // GET on the confirmation page deletes nothing.
    assert_eq!(schedules(&w, w.ws, &w.writer).await.len(), 1);
    let r =
        w.b.post(&format!("{base}/delete"), &confirm.csrf(), &[])
            .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(schedules(&w, w.ws, &w.writer).await.is_empty());
    // Deleting again is 404.
    let r = post_from_page(&mut w.b, &page, &format!("{base}/delete"), &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

/// Spec 操作其他 Agent 的排程: every schedule route of agent A with a
/// schedule id of agent B is 404, and B's schedule is untouched.
#[tokio::test]
async fn other_agents_schedules_are_not_found() {
    let mut w = world().await;
    let id = direct(&w, w.ws, &w.keeper, "0 9 * * *", ch(CH_KEEPER)).await;
    let before = schedules(&w, w.ws, &w.keeper).await;
    let page = agent_page(w.ws, "writer");
    let base = format!("{page}/schedules/{id}");
    let csrf = w.b.get(&page).await.csrf();
    assert_eq!(w.b.get(&base).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        w.b.get(&format!("{base}/delete")).await.status,
        StatusCode::NOT_FOUND
    );
    for action in ["pause", "resume", "run", "delete"] {
        let r = w.b.post(&format!("{base}/{action}"), &csrf, &[]).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{action}");
    }
    let r =
        w.b.post(
            &base,
            &csrf,
            &fields(
                "hijack",
                "0 8 * * *",
                "UTC",
                &format!("channel:{CH_WRITER}"),
            ),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    w.h.scheduler.wait_idle().await;
    assert_eq!(schedules(&w, w.ws, &w.keeper).await, before);
    assert!(
        w.h.store
            .tenant(w.ws)
            .list_runs(w.keeper.key, id, 10)
            .await
            .unwrap()
            .is_empty(),
        "no run started"
    );
}

/// Cross-workspace: a member of another workspace gets 404 on every
/// route, also with the same agent slug, and a schedule id of another
/// workspace under one's own agent is 404.
#[tokio::test]
async fn other_workspaces_schedules_are_not_found() {
    let mut w = world().await;
    let (fws, fspec, mut carol) = foreign(&w).await;
    let fid = direct(&w, fws, &fspec, "0 9 * * *", ch(CH_FOREIGN)).await;
    let mine = direct(&w, w.ws, &w.writer, "0 9 * * *", ch(CH_WRITER)).await;
    let f_before = schedules(&w, fws, &fspec).await;
    let m_before = schedules(&w, w.ws, &w.writer).await;

    // Carol (not a member of Acme) on Acme's URLs.
    let acme = agent_page(w.ws, "writer");
    let ccsrf = carol.get(&agent_page(fws, "writer")).await.csrf();
    assert_eq!(carol.get(&acme).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        carol.get(&format!("{acme}/schedules/new")).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        carol.get(&format!("{acme}/schedules/{mine}")).await.status,
        StatusCode::NOT_FOUND
    );
    for action in ["pause", "resume", "run", "delete"] {
        let r = carol
            .post(&format!("{acme}/schedules/{mine}/{action}"), &ccsrf, &[])
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{action}");
    }
    let r = carol
        .post(
            &format!("{acme}/schedules"),
            &ccsrf,
            &fields("x", "0 9 * * *", "UTC", "dm"),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Alice's own agent URL with Carol's schedule id.
    let csrf = w.b.get(&acme).await.csrf();
    let theirs = format!("{acme}/schedules/{fid}");
    assert_eq!(w.b.get(&theirs).await.status, StatusCode::NOT_FOUND);
    for action in ["pause", "resume", "run", "delete"] {
        let r = w.b.post(&format!("{theirs}/{action}"), &csrf, &[]).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{action}");
    }
    let r =
        w.b.post(
            &theirs,
            &csrf,
            &fields("x", "0 8 * * *", "UTC", &format!("channel:{CH_WRITER}")),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    w.h.scheduler.wait_idle().await;
    assert_eq!(schedules(&w, fws, &fspec).await, f_before);
    assert_eq!(schedules(&w, w.ws, &w.writer).await, m_before);
    // Neither page shows the other's prompt... both prompts are equal, so
    // check the ids instead.
    let mine_page = w.b.get(&acme).await;
    assert!(!mine_page.body.contains(&fid.to_string()));
    let their_page = carol.get(&agent_page(fws, "writer")).await;
    assert!(!their_page.body.contains(&mine.to_string()));
}

/// CSRF and Origin are checked on every schedule and proposal write.
#[tokio::test]
async fn schedule_and_proposal_writes_need_csrf() {
    let mut w = world().await;
    let id = direct(&w, w.ws, &w.writer, "0 9 * * *", ch(CH_WRITER)).await;
    let p = propose(
        &w,
        w.ws,
        &w.writer,
        ScheduleChange::Create(draft("0 7 * * *", ch(CH_WRITER))),
    )
    .await;
    let page = agent_page(w.ws, "writer");
    let csrf = w.b.get(&page).await.csrf();
    let targets = [
        (
            format!("{page}/schedules"),
            fields("x", "0 9 * * *", "UTC", "dm"),
        ),
        (
            format!("{page}/schedules/{id}"),
            fields("x", "0 8 * * *", "UTC", "dm"),
        ),
        (format!("{page}/schedules/{id}/pause"), vec![]),
        (format!("{page}/schedules/{id}/run"), vec![]),
        (format!("{page}/schedules/{id}/delete"), vec![]),
        (format!("{page}/proposals/{}/approve", p.id), vec![]),
        (format!("{page}/proposals/{}/reject", p.id), vec![]),
    ];
    for (path, f) in &targets {
        // No token.
        let r = w.b.post_with(path, f, &[(header::ORIGIN, ORIGIN)]).await;
        assert!(
            r.status.is_client_error() && r.status != StatusCode::NOT_FOUND,
            "{path}: {}",
            r.status
        );
        // Forged token.
        let r = w.b.post(path, "forged-token", f).await;
        assert!(
            r.status.is_client_error() && r.status != StatusCode::NOT_FOUND,
            "{path}: {}",
            r.status
        );
        // Good token, foreign origin.
        let mut all = vec![("csrf", csrf.as_str())];
        all.extend_from_slice(f);
        let r =
            w.b.post_with(path, &all, &[(header::ORIGIN, "https://evil.test")])
                .await;
        assert!(
            r.status.is_client_error() && r.status != StatusCode::NOT_FOUND,
            "{path}: {}",
            r.status
        );
    }
    let all = schedules(&w, w.ws, &w.writer).await;
    assert_eq!(all.len(), 1);
    assert!(!all[0].paused);
    assert_eq!(all[0].cron, "0 9 * * *");
    assert_eq!(proposal(&w, w.ws, &p).await.status, ProposalStatus::Pending);
    w.h.scheduler.wait_idle().await;
    assert!(
        w.h.store
            .tenant(w.ws)
            .list_runs(w.writer.key, id, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Signed-out requests change nothing.
#[tokio::test]
async fn signed_out_writes_change_nothing() {
    let w = world().await;
    let id = direct(&w, w.ws, &w.writer, "0 9 * * *", ch(CH_WRITER)).await;
    let p = propose(
        &w,
        w.ws,
        &w.writer,
        ScheduleChange::Create(draft("0 7 * * *", ch(CH_WRITER))),
    )
    .await;
    let mut anon = w.h.browser();
    let page = agent_page(w.ws, "writer");
    for path in [
        format!("{page}/schedules/{id}/delete"),
        format!("{page}/schedules/{id}/pause"),
        format!("{page}/proposals/{}/approve", p.id),
    ] {
        let r = anon
            .post_with(&path, &[], &[(header::ORIGIN, ORIGIN)])
            .await;
        assert_ne!(r.status, StatusCode::OK, "{path}");
    }
    assert_eq!(schedules(&w, w.ws, &w.writer).await.len(), 1);
    assert!(!schedules(&w, w.ws, &w.writer).await[0].paused);
    assert_eq!(proposal(&w, w.ws, &p).await.status, ProposalStatus::Pending);
}

/// Spec 超過排程數量上限: 10 per agent, pending create proposals counted;
/// the console refuses with a field error and hides "Add schedule".
#[tokio::test]
async fn limit_of_ten_counts_pending_proposals() {
    let mut w = world().await;
    for i in 0..7 {
        direct(&w, w.ws, &w.writer, &format!("{i} 9 * * *"), ch(CH_WRITER)).await;
    }
    let mut pending = Vec::new();
    for i in 0..3 {
        pending.push(
            propose(
                &w,
                w.ws,
                &w.writer,
                ScheduleChange::Create(draft(&format!("{i} 10 * * *"), ch(CH_WRITER))),
            )
            .await,
        );
    }
    let page = agent_page(w.ws, "writer");
    let shown = w.b.get(&format!("{page}/schedules")).await;
    assert!(shows(&shown.body, &en().t("schedules-limit-reached")));
    assert!(
        !shown.body.contains(&format!("{page}/schedules/new\"")),
        "add link hidden"
    );

    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/schedules"),
        &fields("eleventh", "30 11 * * *", "UTC", "dm"),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(
        shows(&r.body, &en().t1("schedules-error-limit", "max", 10))
            || r.body.contains("id=\"cron-error\"")
    );
    assert_eq!(schedules(&w, w.ws, &w.writer).await.len(), 7);

    // The other agent is not affected by writer's count.
    let kpage = agent_page(w.ws, "keeper");
    let r = post_from_page(
        &mut w.b,
        &kpage,
        &format!("{kpage}/schedules"),
        &fields("keeper one", "30 11 * * *", "UTC", "dm"),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    // Rejecting a pending proposal frees a slot.
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/proposals/{}/reject", pending[0].id),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/schedules"),
        &fields("eighth", "30 11 * * *", "UTC", "dm"),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(schedules(&w, w.ws, &w.writer).await.len(), 8);
    // Now 8 + 2 pending = 10 again: approving one of them is fine (it is
    // already counted), creating directly is not.
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/proposals/{}/approve", pending[1].id),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        proposal(&w, w.ws, &pending[1]).await.status,
        ProposalStatus::Approved
    );
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/schedules"),
        &fields("tenth+1", "45 11 * * *", "UTC", "dm"),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(schedules(&w, w.ws, &w.writer).await.len(), 9);
}

/// Spec 顯示私訊送達失敗: the list shows the last result and the reason a
/// direct message was not delivered.
#[tokio::test]
async fn list_shows_last_result_and_delivery_failure() {
    let mut w = world().await;
    let id = direct(
        &w,
        w.ws,
        &w.writer,
        "0 9 * * *",
        ScheduleDelivery::direct_message("discord", ALICE),
    )
    .await;
    let t = w.h.store.tenant(w.ws);
    let run = t.start_run(w.writer.key, id).await.unwrap().unwrap();
    t.finish_run(w.writer.key, run, RunStatus::Succeeded, "")
        .await
        .unwrap();
    t.record_delivery(
        w.writer.key,
        run,
        &DeliveryStatus::Failed {
            error: "Cannot send messages to this user (50007)".into(),
        },
    )
    .await
    .unwrap();
    let shown = w.b.get(&schedules_tab(w.ws, "writer")).await;
    assert!(shows(&shown.body, &en().t("schedules-run-succeeded")));
    assert!(shows(
        &shown.body,
        &en().t1(
            "schedules-delivery-failed",
            "error",
            "Cannot send messages to this user (50007)"
        )
    ));
    // A failed run is shown as failed.
    let id2 = direct(&w, w.ws, &w.writer, "0 10 * * *", ch(CH_WRITER)).await;
    let run2 = t.start_run(w.writer.key, id2).await.unwrap().unwrap();
    t.finish_run(w.writer.key, run2, RunStatus::Failed, "timeout")
        .await
        .unwrap();
    let shown = w.b.get(&schedules_tab(w.ws, "writer")).await;
    assert!(shows(&shown.body, &en().t("schedules-run-failed")));
}

// ----- a scheduler whose direct messages fail --------------------------------

struct Dir(Arc<AgentDirectory>);

impl ScheduleAgents for Dir {
    fn all(&self) -> Vec<AgentSpec> {
        self.0.all()
    }
    fn by_slug(&self, tenant: TenantId, slug: &AgentId) -> Option<AgentSpec> {
        self.0.by_slug(tenant, slug)
    }
}

struct Clk(Arc<TestClock>);

impl agents_scheduler::Clock for Clk {
    fn now(&self) -> DateTime<Utc> {
        agents_web::console::Clock::now(self.0.as_ref())
    }
}

/// A Discord adapter that records everything and refuses direct messages.
#[derive(Default)]
struct Closed {
    sent: Mutex<Vec<OutboundTarget>>,
}

#[async_trait]
impl ChannelAdapter for Closed {
    fn kind(&self) -> &'static str {
        "discord"
    }
    async fn run(&self, _handler: Arc<dyn InboundHandler>) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn send(
        &self,
        target: OutboundTarget,
        _msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError> {
        self.sent.lock().unwrap().push(target.clone());
        match target {
            OutboundTarget::DirectMessage { .. } => Err(ChannelError::Other(
                "Cannot send messages to this user".into(),
            )),
            OutboundTarget::NewConversation { channel_key, .. } => Ok(ConversationRef {
                channel_kind: "discord".into(),
                channel_key: channel_key.clone(),
                conversation_key: format!("thread-{channel_key}"),
            }),
            OutboundTarget::Conversation(c) => Ok(c),
        }
    }
    async fn indicate_working(&self, _c: &ConversationRef) -> Result<(), ChannelError> {
        Ok(())
    }
}

struct ClosedChannels(Arc<Closed>);

impl TenantChannels for ClosedChannels {
    fn channel(&self, _tenant: TenantId, kind: &str) -> Option<Arc<dyn ChannelAdapter>> {
        (kind == "discord").then(|| self.0.clone() as Arc<dyn ChannelAdapter>)
    }
    fn supports(&self, kind: &str) -> bool {
        kind == "discord"
    }
}

struct Echo;

#[async_trait]
impl ScheduledRunner for Echo {
    async fn run(&self, _agent: &AgentSpec, schedule: &Schedule) -> ScheduledRun {
        ScheduledRun {
            succeeded: true,
            text: format!("result of {}", schedule.prompt),
            detail: String::new(),
            conversation: None,
        }
    }
    async fn delivered(&self, _a: &AgentSpec, _r: &ScheduledRun, _c: &ConversationRef) {}
}

/// Spec 私訊送不出去: "Run now" of a direct-message schedule whose
/// recipient closed DMs records the failure, shows it in the list, sends
/// nothing to any channel and keeps the schedule active.
#[tokio::test]
async fn failed_direct_message_never_falls_back_to_a_channel() {
    let closed = Arc::new(Closed::default());
    let c2 = closed.clone();
    let h = H::with_scheduler(Box::new(move |store, directory, clock| {
        Scheduler::new(SchedulerDeps {
            store,
            runner: Arc::new(Echo),
            channels: Arc::new(ClosedChannels(c2)),
            agents: Arc::new(Dir(directory)),
            clock: Arc::new(Clk(clock)),
            settings: SchedulerSettings::default(),
            gate: Arc::new(AllowAll),
        })
    }))
    .await;
    let mut w = world_with(h).await;
    let page = agent_page(w.ws, "writer");
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/schedules"),
        &fields("Private digest", "0 9 * * *", "UTC", "dm"),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let id = schedules(&w, w.ws, &w.writer).await[0].id;
    let r = post_from_page(&mut w.b, &page, &format!("{page}/schedules/{id}/run"), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    w.h.scheduler.wait_idle().await;

    let sent = closed.sent.lock().unwrap().clone();
    assert!(
        sent.iter().all(
            |t| matches!(t, OutboundTarget::DirectMessage { user_id, .. } if user_id == ALICE)
        ),
        "only a DM to the operator was attempted: {sent:?}"
    );
    assert!(!sent.is_empty(), "the DM was attempted");
    let runs =
        w.h.store
            .tenant(w.ws)
            .list_runs(w.writer.key, id, 10)
            .await
            .unwrap();
    assert_eq!(runs.len(), 1);
    assert!(
        matches!(&runs[0].delivery, Some(DeliveryStatus::Failed { .. })),
        "{:?}",
        runs[0].delivery
    );
    let s = &schedules(&w, w.ws, &w.writer).await[0];
    assert!(!s.paused, "schedule stays active");
    let shown = w.b.get(&format!("{page}/schedules")).await;
    let tr = en();
    let prefix = tr.t1("schedules-delivery-failed", "error", "\u{0}");
    let prefix = prefix
        .split('\u{0}')
        .next()
        .unwrap()
        .trim_end_matches('\u{2068}');
    assert!(shows(&shown.body, prefix), "delivery failure shown");
}

// ===========================================================================
// 4.2 proposals
// ===========================================================================

/// Pending proposals: count on the overview (this workspace only), the
/// card content on the agent page (this agent only).
#[tokio::test]
async fn pending_proposals_on_overview_and_agent_page() {
    let mut w = world().await;
    let (fws, fspec, _carol) = foreign(&w).await;
    let overview = format!("/console/w/{}", w.ws);
    let r = w.b.get(&overview).await;
    assert!(!r.body.contains("id=\"pending-proposals\""));

    let mut d = draft("0 9 * * 1", ch(CH_WRITER));
    d.prompt = "List this week's meetings\nand deadlines".into();
    let p1 = propose(&w, w.ws, &w.writer, ScheduleChange::Create(d)).await;
    let p2 = propose(
        &w,
        w.ws,
        &w.writer,
        ScheduleChange::Create(draft(
            "0 18 * * *",
            ScheduleDelivery::direct_message("discord", REQUESTER),
        )),
    )
    .await;
    let kp = propose(
        &w,
        w.ws,
        &w.keeper,
        ScheduleChange::Create(ScheduleDraftInput {
            prompt: "keeper secret prompt".into(),
            ..draft("0 9 * * *", ch(CH_KEEPER))
        }),
    )
    .await;
    // Foreign proposals never count here.
    for i in 0..4 {
        propose(
            &w,
            fws,
            &fspec,
            ScheduleChange::Create(ScheduleDraftInput {
                prompt: "foreign secret prompt".into(),
                ..draft(&format!("{i} 9 * * *"), ch(CH_FOREIGN))
            }),
        )
        .await;
    }

    let r = w.b.get(&overview).await;
    assert!(r.body.contains("id=\"pending-proposals\""));
    assert!(
        shows(&r.body, &en().n("overview-proposals-pending", "count", 3)),
        "count 3 on overview"
    );
    assert!(!shows(&r.body, "foreign secret prompt"));

    let page = w.b.get(&schedules_tab(w.ws, "writer")).await;
    for p in [&p1, &p2] {
        assert!(page.body.contains(&format!(
            "{}/proposals/{}/approve",
            agent_page(w.ws, "writer"),
            p.id
        )));
        assert!(page.body.contains(&format!(
            "{}/proposals/{}/reject",
            agent_page(w.ws, "writer"),
            p.id
        )));
    }
    assert!(
        !page.body.contains(&kp.id.to_string()),
        "other agent's proposal on writer page"
    );
    assert!(!shows(&page.body, "keeper secret prompt"));
    assert!(!shows(&page.body, "foreign secret prompt"));
    // Card content: kind, full prompt, cron, zone, destination, requester.
    assert!(shows(&page.body, &en().t("proposals-kind-create")));
    assert!(
        shows(&page.body, "List this week's meetings\nand deadlines")
            || shows(&page.body, "List this week&#39;s meetings")
    );
    assert!(page.body.contains("0 9 * * 1"));
    assert!(page.body.contains("Asia/Taipei"));
    assert!(shows(
        &page.body,
        &en().t1("schedules-delivery-channel", "channel", CH_WRITER)
    ));
    assert!(page.body.contains(REQUESTER), "requester shown");
    assert!(shows(&page.body, &en().t("proposals-field-next-run")));
}

/// Spec 修改提案顯示差異: an update proposal shows before and after.
#[tokio::test]
async fn update_proposal_shows_the_difference() {
    let mut w = world().await;
    let id = direct(&w, w.ws, &w.writer, "0 9 * * *", ch(CH_WRITER)).await;
    propose(
        &w,
        w.ws,
        &w.writer,
        ScheduleChange::Update {
            id,
            changes: ScheduleChanges {
                cron: Some("0 8 * * *".into()),
                ..Default::default()
            },
        },
    )
    .await;
    let page = w.b.get(&schedules_tab(w.ws, "writer")).await;
    let body = &page.body;
    assert!(shows(body, &en().t("proposals-kind-update")));
    let before = body.find("0 9 * * *").expect("old cron shown");
    let after = body.rfind("0 8 * * *").expect("new cron shown");
    assert!(body.contains("<del"), "old value marked as removed");
    assert!(before < after || body.matches("0 8 * * *").count() >= 1);
}

/// Spec 在 console 核准: the change applies like a direct one, the
/// recipient of a DM schedule is the requester (not the approver), the
/// decision is recorded and broadcast for the Discord side.
#[tokio::test]
async fn approving_applies_and_emits_the_discord_event() {
    let mut w = world().await;
    let mut events = w.h.scheduler.proposal_events();
    let p = propose(
        &w,
        w.ws,
        &w.writer,
        ScheduleChange::Create(draft(
            "0 9 * * *",
            ScheduleDelivery::direct_message("discord", REQUESTER),
        )),
    )
    .await;
    let page = agent_page(w.ws, "writer");
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/proposals/{}/approve", p.id),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(r.location().contains(&page));

    let all = schedules(&w, w.ws, &w.writer).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].channel_kind, "discord_dm");
    assert_eq!(
        all[0].channel_key, REQUESTER,
        "DM goes to the requester, not the approver"
    );
    assert!(!all[0].paused);

    let stored = proposal(&w, w.ws, &p).await;
    assert_eq!(stored.status, ProposalStatus::Approved);
    assert_eq!(stored.decided_by.as_deref(), Some(ALICE));
    assert!(stored.decided_at.is_some());

    let ev = next_event(&mut events).await;
    assert_eq!(ev.tenant_id, w.ws);
    assert_eq!(ev.agent, w.writer.id);
    assert_eq!(ev.source, DecisionSource::Console);
    assert_eq!(ev.proposal.id, p.id);
    assert_eq!(ev.proposal.status, ProposalStatus::Approved);
    assert_eq!(ev.proposal.decided_by.as_deref(), Some(ALICE));
    assert_eq!(
        ev.proposal.origin.thread_id,
        origin().thread_id,
        "thread to reply in"
    );
    assert!(ev.next_run_at.is_some());

    // The page: no longer pending, in the history with requester, decider,
    // time and result.
    let shown = follow(&mut w.b, &r).await;
    assert!(!shown.body.contains(&format!("proposals/{}/approve", p.id)));
    let body = &shown.body;
    assert!(shows(body, &en().t("proposals-status-approved")));
    assert!(body.contains(REQUESTER));
    assert!(shows(body, "Alice"), "decider shown by name");

    // Approving again changes nothing and emits nothing new.
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/proposals/{}/approve", p.id),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(schedules(&w, w.ws, &w.writer).await.len(), 1);
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/proposals/{}/reject", p.id),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        proposal(&w, w.ws, &p).await.status,
        ProposalStatus::Approved
    );
    no_event(&mut events);
}

/// Spec 拒絕提案: nothing is changed, the rejection is recorded and
/// broadcast.
#[tokio::test]
async fn rejecting_changes_nothing() {
    let mut w = world().await;
    let id = direct(&w, w.ws, &w.writer, "0 9 * * *", ch(CH_WRITER)).await;
    let before = schedules(&w, w.ws, &w.writer).await;
    let mut events = w.h.scheduler.proposal_events();
    let p = propose(&w, w.ws, &w.writer, ScheduleChange::Delete { id }).await;
    let page = agent_page(w.ws, "writer");
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/proposals/{}/reject", p.id),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(schedules(&w, w.ws, &w.writer).await, before);
    let stored = proposal(&w, w.ws, &p).await;
    assert_eq!(stored.status, ProposalStatus::Rejected);
    assert_eq!(stored.decided_by.as_deref(), Some(ALICE));
    let ev = next_event(&mut events).await;
    assert_eq!(ev.source, DecisionSource::Console);
    assert_eq!(ev.proposal.status, ProposalStatus::Rejected);
    let shown = follow(&mut w.b, &r).await;
    assert!(shows(&shown.body, &en().t("proposals-status-rejected")));
}

/// Spec 核准時排程已不合法: the target was deleted; approval applies
/// nothing and shows the reason.
#[tokio::test]
async fn approving_a_stale_proposal_reports_the_reason() {
    let mut w = world().await;
    let id = direct(&w, w.ws, &w.writer, "0 9 * * *", ch(CH_WRITER)).await;
    let p = propose(
        &w,
        w.ws,
        &w.writer,
        ScheduleChange::Update {
            id,
            changes: ScheduleChanges {
                cron: Some("0 8 * * *".into()),
                ..Default::default()
            },
        },
    )
    .await;
    let page = agent_page(w.ws, "writer");
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/schedules/{id}/delete"),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/proposals/{}/approve", p.id),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        schedules(&w, w.ws, &w.writer).await.is_empty(),
        "nothing recreated"
    );
    assert_eq!(proposal(&w, w.ws, &p).await.status, ProposalStatus::Failed);
    let shown = follow(&mut w.b, &r).await;
    assert!(shows(
        &shown.body,
        &en().t("proposals-failure-target-missing")
    ));
}

/// Spec 提案過期: after 24 hours the proposal cannot be approved, nothing
/// is created, it shows as expired with "nobody" as decider, and the
/// expiry is broadcast.
#[tokio::test]
async fn expired_proposals_cannot_be_approved() {
    let mut w = world().await;
    let p = propose(
        &w,
        w.ws,
        &w.writer,
        ScheduleChange::Create(draft("0 9 * * *", ch(CH_WRITER))),
    )
    .await;
    let page = agent_page(w.ws, "writer");
    // Just before expiry it is still pending on the page.
    w.h.clock
        .advance(Duration::hours(24) - Duration::seconds(5));
    w.relogin().await;
    let shown = w.b.get(&format!("{page}/schedules")).await;
    assert!(shown.body.contains(&format!("proposals/{}/approve", p.id)));
    let csrf = shown.csrf();
    w.h.clock.advance(Duration::seconds(10));
    let mut events = w.h.scheduler.proposal_events();
    let r =
        w.b.post(&format!("{page}/proposals/{}/approve", p.id), &csrf, &[])
            .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(schedules(&w, w.ws, &w.writer).await.is_empty());
    let stored = proposal(&w, w.ws, &p).await;
    assert_eq!(stored.status, ProposalStatus::Expired);
    assert_eq!(stored.decided_by, None, "expiry has no decider");
    let ev = next_event(&mut events).await;
    assert_eq!(ev.proposal.id, p.id);
    assert_eq!(ev.source, DecisionSource::Expiry);
    let shown = follow(&mut w.b, &r).await;
    assert!(shows(&shown.body, &en().t("proposals-flash-expired")));
    assert!(shows(&shown.body, &en().t("proposals-status-expired")));
    assert!(shows(&shown.body, &en().t("proposals-decider-none")));
    assert!(!shown.body.contains(&format!("proposals/{}/approve", p.id)));
    // An expired create no longer takes a slot.
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/proposals/{}/reject", p.id),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(proposal(&w, w.ws, &p).await.status, ProposalStatus::Expired);
}

/// The scheduler's tick sweeps expired proposals: afterwards the overview
/// no longer counts them, the agent page no longer offers them for
/// approval and the history shows them as expired, and they no longer take
/// a schedule slot. (Between expiry and the next tick, at most one tick
/// interval, the page may still list them; approving then is refused, see
/// `expired_proposals_cannot_be_approved`.)
#[tokio::test]
async fn swept_expired_proposals_leave_the_pending_lists() {
    let mut w = world().await;
    for i in 0..10 {
        propose(
            &w,
            w.ws,
            &w.writer,
            ScheduleChange::Create(draft(&format!("{i} 9 * * *"), ch(CH_WRITER))),
        )
        .await;
    }
    w.h.clock.advance(Duration::hours(25));
    let mut events = w.h.scheduler.proposal_events();
    w.h.scheduler.tick().await.unwrap();
    for _ in 0..10 {
        assert_eq!(next_event(&mut events).await.source, DecisionSource::Expiry);
    }
    w.relogin().await;
    let r = w.b.get(&format!("/console/w/{}", w.ws)).await;
    assert!(
        !r.body.contains("id=\"pending-proposals\""),
        "expired proposals still counted as pending on the overview"
    );
    let page = w.b.get(&schedules_tab(w.ws, "writer")).await;
    assert!(
        !page.body.contains("/approve\""),
        "expired proposal offered"
    );
    assert!(shows(&page.body, &en().t("proposals-status-expired")));
    assert!(shows(&page.body, &en().t("proposals-decider-none")));
    // The ten expired creates no longer count towards the limit.
    let path = agent_page(w.ws, "writer");
    let r = post_from_page(
        &mut w.b,
        &path,
        &format!("{path}/schedules"),
        &fields("after expiry", "0 9 * * *", "UTC", "dm"),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
}

/// Spec 其他 workspace 的提案 / other agents: 404 and unaffected.
#[tokio::test]
async fn proposals_of_other_agents_and_workspaces_are_not_found() {
    let mut w = world().await;
    let (fws, fspec, mut carol) = foreign(&w).await;
    let kp = propose(
        &w,
        w.ws,
        &w.keeper,
        ScheduleChange::Create(draft("0 9 * * *", ch(CH_KEEPER))),
    )
    .await;
    let fp = propose(
        &w,
        fws,
        &fspec,
        ScheduleChange::Create(draft("0 9 * * *", ch(CH_FOREIGN))),
    )
    .await;
    let mp = propose(
        &w,
        w.ws,
        &w.writer,
        ScheduleChange::Create(draft("0 9 * * *", ch(CH_WRITER))),
    )
    .await;
    let mut events = w.h.scheduler.proposal_events();
    let page = agent_page(w.ws, "writer");
    let csrf = w.b.get(&page).await.csrf();
    for verb in ["approve", "reject"] {
        // Keeper's proposal under writer.
        let r =
            w.b.post(&format!("{page}/proposals/{}/{verb}", kp.id), &csrf, &[])
                .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{verb} other agent");
        // Foreign proposal under Alice's agent with the same slug.
        let r =
            w.b.post(&format!("{page}/proposals/{}/{verb}", fp.id), &csrf, &[])
                .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{verb} other workspace");
        // Foreign workspace's URL (Alice is not a member).
        let r =
            w.b.post(
                &format!("{}/proposals/{}/{verb}", agent_page(fws, "writer"), fp.id),
                &csrf,
                &[],
            )
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{verb} foreign URL");
        // Malformed id.
        let r =
            w.b.post(&format!("{page}/proposals/nope/{verb}"), &csrf, &[])
                .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND);
        // Carol, a non-member, on Alice's proposal.
        let ccsrf = carol.get(&agent_page(fws, "writer")).await.csrf();
        let r = carol
            .post(&format!("{page}/proposals/{}/{verb}", mp.id), &ccsrf, &[])
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{verb} by non-member");
        // Carol, on her own agent's URL with Alice's proposal id.
        let r = carol
            .post(
                &format!("{}/proposals/{}/{verb}", agent_page(fws, "writer"), mp.id),
                &ccsrf,
                &[],
            )
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{verb} cross id");
    }
    for (ws, p) in [(w.ws, &kp), (fws, &fp), (w.ws, &mp)] {
        assert_eq!(proposal(&w, ws, p).await.status, ProposalStatus::Pending);
    }
    assert!(schedules(&w, w.ws, &w.keeper).await.is_empty());
    assert!(schedules(&w, fws, &fspec).await.is_empty());
    assert!(schedules(&w, w.ws, &w.writer).await.is_empty());
    no_event(&mut events);
}

/// A signed-in Discord user who is not a member of the workspace (so not
/// an admin) cannot see or decide its proposals.
#[tokio::test]
async fn non_member_cannot_see_or_decide() {
    let w = world().await;
    let p = propose(
        &w,
        w.ws,
        &w.writer,
        ScheduleChange::Create(draft("0 9 * * *", ch(CH_WRITER))),
    )
    .await;
    // The requester signs in to the console but is not a member.
    let mut req = w.h.login(REQUESTER, "Requester").await;
    let page = agent_page(w.ws, "writer");
    assert_eq!(req.get(&page).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        req.get(&format!("/console/w/{}", w.ws)).await.status,
        StatusCode::NOT_FOUND
    );
    // Get some token from a page that renders for any signed-in user.
    let home = req.get("/console").await;
    let csrf = if home.body.contains("name=\"csrf\"") {
        home.csrf()
    } else {
        "none".to_owned()
    };
    let r = req
        .post(&format!("{page}/proposals/{}/approve", p.id), &csrf, &[])
        .await;
    assert!(r.status.is_client_error(), "{}", r.status);
    assert_eq!(proposal(&w, w.ws, &p).await.status, ProposalStatus::Pending);
    assert!(schedules(&w, w.ws, &w.writer).await.is_empty());
}

/// History covers 30 days: requester, decider, time and result; older
/// proposals and other agents' proposals are not shown.
#[tokio::test]
async fn history_covers_thirty_days_for_this_agent() {
    let mut w = world().await;
    let page = agent_page(w.ws, "writer");
    let t0 = w.h.clock_now();
    let old = propose(
        &w,
        w.ws,
        &w.writer,
        ScheduleChange::Create(ScheduleDraftInput {
            prompt: "ancient proposal".into(),
            ..draft("0 9 * * *", ch(CH_WRITER))
        }),
    )
    .await;
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/proposals/{}/reject", old.id),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    w.h.clock.set(t0 + Duration::days(31));
    w.relogin().await;
    let recent = propose(
        &w,
        w.ws,
        &w.writer,
        ScheduleChange::Create(ScheduleDraftInput {
            prompt: "recent proposal".into(),
            ..draft("0 9 * * *", ch(CH_WRITER))
        }),
    )
    .await;
    let other = propose(
        &w,
        w.ws,
        &w.keeper,
        ScheduleChange::Create(ScheduleDraftInput {
            prompt: "keeper history".into(),
            ..draft("0 9 * * *", ch(CH_KEEPER))
        }),
    )
    .await;
    let kpage = agent_page(w.ws, "keeper");
    let r = post_from_page(
        &mut w.b,
        &kpage,
        &format!("{kpage}/proposals/{}/reject", other.id),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let r = post_from_page(
        &mut w.b,
        &page,
        &format!("{page}/proposals/{}/approve", recent.id),
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let shown = w.b.get(&format!("{page}/schedules")).await;
    let body = &shown.body;
    assert!(shows(body, "recent proposal"));
    assert!(!shows(body, "ancient proposal"), "older than 30 days shown");
    assert!(
        !shows(body, "keeper history"),
        "other agent's history shown"
    );
    assert!(body.contains(REQUESTER));
    assert!(shows(body, "Alice"));
    assert!(shows(body, &en().t("proposals-status-approved")));
    // The decision time is shown.
    let decided = w.h.clock_now().format("%Y-%m-%d").to_string();
    assert!(body.contains(&decided), "decision date shown");
}

// ===========================================================================
// 4.3 schedule tools switch, i18n
// ===========================================================================

/// The agent edit page has the "let the agent help manage schedules"
/// switch; on by default; saving with it off stores false; a form without
/// it keeps the stored value; other agents are unaffected.
#[tokio::test]
async fn schedule_tools_switch() {
    let mut w = world().await;
    let t = w.h.store.tenant(w.ws);
    assert_eq!(
        t.schedule_tools_enabled(w.writer.key).await.unwrap(),
        Some(true)
    );
    let page = agent_page(w.ws, "writer");
    let form = w.b.get(&format!("{page}/tools")).await;
    assert!(form.body.contains("name=\"schedule_tools\""));
    assert!(shows(
        &form.body,
        &Tr::new(Lang::En).t("agents-schedule-tools")
    ));

    let mut f = agent_form("Writer", "writer", MODEL_B);
    f.push(("schedule_tools", "0"));
    let r = w.b.post(&page, &form.csrf(), &f).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        t.schedule_tools_enabled(w.writer.key).await.unwrap(),
        Some(false)
    );
    assert_eq!(
        t.schedule_tools_enabled(w.keeper.key).await.unwrap(),
        Some(true)
    );
    let form = w.b.get(&format!("{page}/tools")).await;
    let at = form
        .body
        .find("type=\"checkbox\" name=\"schedule_tools\"")
        .unwrap();
    let tag_end = form.body[at..].find('>').unwrap();
    assert!(
        !form.body[at..at + tag_end].contains("checked"),
        "shown off"
    );

    // A form without the field keeps the stored value.
    let f = agent_form("Writer", "writer", MODEL_B);
    let r = w.b.post(&page, &form.csrf(), &f).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        t.schedule_tools_enabled(w.writer.key).await.unwrap(),
        Some(false)
    );

    // Hidden 0 then checkbox 1 (what a browser sends when checked).
    let mut f = agent_form("Writer", "writer", MODEL_B);
    f.push(("schedule_tools", "0"));
    f.push(("schedule_tools", "1"));
    let r = w.b.post(&page, &form.csrf(), &f).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        t.schedule_tools_enabled(w.writer.key).await.unwrap(),
        Some(true)
    );

    // A non-member cannot flip it.
    let (fws, _fspec, mut carol) = foreign(&w).await;
    let ccsrf = carol.get(&agent_page(fws, "writer")).await.csrf();
    let mut f = agent_form("Writer", "writer", MODEL_B);
    f.push(("schedule_tools", "0"));
    let r = carol.post(&page, &ccsrf, &f).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(
        t.schedule_tools_enabled(w.writer.key).await.unwrap(),
        Some(true)
    );
}

/// A new agent created with the switch off starts with it off.
#[tokio::test]
async fn new_agent_with_schedule_tools_off() {
    let mut w = world().await;
    let mut f = agent_form("Quiet", "quiet", MODEL_B);
    f.push(("schedule_tools", "0"));
    let r =
        w.b.submit(
            &format!("/console/w/{}/agents/new", w.ws),
            &format!("/console/w/{}/agents", w.ws),
            &f,
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let spec = w.h.agent(w.ws, "quiet").unwrap();
    assert_eq!(
        w.h.store
            .tenant(w.ws)
            .schedule_tools_enabled(spec.key)
            .await
            .unwrap(),
        Some(false)
    );
}

fn ftl_keys(path: &std::path::Path) -> std::collections::BTreeSet<String> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    text.lines()
        .filter(|l| !l.starts_with(' ') && !l.starts_with('#') && !l.starts_with('\t'))
        .filter_map(|l| l.split_once(" =").map(|(k, _)| k.trim().to_owned()))
        .filter(|k| !k.is_empty())
        .collect()
}

/// Every new string exists in en / zh-Hant / ja, and the console copy and
/// the UX review copy of the locales are identical.
#[test]
fn schedule_strings_in_all_locales_and_both_copies() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let docs = root.join("../../docs/console-ux/locales");
    let web = root.join("locales");
    let en = ftl_keys(&web.join("en/console.ftl"));
    let new: Vec<&String> = en
        .iter()
        .filter(|k| {
            k.starts_with("schedules-")
                || k.starts_with("proposals-")
                || k.starts_with("agents-schedule-tools")
                || *k == "overview-proposals-pending"
        })
        .collect();
    assert!(new.len() > 40, "schedule strings present: {}", new.len());
    for lang in ["en", "zh-Hant", "ja"] {
        let a = ftl_keys(&web.join(format!("{lang}/console.ftl")));
        let b = ftl_keys(&docs.join(format!("{lang}/console.ftl")));
        assert_eq!(a, b, "{lang}: both copies have the same keys");
        for k in &new {
            assert!(a.contains(*k), "{lang} lacks {k}");
        }
        let fa = std::fs::read_to_string(web.join(format!("{lang}/console.ftl"))).unwrap();
        let fb = std::fs::read_to_string(docs.join(format!("{lang}/console.ftl"))).unwrap();
        assert_eq!(fa, fb, "{lang}: the two copies are identical");
    }
}

/// The new pages render in every language without missing strings.
#[tokio::test]
async fn schedule_pages_render_in_every_language() {
    let mut w = world().await;
    let id = direct(&w, w.ws, &w.writer, "0 9 * * *", ch(CH_WRITER)).await;
    propose(
        &w,
        w.ws,
        &w.writer,
        ScheduleChange::Update {
            id,
            changes: ScheduleChanges {
                cron: Some("0 8 * * *".into()),
                ..Default::default()
            },
        },
    )
    .await;
    let page = agent_page(w.ws, "writer");
    let urls = [
        page.clone(),
        format!("{page}/schedules/new"),
        format!("{page}/schedules/{id}"),
        format!("{page}/schedules/{id}/delete"),
        format!("/console/w/{}", w.ws),
    ];
    for (al, lang) in [("en", "en"), ("zh-TW", "zh-Hant"), ("ja", "ja")] {
        w.b.accept_language = Some(al.to_owned());
        for u in &urls {
            let r = w.b.get(u).await;
            assert_eq!(r.status, StatusCode::OK, "{u} {al}");
            assert_eq!(r.html_lang(), lang, "{u}");
            for marker in ["schedules-", "proposals-", "agents-schedule-tools"] {
                assert!(
                    !r.body.contains(&format!(">{marker}")),
                    "untranslated key {marker}* on {u} in {al}"
                );
            }
        }
    }
}

trait ClockNow {
    fn clock_now(&self) -> DateTime<Utc>;
}

impl ClockNow for H {
    fn clock_now(&self) -> DateTime<Utc> {
        agents_web::console::Clock::now(self.clock.as_ref())
    }
}
