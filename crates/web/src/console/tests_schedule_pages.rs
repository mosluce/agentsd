//! agent-schedules tasks 4.1–4.3: the agent page's schedules section,
//! schedule pages, pending proposals and the schedule tools switch.

use agents_core::{AgentId, AgentSpec};
use agents_scheduler::{
    Actor, DecisionSource, ProposalEvent, ScheduleChange, ScheduleChanges, ScheduleDelivery,
    ScheduleDraftInput, ScheduleService,
};
use agents_store::{
    DeliveryStatus, ProposalOrigin, ProposalStatus, RunStatus, Schedule, ScheduleId,
    ScheduleProposal,
};

use super::*;

const CHANNEL: &str = "1210000000000000001";
const REQUESTER: &str = "100000000000000009";

struct Ctx {
    h: Harness,
    b: Browser,
    ws: TenantId,
    agent: AgentSpec,
}

/// Mei (OWNER) owns a workspace with the agent `writer`, bound to
/// [`CHANNEL`].
async fn ctx() -> Ctx {
    let h = Harness::new().await;
    let mut b = h.signed_in(OWNER, "Mei Chen").await;
    let ws = h.workspace("Acme", OWNER).await;
    let resp = create_agent(&mut b, ws, "Writer", "writer").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let agent = h.agent(ws, "writer").unwrap();
    h.store
        .tenant(ws)
        .bind_channel("discord", CHANNEL, agent.key, OWNER)
        .await
        .unwrap();
    Ctx { h, b, ws, agent }
}

impl Ctx {
    fn url(&self, suffix: &str) -> String {
        format!("/console/w/{}/agents/writer{suffix}", self.ws)
    }

    fn svc(&self) -> ScheduleService {
        self.h.scheduler.service(self.ws)
    }

    /// The agent page's schedules tab (console-visual-redesign D10).
    async fn page(&mut self) -> Resp {
        let url = self.url("/schedules");
        let resp = self.b.get(&url).await;
        assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
        resp
    }

    async fn csrf(&mut self) -> String {
        self.page().await.csrf()
    }

    async fn schedules(&self) -> Vec<Schedule> {
        self.h
            .store
            .tenant(self.ws)
            .list_schedules(self.agent.key)
            .await
            .unwrap()
    }

    async fn create(&mut self, fields: &[(&str, &str)]) -> Resp {
        let csrf = self.csrf().await;
        let url = self.url("/schedules");
        self.b.post(&url, &csrf, fields).await
    }

    /// A schedule created directly through the service.
    async fn schedule(&self, cron: &str, delivery: ScheduleDelivery) -> ScheduleId {
        self.svc()
            .create(
                &self.agent.id,
                &Actor::Member(OWNER.into()),
                ScheduleDraftInput {
                    cron: cron.into(),
                    timezone: "Asia/Taipei".into(),
                    prompt: "Summarize yesterday".into(),
                    delivery,
                },
            )
            .await
            .unwrap()
            .id
    }

    async fn propose(&self, change: ScheduleChange) -> ScheduleProposal {
        self.svc()
            .propose(
                &self.agent.id,
                &Actor::Agent {
                    run_id: "run-1".into(),
                    requester: REQUESTER.into(),
                },
                change,
                ProposalOrigin {
                    guild_id: Some("g1".into()),
                    channel_id: Some(CHANNEL.into()),
                    thread_id: Some("t1".into()),
                    channel_kind: None,
                },
            )
            .await
            .unwrap()
    }
}

fn channel() -> ScheduleDelivery {
    ScheduleDelivery::channel("discord", CHANNEL)
}

fn create_fields<'a>(cron: &'a str, delivery: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("prompt", "Summarize yesterday's tasks"),
        ("cron", cron),
        ("timezone", "Asia/Taipei"),
        ("delivery", delivery),
    ]
}

fn draft(cron: &str) -> ScheduleDraftInput {
    ScheduleDraftInput {
        cron: cron.into(),
        timezone: "Asia/Taipei".into(),
        prompt: "Plan the week".into(),
        delivery: channel(),
    }
}

// ----- 4.1 schedules ---------------------------------------------------------

#[tokio::test]
async fn create_channel_schedule_from_the_agent_page() {
    let mut c = ctx().await;
    let tr = Tr::new(Lang::En);
    let page = c.page().await;
    assert!(has(&page.body, &tr.t("schedules-empty")));
    assert!(page.body.contains(&format!("{}/schedules/new", c.url(""))));

    let form = c.b.get(&c.url("/schedules/new")).await;
    assert_eq!(form.status, StatusCode::OK);
    // Only the agent's channels and "DM me" are offered.
    assert!(form.body.contains(&format!("value=\"channel:{CHANNEL}\"")));
    assert!(form.body.contains("value=\"dm\""));
    assert_eq!(form.body.matches("<option value=\"channel:").count(), 1);
    assert!(!form.body.contains("value=\"keep\""));

    let resp = c
        .create(&create_fields("0 9 * * *", &format!("channel:{CHANNEL}")))
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), c.url("/schedules"));
    let s = c.schedules().await;
    assert_eq!(s.len(), 1);
    assert_eq!(
        (s[0].channel_kind.as_str(), s[0].channel_key.as_str()),
        ("discord", CHANNEL)
    );
    assert_eq!(s[0].created_by, OWNER);
    assert_eq!(s[0].timezone, "Asia/Taipei");

    // Now 2026-11-10 17:00 in Taipei: the next run is tomorrow 09:00.
    let page = c.page().await;
    assert!(has(
        &page.body,
        &tr.msg(
            &Message::new("schedules-flash-created")
                .text("next", "2026-11-11 09:00")
                .text("timezone", "Asia/Taipei")
        )
    ));
    assert!(page.body.contains("Summarize yesterday"));
    assert!(page.body.contains("0 9 * * *"));
    assert!(has(
        &page.body,
        &tr.t1("schedules-delivery-channel", "channel", CHANNEL)
    ));
    assert!(has(&page.body, &tr.t("schedules-status-active")));
    assert!(has(&page.body, &tr.t("schedules-last-none")));
    assert!(has(
        &page.body,
        &tr.n2("schedules-summary", "count", 1, "max", 10)
    ));
    // The flash is shown once.
    assert!(!c.page().await.body.contains("2026-11-11 09:00 (Asia"));
}

#[tokio::test]
async fn direct_message_schedule_goes_to_the_member() {
    let mut c = ctx().await;
    let resp = c.create(&create_fields("0 9 * * *", "dm")).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let s = c.schedules().await;
    assert_eq!(s.len(), 1);
    assert_eq!(
        (s[0].channel_kind.as_str(), s[0].channel_key.as_str()),
        ("discord_dm", OWNER)
    );
    let page = c.page().await;
    assert!(has(
        &page.body,
        &Tr::new(Lang::En).t("schedules-delivery-dm-you")
    ));
}

#[tokio::test]
async fn schedule_form_validation_is_422_with_field_errors() {
    let mut c = ctx().await;
    let tr = Tr::new(Lang::En);
    // A channel not bound to this agent.
    let resp = c
        .create(&create_fields("0 9 * * *", "channel:999999999999999999"))
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(&resp.body, &tr.t("schedules-error-channel-not-bound")));
    assert!(resp.body.contains("id=\"delivery-error\""));
    assert!(resp.body.contains("Summarize yesterday"), "input is kept");

    // A channel of another agent of the same workspace.
    create_agent(&mut c.b, c.ws, "Other", "other").await;
    let other = c.h.agent(c.ws, "other").unwrap();
    c.h.store
        .tenant(c.ws)
        .bind_channel("discord", "777", other.key, OWNER)
        .await
        .unwrap();
    let resp = c.create(&create_fields("0 9 * * *", "channel:777")).await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);

    for (fields, field) in [
        (create_fields("not cron", "dm"), "cron"),
        (create_fields("* * * * *", "dm"), "cron"),
        (create_fields("0 0 31 2 *", "dm"), "cron"),
        (create_fields("", "dm"), "cron"),
        (create_fields("0 9 * * *", ""), "delivery"),
        (create_fields("0 9 * * *", "someone-else"), "delivery"),
    ] {
        let resp = c.create(&fields).await;
        assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY, "{fields:?}");
        assert!(
            resp.body.contains(&format!("id=\"{field}-error\"")),
            "{fields:?}"
        );
    }
    let resp = c
        .create(&[
            ("prompt", "x"),
            ("cron", "0 9 * * *"),
            ("timezone", "Mars/Olympus"),
            ("delivery", "dm"),
        ])
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(resp.body.contains("id=\"timezone-error\""));
    let resp = c
        .create(&[
            ("prompt", "  "),
            ("cron", "0 9 * * *"),
            ("timezone", "UTC"),
            ("delivery", "dm"),
        ])
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(&resp.body, &tr.t("schedules-error-prompt-required")));
    let long = "x".repeat(schedules::PROMPT_MAX + 1);
    let resp = c
        .create(&[
            ("prompt", &long),
            ("cron", "0 9 * * *"),
            ("timezone", "UTC"),
            ("delivery", "dm"),
        ])
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(resp.body.contains("id=\"prompt-error\""));
    // The interval message names the minimum.
    let resp = c.create(&create_fields("*/2 * * * *", "dm")).await;
    assert!(has(
        &resp.body,
        &tr.msg(
            &Message::new("schedules-error-interval")
                .text("min", "5m")
                .text("actual", "2m")
        )
    ));
    assert!(c.schedules().await.is_empty());
}

#[tokio::test]
async fn schedule_errors_follow_the_language() {
    let mut c = ctx().await;
    c.b.accept_language = Some("zh-TW".into());
    let resp = c
        .create(&create_fields("0 9 * * *", "channel:999999999999999999"))
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(
        &resp.body,
        &Tr::new(Lang::ZhHant).t("schedules-error-channel-not-bound")
    ));
    // New schedules start in the language's usual zone.
    let form = c.b.get(&c.url("/schedules/new")).await;
    assert!(form.body.contains("value=\"Asia/Taipei\""));
}

/// workspace-timezone D5: the new schedule form starts in the workspace
/// time zone; without one, in the language's usual zone.
#[tokio::test]
async fn new_schedule_form_prefills_the_workspace_time_zone() {
    let mut c = ctx().await;
    c.b.accept_language = Some("zh-TW".into());
    // The value of the `timezone` input (the datalist lists every zone).
    let prefilled = |body: &str| {
        let input = &body[body.find("id=\"timezone\"").unwrap()..];
        let input = &input[..input.find('>').unwrap()];
        let value = &input[input.find("value=\"").unwrap() + 7..];
        value[..value.find('"').unwrap()].to_owned()
    };
    let form = c.b.get(&c.url("/schedules/new")).await;
    assert_eq!(prefilled(&form.body), "Asia/Taipei");

    c.h.store
        .tenant(c.ws)
        .set_timezone(Some("Asia/Tokyo"))
        .await
        .unwrap();
    let form = c.b.get(&c.url("/schedules/new")).await;
    assert_eq!(prefilled(&form.body), "Asia/Tokyo");
}

#[tokio::test]
async fn limit_of_ten_schedules_includes_pending_proposals() {
    let mut c = ctx().await;
    let tr = Tr::new(Lang::En);
    for _ in 0..9 {
        c.schedule("0 9 * * *", channel()).await;
    }
    c.propose(ScheduleChange::Create(draft("0 7 * * *"))).await;
    let page = c.page().await;
    assert!(has(&page.body, &tr.t("schedules-limit-reached")));
    assert!(!page.body.contains("/schedules/new\""));
    let resp = c.create(&create_fields("0 9 * * *", "dm")).await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(
        &resp.body,
        &tr.msg(&Message::new("schedules-error-limit").num("max", 10))
    ));
    assert_eq!(c.schedules().await.len(), 9);
}

#[tokio::test]
async fn edit_recomputes_the_next_run() {
    let mut c = ctx().await;
    let id = c.schedule("0 9 * * *", channel()).await;
    let form = c.b.get(&c.url(&format!("/schedules/{id}"))).await;
    assert_eq!(form.status, StatusCode::OK);
    assert!(form.body.contains("value=\"0 9 * * *\""));
    assert!(
        form.body
            .contains(&format!("value=\"channel:{CHANNEL}\" selected"))
    );
    let csrf = form.csrf();
    let resp =
        c.b.post(
            &c.url(&format!("/schedules/{id}")),
            &csrf,
            &[
                ("prompt", "Summarize yesterday"),
                ("cron", "0 8 * * *"),
                ("timezone", "Asia/Taipei"),
                ("delivery", &format!("channel:{CHANNEL}")),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let s = c.schedules().await;
    assert_eq!(s[0].cron, "0 8 * * *");
    // 2026-11-11 08:00 Taipei = 2026-11-11T00:00Z.
    assert_eq!(
        s[0].next_run_at,
        "2026-11-11T00:00:00Z".parse::<DateTime<Utc>>().unwrap()
    );
    let audit =
        c.h.store
            .tenant(c.ws)
            .schedule_audit(c.agent.key, id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(audit.changed_by.user_id, OWNER);
    assert_eq!(audit.changed_by.via_run, None);

    // Invalid changes are 422 and change nothing.
    let resp =
        c.b.post(
            &c.url(&format!("/schedules/{id}")),
            &csrf,
            &[
                ("prompt", "Summarize yesterday"),
                ("cron", "nope"),
                ("timezone", "Asia/Taipei"),
                ("delivery", "channel:42"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(resp.body.contains("id=\"cron-error\""));
    assert_eq!(c.schedules().await[0].cron, "0 8 * * *");
}

#[tokio::test]
async fn edit_keeps_a_destination_the_member_cannot_choose() {
    let mut c = ctx().await;
    let p = c
        .propose(ScheduleChange::Create(ScheduleDraftInput {
            delivery: ScheduleDelivery::direct_message("discord", REQUESTER),
            ..draft("0 7 * * *")
        }))
        .await;
    c.svc()
        .approve(p.id, OWNER, DecisionSource::Console)
        .await
        .unwrap();
    let id = c.schedules().await[0].id;
    let form = c.b.get(&c.url(&format!("/schedules/{id}"))).await;
    assert!(form.body.contains("value=\"keep\" selected"));
    let resp =
        c.b.post(
            &c.url(&format!("/schedules/{id}")),
            &form.csrf(),
            &[
                ("prompt", "Plan the week, briefly"),
                ("cron", "0 7 * * *"),
                ("timezone", "Asia/Taipei"),
                ("delivery", "keep"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let s = c.schedules().await;
    assert_eq!(s[0].prompt, "Plan the week, briefly");
    assert_eq!(
        (s[0].channel_kind.as_str(), s[0].channel_key.as_str()),
        ("discord_dm", REQUESTER)
    );
}

#[tokio::test]
async fn pause_resume_run_now_and_delete() {
    let mut c = ctx().await;
    let tr = Tr::new(Lang::En);
    let id = c.schedule("0 9 * * *", channel()).await;
    let csrf = c.csrf().await;

    let resp =
        c.b.post(&c.url(&format!("/schedules/{id}/pause")), &csrf, &[])
            .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(c.schedules().await[0].paused);
    let page = c.page().await;
    assert!(has(&page.body, &tr.t("schedules-flash-paused")));
    assert!(has(&page.body, &tr.t("schedules-status-paused")));
    assert!(page.body.contains(&format!("/schedules/{id}/resume")));

    let resp =
        c.b.post(&c.url(&format!("/schedules/{id}/resume")), &csrf, &[])
            .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(!c.schedules().await[0].paused);

    let before = c.schedules().await[0].next_run_at;
    let resp =
        c.b.post(&c.url(&format!("/schedules/{id}/run")), &csrf, &[])
            .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(has(
        &c.page().await.body,
        &tr.t("schedules-flash-run-started")
    ));
    c.h.scheduler.wait_idle().await;
    let runs =
        c.h.store
            .tenant(c.ws)
            .list_runs(c.agent.key, id, 5)
            .await
            .unwrap();
    assert_eq!(runs.len(), 1, "one manual run");
    assert_eq!(c.schedules().await[0].next_run_at, before, "next run kept");

    // Delete asks for confirmation first.
    let confirm = c.b.get(&c.url(&format!("/schedules/{id}/delete"))).await;
    assert_eq!(confirm.status, StatusCode::OK);
    assert!(has(&confirm.body, &tr.t("schedules-delete-title")));
    assert!(confirm.body.contains("Summarize yesterday"));
    assert_eq!(c.schedules().await.len(), 1);
    let resp =
        c.b.post(
            &c.url(&format!("/schedules/{id}/delete")),
            &confirm.csrf(),
            &[],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(c.schedules().await.is_empty());
    assert!(has(&c.page().await.body, &tr.t("schedules-flash-deleted")));
    // Gone: the shared 404.
    let resp =
        c.b.post(&c.url(&format!("/schedules/{id}/pause")), &csrf, &[])
            .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn run_now_of_a_disabled_agent_is_refused() {
    let mut c = ctx().await;
    let id = c.schedule("0 9 * * *", channel()).await;
    c.h.directory
        .set_disabled(c.ws, c.agent.key, true)
        .await
        .unwrap();
    let csrf = c.csrf().await;
    let resp =
        c.b.post(&c.url(&format!("/schedules/{id}/run")), &csrf, &[])
            .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(has(
        &c.page().await.body,
        &Tr::new(Lang::En).t("schedules-flash-agent-disabled")
    ));
}

#[tokio::test]
async fn list_shows_the_last_run_and_a_failed_direct_message() {
    let mut c = ctx().await;
    let tr = Tr::new(Lang::En);
    let id = c
        .schedule(
            "0 9 * * *",
            ScheduleDelivery::direct_message("discord", OWNER),
        )
        .await;
    let t = c.h.store.tenant(c.ws);
    let run = t.start_run(c.agent.key, id).await.unwrap().unwrap();
    t.finish_run(c.agent.key, run, RunStatus::Succeeded, "")
        .await
        .unwrap();
    t.record_delivery(
        c.agent.key,
        run,
        &DeliveryStatus::Failed {
            error: "Cannot send messages to this user".into(),
        },
    )
    .await
    .unwrap();
    let page = c.page().await;
    assert!(has(&page.body, &tr.t("schedules-run-succeeded")));
    assert!(has(
        &page.body,
        &tr.t1(
            "schedules-delivery-failed",
            "error",
            "Cannot send messages to this user"
        )
    ));
}

#[tokio::test]
async fn schedules_of_other_agents_and_workspaces_are_not_found() {
    let mut c = ctx().await;
    let id = c.schedule("0 9 * * *", channel()).await;

    // Another agent of the same workspace.
    create_agent(&mut c.b, c.ws, "Other", "other").await;
    let csrf = c.csrf().await;
    let other = format!("/console/w/{}/agents/other/schedules/{id}", c.ws);
    assert_eq!(c.b.get(&other).await.status, StatusCode::NOT_FOUND);
    for action in ["pause", "resume", "run", "delete"] {
        let resp = c.b.post(&format!("{other}/{action}"), &csrf, &[]).await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "{action}");
    }
    assert_eq!(
        c.b.get(&format!("{other}/delete")).await.status,
        StatusCode::NOT_FOUND
    );

    // Another workspace (Mei is not a member) with its own agent.
    let foreign = c.h.workspace("Elsewhere", OTHER).await;
    let def = agents_store::AgentDefinition {
        slug: AgentId::new("writer").unwrap(),
        name: "Writer".into(),
        model: "claude-sonnet-5-5".into(),
        effort: Default::default(),
        network: agents_core::sandbox::NetworkMode::None,
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled: false,
    };
    let fa = c.h.directory.create(foreign, def).await.unwrap();
    c.h.store
        .tenant(foreign)
        .bind_channel("discord", "555", fa.key, OTHER)
        .await
        .unwrap();
    let fid =
        c.h.scheduler
            .service(foreign)
            .create(
                &fa.id,
                &Actor::Member(OTHER.into()),
                ScheduleDraftInput {
                    delivery: ScheduleDelivery::channel("discord", "555"),
                    ..draft("0 9 * * *")
                },
            )
            .await
            .unwrap()
            .id;
    let theirs = format!("/console/w/{foreign}/agents/writer");
    assert_eq!(c.b.get(&theirs).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        c.b.get(&format!("{theirs}/schedules/{fid}")).await.status,
        StatusCode::NOT_FOUND
    );
    let resp =
        c.b.post(&format!("{theirs}/schedules/{fid}/delete"), &csrf, &[])
            .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    // Their schedule id under Mei's own agent.
    let mine = c.url(&format!("/schedules/{fid}"));
    assert_eq!(c.b.get(&mine).await.status, StatusCode::NOT_FOUND);
    let resp = c.b.post(&format!("{mine}/delete"), &csrf, &[]).await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    // A malformed id.
    assert_eq!(
        c.b.get(&c.url("/schedules/not-a-number")).await.status,
        StatusCode::NOT_FOUND
    );
    let left =
        c.h.store
            .tenant(foreign)
            .list_schedules(fa.key)
            .await
            .unwrap();
    assert_eq!(left.len(), 1, "their schedule is untouched");
    assert_eq!(c.schedules().await.len(), 1);
}

#[tokio::test]
async fn schedule_writes_need_csrf_and_origin() {
    let mut c = ctx().await;
    let id = c.schedule("0 9 * * *", channel()).await;
    let fields = create_fields("0 9 * * *", "dm");
    // No token.
    let resp =
        c.b.post_raw(&c.url("/schedules"), &fields, Some(ORIGIN))
            .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    // Wrong token.
    let resp = c.b.post(&c.url("/schedules"), "forged", &fields).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    // Valid token from another origin.
    let csrf = c.csrf().await;
    let mut all = vec![("csrf", csrf.as_str())];
    all.extend_from_slice(&fields);
    let resp =
        c.b.post_raw(&c.url("/schedules"), &all, Some("https://evil.test"))
            .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    let resp =
        c.b.post_raw(
            &c.url(&format!("/schedules/{id}/delete")),
            &[("csrf", "forged")],
            Some(ORIGIN),
        )
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(c.schedules().await.len(), 1);
    // GET never changes anything.
    let resp = c.b.get(&c.url(&format!("/schedules/{id}/pause"))).await;
    assert_ne!(resp.status, StatusCode::SEE_OTHER);
    assert!(!c.schedules().await[0].paused);
}

#[tokio::test]
async fn schedules_list_route_is_the_schedules_tab() {
    let mut c = ctx().await;
    let resp = c.b.get(&c.url("/schedules")).await;
    assert_eq!(resp.status, StatusCode::OK);
    assert!(resp.body.contains("id=\"schedules\""));
    assert!(resp.body.contains("id=\"proposals\""));
    let resp =
        c.b.get(&format!("/console/w/{}/agents/nobody/schedules", c.ws))
            .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
}

// ----- 4.2 proposals ----------------------------------------------------------

async fn next_event(rx: &mut tokio::sync::broadcast::Receiver<ProposalEvent>) -> ProposalEvent {
    tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("event in time")
        .expect("event")
}

#[tokio::test]
async fn pending_proposals_on_overview_and_agent_page() {
    let mut c = ctx().await;
    let tr = Tr::new(Lang::En);
    let overview = c.b.get(&format!("/console/w/{}", c.ws)).await;
    assert!(!overview.body.contains("id=\"pending-proposals\""));

    let id = c.schedule("0 9 * * *", channel()).await;
    let create = c
        .propose(ScheduleChange::Create(ScheduleDraftInput {
            prompt: "Every Monday, list the meetings".into(),
            ..draft("30 8 * * 1")
        }))
        .await;
    let update = c
        .propose(ScheduleChange::Update {
            id,
            changes: ScheduleChanges {
                cron: Some("0 8 * * *".into()),
                ..ScheduleChanges::default()
            },
        })
        .await;

    let overview = c.b.get(&format!("/console/w/{}", c.ws)).await;
    assert!(has(
        &overview.body,
        &tr.n("overview-proposals-pending", "count", 2)
    ));
    assert!(
        overview
            .body
            .contains(&format!("{}#proposals", c.url("/schedules")))
    );

    let page = c.page().await;
    assert!(has(
        &page.body,
        &tr.n("proposals-pending-count", "count", 2)
    ));
    // The create card: prompt, cron, zone, destination, next run, requester.
    assert!(
        page.body
            .contains(&format!("id=\"proposal-{}\"", create.id))
    );
    assert!(page.body.contains("Every Monday, list the meetings"));
    assert!(page.body.contains("30 8 * * 1"));
    // Monday 2026-11-16 08:30 in Taipei.
    assert!(page.body.contains("2026-11-16 08:30 (Asia/Taipei)"));
    assert!(page.body.contains(REQUESTER));
    // The update card shows the change.
    assert!(
        page.body
            .contains(&format!("id=\"proposal-{}\"", update.id))
    );
    assert!(page.body.contains("<del class=\"diff-before mono\">"));
    let card = &page.body[page
        .body
        .find(&format!("id=\"proposal-{}\"", update.id))
        .unwrap()..];
    let before = card.find("0 9 * * *").unwrap();
    let after = card.find("0 8 * * *").unwrap();
    assert!(before < after);
    for p in [&create, &update] {
        assert!(page.body.contains(&format!("/proposals/{}/approve", p.id)));
        assert!(page.body.contains(&format!("/proposals/{}/reject", p.id)));
    }
}

#[tokio::test]
async fn approving_applies_the_proposal_and_notifies_discord() {
    let mut c = ctx().await;
    let tr = Tr::new(Lang::En);
    let p = c.propose(ScheduleChange::Create(draft("0 9 * * *"))).await;
    let mut events = c.h.scheduler.proposal_events();
    let csrf = c.csrf().await;
    let resp =
        c.b.post(&c.url(&format!("/proposals/{}/approve", p.id)), &csrf, &[])
            .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), c.url("/schedules#proposals"));

    // Applied: the schedule exists, created for the requester.
    let s = c.schedules().await;
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].created_by, REQUESTER);
    let stored = c.svc().proposal(p.id).await.unwrap();
    assert_eq!(stored.status, ProposalStatus::Approved);
    assert_eq!(stored.decided_by.as_deref(), Some(OWNER));

    // The event the Discord side uses to edit the card and reply.
    let e = next_event(&mut events).await;
    assert_eq!(e.tenant_id, c.ws);
    assert_eq!(e.agent, c.agent.id);
    assert_eq!(e.proposal.id, p.id);
    assert_eq!(e.proposal.status, ProposalStatus::Approved);
    assert_eq!(e.source, DecisionSource::Console);
    assert_eq!(e.proposal.origin.thread_id.as_deref(), Some("t1"));
    assert!(e.next_run_at.is_some());

    let page = c.page().await;
    assert!(has(
        &page.body,
        &tr.msg(
            &Message::new("proposals-flash-approved-next")
                .text("next", "2026-11-11 09:00")
                .text("timezone", "Asia/Taipei")
        )
    ));
    assert!(has(&page.body, &tr.t("proposals-none")));
    // History: requester, decider (by name), time, result.
    let history = &page.body[page.body.find("id=\"proposal-history\"").unwrap()..];
    assert!(history.contains(REQUESTER));
    assert!(history.contains("Mei Chen"));
    assert!(has(history, &tr.t("proposals-status-approved")));
    assert!(history.contains("2026-11-10 09:00 UTC"));

    // Deciding again only reports the final state.
    let resp =
        c.b.post(&c.url(&format!("/proposals/{}/reject", p.id)), &csrf, &[])
            .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(has(
        &c.page().await.body,
        &tr.t("proposals-flash-already-approved")
    ));
    assert_eq!(
        c.svc().proposal(p.id).await.unwrap().status,
        ProposalStatus::Approved
    );
}

#[tokio::test]
async fn rejecting_changes_nothing_and_is_recorded() {
    let mut c = ctx().await;
    let tr = Tr::new(Lang::En);
    let id = c.schedule("0 9 * * *", channel()).await;
    let p = c.propose(ScheduleChange::Delete { id }).await;
    let mut events = c.h.scheduler.proposal_events();
    let csrf = c.csrf().await;
    let resp =
        c.b.post(&c.url(&format!("/proposals/{}/reject", p.id)), &csrf, &[])
            .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(c.schedules().await.len(), 1, "not deleted");
    let e = next_event(&mut events).await;
    assert_eq!(e.proposal.status, ProposalStatus::Rejected);
    assert_eq!(e.source, DecisionSource::Console);
    let page = c.page().await;
    assert!(has(&page.body, &tr.t("proposals-flash-rejected")));
    assert!(has(&page.body, &tr.t("proposals-status-rejected")));
}

#[tokio::test]
async fn approving_an_invalid_proposal_reports_the_reason() {
    let mut c = ctx().await;
    let tr = Tr::new(Lang::En);
    let id = c.schedule("0 9 * * *", channel()).await;
    let p = c
        .propose(ScheduleChange::Update {
            id,
            changes: ScheduleChanges {
                cron: Some("0 8 * * *".into()),
                ..ScheduleChanges::default()
            },
        })
        .await;
    c.svc()
        .delete_by(&c.agent.id, &Actor::Member(OWNER.into()), id)
        .await
        .unwrap();
    let csrf = c.csrf().await;
    c.b.post(&c.url(&format!("/proposals/{}/approve", p.id)), &csrf, &[])
        .await;
    let page = c.page().await;
    assert!(has(
        &page.body,
        &tr.msg(
            &Message::new("proposals-flash-failed")
                .text("reason", tr.t("proposals-failure-target-missing"))
        )
    ));
    assert!(has(&page.body, &tr.t("proposals-status-failed")));
}

#[tokio::test]
async fn expired_proposals_cannot_be_approved() {
    let mut c = ctx().await;
    let tr = Tr::new(Lang::En);
    let p = c.propose(ScheduleChange::Create(draft("0 9 * * *"))).await;
    c.h.clock.advance(Duration::hours(25));
    // The session timed out meanwhile.
    c.b = c.h.signed_in(OWNER, "Mei Chen").await;
    let csrf = c.csrf().await;
    c.b.post(&c.url(&format!("/proposals/{}/approve", p.id)), &csrf, &[])
        .await;
    let page = c.page().await;
    assert!(has(&page.body, &tr.t("proposals-flash-expired")));
    assert!(c.schedules().await.is_empty());
    assert!(has(&page.body, &tr.t("proposals-decider-none")));
}

#[tokio::test]
async fn proposals_of_other_agents_and_workspaces_are_not_found() {
    let mut c = ctx().await;
    let p = c.propose(ScheduleChange::Create(draft("0 9 * * *"))).await;
    create_agent(&mut c.b, c.ws, "Other", "other").await;
    let csrf = c.csrf().await;
    // Under another agent of the same workspace.
    let resp =
        c.b.post(
            &format!(
                "/console/w/{}/agents/other/proposals/{}/approve",
                c.ws, p.id
            ),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);

    // A proposal of another workspace, through Mei's own workspace and
    // through theirs.
    let foreign = c.h.workspace("Elsewhere", OTHER).await;
    let def = agents_store::AgentDefinition {
        slug: AgentId::new("writer").unwrap(),
        name: "Writer".into(),
        model: "claude-sonnet-5-5".into(),
        effort: Default::default(),
        network: agents_core::sandbox::NetworkMode::None,
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled: false,
    };
    let fa = c.h.directory.create(foreign, def).await.unwrap();
    c.h.store
        .tenant(foreign)
        .bind_channel("discord", "555", fa.key, OTHER)
        .await
        .unwrap();
    let fsvc = c.h.scheduler.service(foreign);
    let fp = fsvc
        .propose(
            &fa.id,
            &Actor::Agent {
                run_id: "r".into(),
                requester: OTHER.into(),
            },
            ScheduleChange::Create(ScheduleDraftInput {
                delivery: ScheduleDelivery::channel("discord", "555"),
                ..draft("0 9 * * *")
            }),
            ProposalOrigin::default(),
        )
        .await
        .unwrap();
    for url in [
        c.url(&format!("/proposals/{}/approve", fp.id)),
        c.url(&format!("/proposals/{}/reject", fp.id)),
        format!(
            "/console/w/{foreign}/agents/writer/proposals/{}/approve",
            fp.id
        ),
        c.url("/proposals/not-a-uuid/approve"),
    ] {
        let resp = c.b.post(&url, &csrf, &[]).await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "{url}");
    }
    assert_eq!(
        fsvc.proposal(fp.id).await.unwrap().status,
        ProposalStatus::Pending
    );
    assert_eq!(
        c.svc().proposal(p.id).await.unwrap().status,
        ProposalStatus::Pending
    );
    // Their proposal is not listed on Mei's pages.
    let page = c.page().await;
    assert!(!page.body.contains(&fp.id.to_string()));
    let overview = c.b.get(&format!("/console/w/{}", c.ws)).await;
    assert!(has(
        &overview.body,
        &Tr::new(Lang::En).n("overview-proposals-pending", "count", 1)
    ));
}

#[tokio::test]
async fn proposal_history_covers_thirty_days() {
    let mut c = ctx().await;
    let old = c.propose(ScheduleChange::Create(draft("0 9 * * *"))).await;
    c.svc()
        .reject(old.id, OWNER, DecisionSource::Console)
        .await
        .unwrap();
    c.h.clock.advance(Duration::days(31));
    c.b = c.h.signed_in(OWNER, "Mei Chen").await;
    let page = c.page().await;
    assert!(has(
        &page.body,
        &Tr::new(Lang::En).t("proposals-history-none")
    ));
    let recent = c.propose(ScheduleChange::Create(draft("0 10 * * *"))).await;
    c.svc()
        .reject(recent.id, OWNER, DecisionSource::Console)
        .await
        .unwrap();
    let page = c.page().await;
    let history = &page.body[page.body.find("id=\"proposal-history\"").unwrap()..];
    assert_eq!(history.matches("status status--neutral").count(), 1);
}

// ----- 4.3 schedule tools switch ------------------------------------------------

#[tokio::test]
async fn schedule_tools_switch_on_the_agent_form() {
    let mut c = ctx().await;
    let ts = c.h.store.tenant(c.ws);
    assert_eq!(
        ts.schedule_tools_enabled(c.agent.key).await.unwrap(),
        Some(true)
    );
    // The switch lives on the "tools and permissions" tab.
    let page = c.b.get(&c.url("/tools")).await;
    assert!(has(
        &page.body,
        &Tr::new(Lang::En).t("agents-schedule-tools")
    ));
    assert!(
        page.body
            .contains("name=\"schedule_tools\" value=\"1\" checked")
    );
    let csrf = page.csrf();
    let mut fields = agent_fields("Writer", "writer", "claude-sonnet-5-5");
    fields.push(("schedule_tools", "0"));
    let resp = c.b.post(&c.url(""), &csrf, &fields).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(
        ts.schedule_tools_enabled(c.agent.key).await.unwrap(),
        Some(false)
    );
    let page = c.b.get(&c.url("/tools")).await;
    assert!(
        !page
            .body
            .contains("name=\"schedule_tools\" value=\"1\" checked")
    );
    // Hidden 0 then the checked box: on again.
    fields.pop();
    fields.push(("schedule_tools", "0"));
    fields.push(("schedule_tools", "1"));
    c.b.post(&c.url(""), &csrf, &fields).await;
    assert_eq!(
        ts.schedule_tools_enabled(c.agent.key).await.unwrap(),
        Some(true)
    );
    // A form without the switch keeps the stored value.
    ts.set_schedule_tools_enabled(c.agent.key, false)
        .await
        .unwrap();
    let fields = agent_fields("Writer", "writer", "claude-sonnet-5-5");
    c.b.post(&c.url(""), &csrf, &fields).await;
    assert_eq!(
        ts.schedule_tools_enabled(c.agent.key).await.unwrap(),
        Some(false)
    );

    // New agents: on by default (the short create form does not ask,
    // design D11), off when a form sends it unchecked.
    let form = c.b.get(&format!("/console/w/{}/agents/new", c.ws)).await;
    assert!(!form.body.contains("name=\"schedule_tools\""));
    let resp =
        c.b.post(
            &format!("/console/w/{}/agents", c.ws),
            &form.csrf(),
            &agent_fields("Default", "default-tools", "claude-sonnet-5-5"),
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let default = c.h.agent(c.ws, "default-tools").unwrap();
    assert_ne!(
        ts.schedule_tools_enabled(default.key).await.unwrap(),
        Some(false)
    );
    let mut fields = agent_fields("Quiet", "quiet", "claude-sonnet-5-5");
    fields.push(("schedule_tools", "0"));
    let resp =
        c.b.post(
            &format!("/console/w/{}/agents", c.ws),
            &form.csrf(),
            &fields,
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let quiet = c.h.agent(c.ws, "quiet").unwrap();
    assert_eq!(
        ts.schedule_tools_enabled(quiet.key).await.unwrap(),
        Some(false)
    );
}

#[tokio::test]
async fn schedule_pages_render_in_every_language() {
    let mut c = ctx().await;
    let id = c.schedule("0 9 * * *", channel()).await;
    c.propose(ScheduleChange::Create(draft("0 7 * * *"))).await;
    for lang in Lang::ALL {
        c.b.accept_language = Some(lang.code().into());
        let tr = Tr::new(lang);
        let page = c.page().await;
        assert!(has(&page.body, &tr.t("schedules-title")), "{lang:?}");
        assert!(has(&page.body, &tr.t("proposals-approve")), "{lang:?}");
        let form = c.b.get(&c.url(&format!("/schedules/{id}"))).await;
        assert!(has(&form.body, &tr.t("schedules-edit-submit")), "{lang:?}");
        let del = c.b.get(&c.url(&format!("/schedules/{id}/delete"))).await;
        assert!(has(&del.body, &tr.t("schedules-delete-submit")), "{lang:?}");
    }
}
