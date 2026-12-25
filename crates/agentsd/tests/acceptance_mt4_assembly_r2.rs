//! Multi-tenancy wave 4 acceptance, round 2 (independent tester): the
//! daemon assembled from the database, behaviour not covered by round 1.
//!
//! - bot changes made in the console (in-process sink) and by another
//!   process (`tenant_events` row) reconnect exactly once with the new token
//!   and never touch other tenants; removing the bot disconnects it;
//! - a workspace created after the daemon started gets its bot connected and
//!   its agent answering without a restart (same slug as another tenant);
//! - a console workspace deletion cancels the in-flight run, disconnects the
//!   bot at once, and the later polled `deleted` row is harmless;
//! - a late message for a suspended tenant never reaches the model, even
//!   before the poller picked the suspension up;
//! - CLI suspend/resume bursts within one poll window converge to the final
//!   state;
//! - the scheduler's gate: a tenant marked `deleting` and a disabled agent
//!   never fire; schedules missed while suspended follow the catch-up rules
//!   after resume (once inside the window, not at all outside it);
//! - a `tenant_events` row for an unknown tenant does not stall the poller;
//! - console agent edits are tenant-scoped (same slug in another tenant is
//!   unaffected).

mod acc_mt4;

use std::sync::Arc;
use std::time::Duration;

use acc_mt4::*;
use agents_agent_loop::testing::text_response;
use agents_core::testing::FakeChannel;
use agents_core::{AgentId, AgentKey, TenantId};
use agents_scheduler::NewScheduleRequest;
use agents_store::{NewBot, RunStatus, ScheduleId, ScheduleRun, SecretString, Store};
use agents_tenancy::TenantEvent;
use agents_web::console::{ConsoleEvent, StoreEventSink, TenantEventSink};
use chrono::{TimeZone, Utc};

/// The poll interval (2 s) plus a margin for a loaded test machine.
const PICKUP: Duration = Duration::from_millis(2900);

fn helper() -> AgentId {
    AgentId::new("helper").unwrap()
}

fn schedule_request(channel: &str) -> NewScheduleRequest {
    NewScheduleRequest {
        channel_kind: FakeChannel::KIND.into(),
        channel_key: channel.into(),
        cron: "0 9 * * *".into(),
        timezone: "UTC".into(),
        prompt: "daily report".into(),
        created_by: "admin".into(),
    }
}

async fn two_tenants_with(poller: bool) -> (Daemon, (TenantId, AgentKey), (TenantId, AgentKey)) {
    let ids = ids();
    let ids2 = ids.clone();
    let d = Daemon::start_with(
        Opts {
            poller,
            ..Default::default()
        },
        async move |store: &Store, _data: &std::path::Path| {
            let a = tenant_with_agent(store, "acme", "owner-a").await;
            let b = tenant_with_agent(store, "globex", "owner-b").await;
            ids2.lock().unwrap().extend([a, b]);
        },
    )
    .await;
    let v = ids.lock().unwrap().clone();
    (d, v[0], v[1])
}

async fn two_tenants() -> (Daemon, (TenantId, AgentKey), (TenantId, AgentKey)) {
    two_tenants_with(true).await
}

async fn runs(d: &Daemon, t: TenantId, k: AgentKey, id: ScheduleId) -> Vec<ScheduleRun> {
    d.store.tenant(t).list_runs(k, id, 100).await.unwrap()
}

async fn fire_on(d: &Daemon, day: u32, h: u32, m: u32) {
    d.clock
        .set(Utc.with_ymd_and_hms(2026, 11, day, h, m, 30).unwrap());
    d.asm.scheduler.tick().await.unwrap();
    d.asm.scheduler.wait_idle().await;
}

fn tokens_of(d: &Daemon, t: TenantId) -> Vec<String> {
    d.discord
        .tokens
        .lock()
        .unwrap()
        .iter()
        .filter(|(x, _)| *x == t)
        .map(|(_, tok)| tok.clone())
        .collect()
}

async fn replace_bot(store: &Store, t: TenantId, owner: &str, token: &str) {
    store
        .tenant(t)
        .set_bot(
            &master(),
            &NewBot {
                application_id: format!("app2-{owner}"),
                bot_user_id: format!("bot2-{owner}"),
                bot_name: format!("{owner}-v2"),
                token: SecretString::new(token.to_owned()),
            },
        )
        .await
        .unwrap();
}

// ------------------------------------------------------------- bot changes

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn console_bot_change_reconnects_once_with_the_new_token() {
    let (d, (a, _), (b, _)) = two_tenants().await;
    assert_eq!((d.discord.live(a), d.discord.live(b)), (1, 1));
    let new_token = "MT4R2-NEW-BOT-TOKEN-SECRET-a-77";
    replace_bot(&d.store, a, "owner-a", new_token).await;
    let sink: Arc<dyn TenantEventSink> = d.asm.events.clone();
    sink.emit(ConsoleEvent::Tenant(TenantEvent::BotChanged {
        tenant_id: a,
    }))
    .await
    .unwrap();
    wait_until("the new connection", Duration::from_secs(2), || {
        d.discord.opened(a) == 2 && d.discord.live(a) == 1
    })
    .await;
    assert_eq!(
        tokens_of(&d, a),
        vec![token_of("owner-a"), new_token.to_owned()],
        "the new connection uses the new token"
    );
    // The in-process change is not handled again by later polls.
    tokio::time::sleep(PICKUP).await;
    assert_eq!(d.discord.opened(a), 2, "no replay of a console bot change");
    assert_eq!(d.discord.live(a), 1);
    assert_eq!(d.discord.opened(b), 1, "the other tenant never reconnected");
    assert_eq!(d.discord.live(b), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bot_change_logged_by_another_process_is_polled_once() {
    let (d, (a, _), (b, _)) = two_tenants().await;
    let new_token = "MT4R2-OTHER-PROCESS-TOKEN-SECRET-a-88";
    replace_bot(&d.store, a, "owner-a", new_token).await;
    // What a console running in another process writes.
    StoreEventSink::new(d.store.clone())
        .emit(ConsoleEvent::Tenant(TenantEvent::BotChanged {
            tenant_id: a,
        }))
        .await
        .unwrap();
    wait_until("the polled reconnect", PICKUP, || {
        d.discord.opened(a) == 2 && d.discord.live(a) == 1
    })
    .await;
    assert_eq!(tokens_of(&d, a).last().unwrap(), new_token);
    tokio::time::sleep(PICKUP).await;
    assert_eq!(d.discord.opened(a), 2, "the row is handled exactly once");
    assert_eq!(d.discord.opened(b), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_the_bot_in_the_console_disconnects_only_that_tenant() {
    let (d, (a, _), (b, _)) = two_tenants().await;
    assert!(d.store.tenant(a).remove_bot().await.unwrap());
    let sink: Arc<dyn TenantEventSink> = d.asm.events.clone();
    sink.emit(ConsoleEvent::Tenant(TenantEvent::BotChanged {
        tenant_id: a,
    }))
    .await
    .unwrap();
    wait_until("the bot to disconnect", Duration::from_secs(2), || {
        d.discord.live(a) == 0
    })
    .await;
    tokio::time::sleep(PICKUP).await;
    assert_eq!(d.discord.live(a), 0, "no reconnect without a bot");
    assert_eq!(d.discord.opened(a), 1);
    assert_eq!((d.discord.live(b), d.discord.opened(b)), (1, 1));
}

// ------------------------------------------------------------- new workspace

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_created_after_startup_connects_and_answers_without_restart() {
    let (d, (a, _), _) = two_tenants().await;
    // A workspace created in the console after the daemon started.
    let c = d
        .store
        .operator()
        .create_tenant("initech", "owner-c")
        .await
        .unwrap()
        .id;
    let spec = d
        .asm
        .directory
        .create(c, definition("helper", "You are the helper of initech."))
        .await
        .unwrap();
    let sink: Arc<dyn TenantEventSink> = d.asm.events.clone();
    sink.emit(ConsoleEvent::Tenant(TenantEvent::AgentChanged {
        tenant_id: c,
        key: spec.key,
    }))
    .await
    .unwrap();
    d.store
        .tenant(c)
        .set_bot(
            &master(),
            &NewBot {
                application_id: "app-owner-c".into(),
                bot_user_id: "bot-owner-c".into(),
                bot_name: "initech".into(),
                token: SecretString::new(token_of("owner-c")),
            },
        )
        .await
        .unwrap();
    sink.emit(ConsoleEvent::Tenant(TenantEvent::BotChanged {
        tenant_id: c,
    }))
    .await
    .unwrap();
    wait_until("the new tenant's bot", Duration::from_secs(2), || {
        d.discord.live(c) == 1
    })
    .await;
    assert_eq!(tokens_of(&d, c), vec![token_of("owner-c")]);
    d.store
        .tenant(c)
        .bind_channel(FakeChannel::KIND, "chan", spec.key, "admin")
        .await
        .unwrap();

    d.provider
        .push_response(text_response("hello from initech"));
    d.deliver(c, "thread-1", "hi").await.unwrap();
    assert_eq!(d.provider.request_count(), 1);
    let req = d.request_json().pop().unwrap();
    assert!(req.contains("helper of initech"), "{req}");
    assert!(!req.contains("helper of acme"), "{req}");
    assert_eq!(d.replies().last().unwrap(), "hello from initech");
    assert_eq!(d.discord.opened(a), 1, "existing tenants unaffected");
}

// ------------------------------------------------------------- deletion

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn console_deletion_cancels_disconnects_and_the_polled_row_is_harmless() {
    let (d, (a, _), (b, _)) = two_tenants().await;
    let tdir = agents_tenancy::directory::tenant_dir(&d.config.data_dir, a);
    assert!(tdir.exists(), "tenant workspace exists before deletion");

    d.provider.push_hang();
    let run = d.deliver(a, "thread-1", "long task");
    wait_until("the model call", Duration::from_secs(5), || {
        d.provider.request_count() == 1
    })
    .await;

    // Exactly what the console's delete handler does.
    assert!(d.store.operator().mark_deleting(a).await.unwrap());
    d.asm.directory.remove_tenant(a).await;
    d.store.tenant(a).delete_tenant().await.unwrap();
    let sink: Arc<dyn TenantEventSink> = d.asm.events.clone();
    sink.emit(ConsoleEvent::Tenant(TenantEvent::Deleted { tenant_id: a }))
        .await
        .unwrap();

    wait_until("the bot to go offline", Duration::from_secs(2), || {
        d.discord.live(a) == 0
    })
    .await;
    tokio::time::timeout(Duration::from_secs(3), run)
        .await
        .expect("the in-flight run is cancelled")
        .unwrap();
    assert_eq!(d.provider.dropped_hangs(), 1);

    // The poller later sees the `deleted` row logged by delete_tenant.
    tokio::time::sleep(PICKUP).await;
    assert_eq!(d.discord.opened(a), 1, "never reconnected");
    assert!(!tdir.exists(), "workspace files are gone and not recreated");
    assert!(d.store.operator().tenant(a).await.unwrap().is_none());

    // The other tenant still works.
    assert_eq!(d.discord.live(b), 1);
    d.provider.push_response(text_response("ok-b"));
    d.deliver(b, "thread-1", "hi").await.unwrap();
    assert_eq!(d.replies().last().unwrap(), "ok-b");
}

// ------------------------------------------------------------- suspension

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_message_for_a_suspended_tenant_never_reaches_the_model() {
    // No poller: the suspension is only in the database, the bot is still
    // connected (a message may arrive before the event is picked up).
    let (d, (a, _), (b, _)) = two_tenants_with(false).await;
    d.cli(&["tenant", "suspend", &a.to_string()]);
    d.deliver(a, "thread-1", "hello?").await.unwrap();
    assert_eq!(
        d.provider.request_count(),
        0,
        "no model call for a suspended tenant"
    );
    assert_eq!(d.sandbox.started().len(), 0, "no sandbox either");

    // The other tenant is unaffected.
    d.provider.push_response(text_response("ok-b"));
    d.deliver(b, "thread-1", "hi").await.unwrap();
    assert_eq!(d.provider.request_count(), 1);
    assert_eq!(d.replies().last().unwrap(), "ok-b");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn suspend_and_resume_within_one_poll_window_end_active() {
    let (d, (a, _), (b, _)) = two_tenants().await;
    let ta = a.to_string();
    d.cli(&["tenant", "suspend", &ta]);
    d.cli(&["tenant", "resume", &ta]);
    tokio::time::sleep(PICKUP).await;
    d.asm.bots.as_ref().unwrap().flush().await;
    assert_eq!(d.discord.live(a), 1, "ends connected");
    d.provider.push_response(text_response("still here"));
    d.deliver(a, "thread-1", "hi").await.unwrap();
    assert_eq!(d.replies().last().unwrap(), "still here");
    assert_eq!(d.discord.opened(b), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn suspend_resume_suspend_within_one_poll_window_end_suspended() {
    let (d, (a, _), (b, _)) = two_tenants().await;
    let ta = a.to_string();
    d.cli(&["tenant", "suspend", &ta]);
    d.cli(&["tenant", "resume", &ta]);
    d.cli(&["tenant", "suspend", &ta]);
    tokio::time::sleep(PICKUP).await;
    d.asm.bots.as_ref().unwrap().flush().await;
    assert_eq!(d.discord.live(a), 0, "ends disconnected");
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert_eq!(d.discord.live(a), 0, "stays disconnected on later ticks");
    assert_eq!((d.discord.live(b), d.discord.opened(b)), (1, 1));
}

// ------------------------------------------------------------- scheduler gate

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tenant_marked_deleting_and_disabled_agent_never_fire() {
    let (d, (a, ka), (b, kb)) = two_tenants_with(false).await;
    let ia = d
        .asm
        .scheduler
        .service(a)
        .add(&helper(), schedule_request("chan"))
        .await
        .unwrap()
        .id;
    let ib = d
        .asm
        .scheduler
        .service(b)
        .add(&helper(), schedule_request("chan"))
        .await
        .unwrap()
        .id;
    // A: deletion started (not finished); B: agent disabled in the console.
    assert!(d.store.operator().mark_deleting(a).await.unwrap());
    assert!(d.asm.directory.set_disabled(b, kb, true).await.unwrap());
    d.provider.push_response(text_response("must not be used"));
    fire_on(&d, 2, 9, 0).await;
    assert_eq!(d.provider.request_count(), 0, "nothing fired");
    assert!(
        runs(&d, a, ka, ia).await.is_empty(),
        "deleting tenant: no record"
    );
    assert!(
        runs(&d, b, kb, ib)
            .await
            .iter()
            .all(|r| r.status != RunStatus::Succeeded && r.status != RunStatus::Running),
        "disabled agent: not run"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn schedule_missed_while_suspended_catches_up_once_after_resume_in_window() {
    let (d, (a, ka), _) = two_tenants_with(false).await;
    let id = d
        .asm
        .scheduler
        .service(a)
        .add(&helper(), schedule_request("chan"))
        .await
        .unwrap()
        .id;
    d.cli(&["tenant", "suspend", &a.to_string()]);
    fire_on(&d, 2, 9, 0).await;
    assert!(
        runs(&d, a, ka, id).await.is_empty(),
        "nothing while suspended"
    );
    fire_on(&d, 2, 9, 10).await;
    assert!(runs(&d, a, ka, id).await.is_empty());

    d.cli(&["tenant", "resume", &a.to_string()]);
    d.provider.push_response(text_response("caught up"));
    fire_on(&d, 2, 9, 30).await;
    let r = runs(&d, a, ka, id).await;
    assert_eq!(r.len(), 1, "caught up exactly once: {r:?}");
    assert_eq!(r[0].status, RunStatus::Succeeded);
    fire_on(&d, 2, 9, 45).await;
    assert_eq!(runs(&d, a, ka, id).await.len(), 1, "not twice");
    assert_eq!(d.provider.request_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn schedule_missed_long_ago_while_suspended_is_not_caught_up() {
    let (d, (a, ka), _) = two_tenants_with(false).await;
    let id = d
        .asm
        .scheduler
        .service(a)
        .add(&helper(), schedule_request("chan"))
        .await
        .unwrap()
        .id;
    d.cli(&["tenant", "suspend", &a.to_string()]);
    fire_on(&d, 2, 9, 0).await;
    d.cli(&["tenant", "resume", &a.to_string()]);
    // 09:00 was missed 1.5 h ago: outside the default 3600 s window.
    fire_on(&d, 2, 10, 30).await;
    assert!(
        runs(&d, a, ka, id)
            .await
            .iter()
            .all(|r| r.status != RunStatus::Succeeded),
        "not caught up outside the window"
    );
    assert_eq!(d.provider.request_count(), 0);
    // The next regular time fires normally.
    d.provider.push_response(text_response("next day"));
    fire_on(&d, 3, 9, 0).await;
    let r = runs(&d, a, ka, id).await;
    assert_eq!(
        r.iter()
            .filter(|r| r.status == RunStatus::Succeeded)
            .count(),
        1,
        "{r:?}"
    );
}

// ------------------------------------------------------------- poller

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rows_for_unknown_tenants_do_not_stall_the_poller() {
    let (d, (a, _), (b, _)) = two_tenants().await;
    let ghost = TenantId::random();
    // A stray row (e.g. a tenant hard-deleted in between); it may be
    // rejected by the schema, which is fine too.
    let _ = d
        .store
        .operator()
        .append_event(ghost, agents_store::TenantEventKind::Suspended)
        .await;
    d.cli(&["tenant", "suspend", &a.to_string()]);
    wait_until("the suspension after the stray row", PICKUP, || {
        d.discord.live(a) == 0
    })
    .await;
    assert_eq!(d.discord.live(b), 1);
    let latest = d.store.operator().latest_event_id().await.unwrap();
    wait_until_async(PICKUP, async || d.asm.events.cursor().await == latest).await;
}

async fn wait_until_async(limit: Duration, mut done: impl AsyncFnMut() -> bool) {
    let start = std::time::Instant::now();
    while !done().await {
        assert!(start.elapsed() < limit, "timed out after {limit:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ------------------------------------------------------------- console edits

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn console_edit_applies_only_to_its_own_tenant() {
    let (d, (a, ka), (b, _)) = two_tenants().await;
    d.asm
        .directory
        .update(a, ka, definition("helper", "ACME EDITED v3."))
        .await
        .unwrap()
        .unwrap();
    let sink: Arc<dyn TenantEventSink> = d.asm.events.clone();
    sink.emit(ConsoleEvent::Tenant(TenantEvent::AgentChanged {
        tenant_id: a,
        key: ka,
    }))
    .await
    .unwrap();
    // Updating A's key through B's scope does nothing.
    assert!(
        d.asm
            .directory
            .update(b, ka, definition("helper", "HIJACKED by globex."))
            .await
            .unwrap()
            .is_none(),
        "another tenant's agent key is not found"
    );

    d.provider.push_response(text_response("a"));
    d.deliver(a, "t", "hi").await.unwrap();
    let ra = d.request_json().pop().unwrap();
    assert!(ra.contains("ACME EDITED v3."), "{ra}");
    assert!(!ra.contains("HIJACKED"), "{ra}");

    d.provider.push_response(text_response("b"));
    d.deliver(b, "t", "hi").await.unwrap();
    let rb = d.request_json().pop().unwrap();
    assert!(rb.contains("helper of globex"), "{rb}");
    assert!(!rb.contains("ACME EDITED"), "{rb}");
}
