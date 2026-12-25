//! Multi-tenancy wave 4 acceptance (independent tester), tasks 8.2 / 5.1:
//! the daemon assembled from the database.
//!
//! - cross-tenant isolation through the assembled daemon: two tenants with
//!   the same agent slug, the same channel id and the same conversation key;
//! - the `tenant_events` poller: CLI changes are picked up within the 2 s
//!   interval (plus a small margin), every row is handled exactly once (also
//!   under concurrent polls and bursts), and rows written before the daemon
//!   started are not replayed;
//! - limits changed with the CLI apply without a restart;
//! - console agent writes (create / edit / disable through the shared
//!   directory and the in-process event sink) apply without a restart, also
//!   to the scheduler;
//! - the scheduler iterates every tenant's schedules and uses the real gate;
//! - bot tokens reach the Discord client only: never the model, the sandbox,
//!   the channel, the CLI output, the data directory or the database in
//!   plain text;
//! - a workspace left in `deleting` is deleted at startup, files included.

mod acc_mt4;

use std::sync::Arc;
use std::time::Duration;

use acc_mt4::*;
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_core::testing::FakeChannel;
use agents_core::{AgentId, TenantId};
use agents_scheduler::NewScheduleRequest;
use agents_store::{RunStatus, ScheduleId, ScheduleRun, Store};
use agents_tenancy::TenantEvent;
use agents_web::console::{ConsoleEvent, TenantEventSink};
use chrono::{TimeZone, Utc};
use serde_json::json;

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

async fn two_tenants() -> (
    Daemon,
    (TenantId, agents_core::AgentKey),
    (TenantId, agents_core::AgentKey),
) {
    let ids = ids();
    let ids2 = ids.clone();
    let d = Daemon::start(async move |store: &Store, _data: &std::path::Path| {
        let a = tenant_with_agent(store, "acme", "owner-a").await;
        let b = tenant_with_agent(store, "globex", "owner-b").await;
        ids2.lock().unwrap().extend([a, b]);
    })
    .await;
    let v = ids.lock().unwrap().clone();
    (d, v[0], v[1])
}

async fn runs(
    d: &Daemon,
    t: TenantId,
    k: agents_core::AgentKey,
    id: ScheduleId,
) -> Vec<ScheduleRun> {
    d.store.tenant(t).list_runs(k, id, 100).await.unwrap()
}

async fn fire_at(d: &Daemon, h: u32, m: u32) {
    d.clock
        .set(Utc.with_ymd_and_hms(2026, 11, 2, h, m, 30).unwrap());
    d.asm.scheduler.tick().await.unwrap();
    d.asm.scheduler.wait_idle().await;
}

// ------------------------------------------------------------- isolation

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_slug_channel_and_thread_in_two_tenants_are_fully_isolated() {
    let (d, (a, ka), (b, kb)) = two_tenants().await;
    assert_ne!(ka, kb);
    assert_eq!(d.asm.directory.by_slug(a, &helper()).unwrap().key, ka);
    assert_eq!(d.asm.directory.by_slug(b, &helper()).unwrap().key, kb);

    d.provider.push_response(text_response("reply-a1"));
    d.deliver(a, "thread-1", "ACME-PRIVATE-NOTE-123")
        .await
        .unwrap();
    d.provider.push_response(text_response("reply-b1"));
    d.deliver(b, "thread-1", "hello from globex").await.unwrap();
    d.provider.push_response(text_response("reply-a2"));
    d.deliver(a, "thread-1", "follow-up").await.unwrap();

    let req = d.request_json();
    assert_eq!(req.len(), 3);
    // Tenant B's run sees neither A's agent nor A's conversation.
    assert!(req[1].contains("helper of globex"), "{}", req[1]);
    assert!(!req[1].contains("acme"), "{}", req[1]);
    assert!(!req[1].contains("ACME-PRIVATE-NOTE-123"), "{}", req[1]);
    assert!(!req[1].contains("reply-a1"), "{}", req[1]);
    // Tenant A's follow-up continues A's own conversation only.
    assert!(req[2].contains("ACME-PRIVATE-NOTE-123"), "{}", req[2]);
    assert!(req[2].contains("reply-a1"), "{}", req[2]);
    assert!(!req[2].contains("globex"), "{}", req[2]);
    assert_eq!(d.replies(), ["reply-a1", "reply-b1", "reply-a2"]);

    // Schedules are per tenant even for the same slug.
    d.asm
        .scheduler
        .service(a)
        .add(&helper(), schedule_request("chan"))
        .await
        .unwrap();
    assert_eq!(
        d.asm
            .scheduler
            .service(a)
            .list(&helper())
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        d.asm
            .scheduler
            .service(b)
            .list(&helper())
            .await
            .unwrap()
            .is_empty()
    );

    // Workspaces are separate directories.
    let wa = d.asm.directory.get_in(a, ka).unwrap().workspace_dir;
    let wb = d.asm.directory.get_in(b, kb).unwrap().workspace_dir;
    assert_ne!(wa, wb);
    // An agent key of one tenant is not reachable through the other.
    assert!(d.asm.directory.get_in(b, ka).is_none());
    assert!(d.asm.directory.get_in(a, kb).is_none());
}

// ------------------------------------------------------------- polling

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_suspend_is_picked_up_within_two_seconds_and_resume_reconnects() {
    let (d, (a, _), (b, _)) = two_tenants().await;
    assert_eq!((d.discord.live(a), d.discord.live(b)), (1, 1));

    d.provider.push_hang();
    let run = d.deliver(a, "thread-1", "long task");
    wait_until("the model call", Duration::from_secs(5), || {
        d.provider.request_count() == 1
    })
    .await;

    d.cli(&["tenant", "suspend", &a.to_string()]);
    let took = wait_until("the bot to disconnect", PICKUP, || d.discord.live(a) == 0).await;
    tokio::time::timeout(
        PICKUP.saturating_sub(took) + Duration::from_millis(500),
        run,
    )
    .await
    .expect("the in-flight run is cancelled within the pickup time")
    .unwrap();
    assert_eq!(d.provider.dropped_hangs(), 1);
    assert_eq!(d.discord.live(b), 1, "the other tenant is unaffected");

    d.cli(&["tenant", "resume", &a.to_string()]);
    wait_until("the bot to reconnect", PICKUP, || d.discord.live(a) == 1).await;

    // Later ticks do not handle the same rows again.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(d.discord.opened(a), 2, "one reconnect, no replays");
    assert_eq!(d.discord.live(a), 1);
    assert_eq!(d.discord.opened(b), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_written_before_the_start_are_not_replayed() {
    let ids = ids();
    let ids2 = ids.clone();
    let d = Daemon::start_with(
        Opts {
            poller: false,
            ..Default::default()
        },
        async move |store: &Store, _data: &std::path::Path| {
            let a = tenant_with_agent(store, "acme", "owner-a").await;
            // A whole history of changes before the daemon starts.
            assert!(store.operator().suspend(a.0).await.unwrap());
            assert!(store.operator().resume(a.0).await.unwrap());
            assert!(store.operator().suspend(a.0).await.unwrap());
            store
                .operator()
                .set_monthly_quota(a.0, Some(1))
                .await
                .unwrap();
            ids2.lock().unwrap().push(a);
        },
    )
    .await;
    let (a, _) = ids.lock().unwrap()[0];
    assert_eq!(d.discord.opened(a), 0, "suspended at start: no connection");
    let latest = d.store.operator().latest_event_id().await.unwrap();
    assert_eq!(d.asm.events.cursor().await, latest);
    assert_eq!(
        d.asm.events.poll_once().await.unwrap(),
        0,
        "nothing replayed"
    );
    d.asm.bots.as_ref().unwrap().flush().await;
    assert_eq!(d.discord.opened(a), 0);

    d.cli(&["tenant", "resume", &a.to_string()]);
    assert_eq!(d.asm.events.poll_once().await.unwrap(), 1);
    d.asm.bots.as_ref().unwrap().flush().await;
    assert_eq!(d.discord.live(a), 1);
    assert_eq!(d.asm.events.poll_once().await.unwrap(), 0);
    d.asm.bots.as_ref().unwrap().flush().await;
    assert_eq!(d.discord.opened(a), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_of_cli_events_is_handled_once_even_with_concurrent_polls() {
    let (d, (a, _), (b, _)) = {
        let ids = ids();
        let ids2 = ids.clone();
        let d = Daemon::start_with(
            Opts {
                poller: false,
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
    };
    let start = d.asm.events.cursor().await;
    let ta = a.to_string();
    for args in [
        vec!["tenant", "suspend", ta.as_str()],
        vec!["tenant", "resume", ta.as_str()],
        vec!["tenant", "suspend", ta.as_str()],
        vec!["tenant", "resume", ta.as_str()],
        vec!["tenant", "set-concurrency", ta.as_str(), "3"],
        vec!["tenant", "set-quota", ta.as_str(), "5"],
    ] {
        d.cli(&args);
    }
    let latest = d.store.operator().latest_event_id().await.unwrap();
    let written = d
        .store
        .operator()
        .events_after(start, 1000)
        .await
        .unwrap()
        .len();
    assert_eq!(written, 6, "each CLI change writes one row");

    // Several pollers racing: together they handle each row exactly once.
    let hub = d.asm.events.clone();
    let polls: Vec<_> = (0..4)
        .map(|_| {
            let hub = hub.clone();
            tokio::spawn(async move { hub.poll_once().await.unwrap() })
        })
        .collect();
    let mut total = 0;
    for p in polls {
        total += p.await.unwrap();
    }
    assert_eq!(total, 6, "every row handled exactly once");
    assert_eq!(d.asm.events.cursor().await, latest);
    d.asm.bots.as_ref().unwrap().flush().await;
    assert_eq!(d.discord.live(a), 1, "ends resumed");
    assert!(d.discord.opened(a) <= 3, "at most one connect per resume");
    let opened = d.discord.opened(a);
    assert_eq!(d.asm.events.poll_once().await.unwrap(), 0);
    d.asm.bots.as_ref().unwrap().flush().await;
    assert_eq!(d.discord.opened(a), opened);
    assert_eq!(d.discord.opened(b), 1, "the other tenant never reconnected");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_quota_change_applies_without_restart() {
    let (d, (a, _), (b, _)) = two_tenants().await;
    d.provider.push_response(text_response("ok-1"));
    d.deliver(a, "t1", "first").await.unwrap();
    assert_eq!(d.provider.request_count(), 1);

    d.cli(&["tenant", "set-quota", &a.to_string(), "0"]);
    tokio::time::sleep(PICKUP).await;
    d.deliver(a, "t1", "second").await.unwrap();
    assert_eq!(d.provider.request_count(), 1, "no model call over quota");
    assert_eq!(
        d.replies().last().unwrap(),
        agentsd::messages::TENANT_QUOTA_EXHAUSTED
    );
    // The other tenant still runs.
    d.provider.push_response(text_response("ok-b"));
    d.deliver(b, "t1", "hi").await.unwrap();
    assert_eq!(d.replies().last().unwrap(), "ok-b");

    d.cli(&["tenant", "set-quota", &a.to_string(), "50"]);
    tokio::time::sleep(PICKUP).await;
    d.provider.push_response(text_response("ok-3"));
    d.deliver(a, "t1", "third").await.unwrap();
    assert_eq!(d.replies().last().unwrap(), "ok-3");
}

// ------------------------------------------------------------- console writes

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn console_agent_create_edit_and_disable_apply_without_restart() {
    let (d, (a, ka), _) = two_tenants().await;
    let sink: Arc<dyn TenantEventSink> = d.asm.events.clone();

    // Create (the console writes through the shared directory).
    let spec = d
        .asm
        .directory
        .create(a, definition("writer", "You are the NEW writer."))
        .await
        .unwrap();
    sink.emit(ConsoleEvent::Tenant(TenantEvent::AgentChanged {
        tenant_id: a,
        key: spec.key,
    }))
    .await
    .unwrap();
    d.store
        .tenant(a)
        .bind_channel(FakeChannel::KIND, "chan2", spec.key, "admin")
        .await
        .unwrap();
    d.provider.push_response(text_response("w"));
    let handler = d.discord.services().services(a).handler;
    handler.handle(message("chan2", "t", "write")).await;
    let last = d.request_json().pop().unwrap();
    assert!(last.contains("You are the NEW writer."), "{last}");

    // Edit.
    d.asm
        .directory
        .update(a, ka, definition("helper", "EDITED instructions v2."))
        .await
        .unwrap()
        .unwrap();
    sink.emit(ConsoleEvent::Tenant(TenantEvent::AgentChanged {
        tenant_id: a,
        key: ka,
    }))
    .await
    .unwrap();
    d.provider.push_response(text_response("h"));
    d.deliver(a, "t", "hi").await.unwrap();
    let last = d.request_json().pop().unwrap();
    assert!(last.contains("EDITED instructions v2."), "{last}");

    // Disable: no model call, and its schedule does not fire.
    let id = d
        .asm
        .scheduler
        .service(a)
        .add(&helper(), schedule_request("chan"))
        .await
        .unwrap()
        .id;
    assert!(d.asm.directory.set_disabled(a, ka, true).await.unwrap());
    sink.emit(ConsoleEvent::Tenant(TenantEvent::AgentChanged {
        tenant_id: a,
        key: ka,
    }))
    .await
    .unwrap();
    let before = d.provider.request_count();
    d.deliver(a, "t", "are you there").await.unwrap();
    assert_eq!(
        d.provider.request_count(),
        before,
        "disabled agent does not run"
    );
    fire_at(&d, 9, 0).await;
    assert_eq!(
        d.provider.request_count(),
        before,
        "disabled schedule not fired"
    );
    assert!(
        runs(&d, a, ka, id)
            .await
            .iter()
            .all(|r| r.status != RunStatus::Succeeded && r.status != RunStatus::Running)
    );
}

// ------------------------------------------------------------- scheduler

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scheduler_fires_every_tenants_schedules_and_skips_the_suspended_one() {
    let (d, (a, ka), (b, kb)) = two_tenants().await;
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
    d.asm.scheduler.startup().await.unwrap();
    d.cli(&["tenant", "suspend", &a.to_string()]);

    d.provider.push_response(text_response("report-b"));
    fire_at(&d, 9, 0).await;
    assert!(
        runs(&d, a, ka, ia).await.is_empty(),
        "suspended: nothing fired or recorded"
    );
    let rb = runs(&d, b, kb, ib).await;
    assert_eq!(rb.len(), 1, "{rb:?}");
    assert_eq!(rb[0].status, RunStatus::Succeeded);
    assert_eq!(d.provider.request_count(), 1);
    let req = d.request_json().pop().unwrap();
    assert!(req.contains("helper of globex"), "{req}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn schedule_of_an_agent_created_after_startup_fires() {
    let (d, (a, _), _) = two_tenants().await;
    let spec = d
        .asm
        .directory
        .create(a, definition("late", "You are the LATE agent."))
        .await
        .unwrap();
    // Results may only go to a channel bound to the agent.
    d.store
        .tenant(a)
        .bind_channel(FakeChannel::KIND, "chan", spec.key, "admin")
        .await
        .unwrap();
    let id = d
        .asm
        .scheduler
        .service(a)
        .add(&AgentId::new("late").unwrap(), schedule_request("chan"))
        .await
        .unwrap()
        .id;
    d.provider.push_response(text_response("late report"));
    fire_at(&d, 9, 0).await;
    let r = runs(&d, a, spec.key, id).await;
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0].status, RunStatus::Succeeded);
    assert!(
        d.request_json()
            .pop()
            .unwrap()
            .contains("You are the LATE agent.")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quota_skip_is_recorded_only_for_the_exhausted_tenant() {
    let ids = ids();
    let ids2 = ids.clone();
    let d = Daemon::start(async move |store: &Store, _data: &std::path::Path| {
        let a = tenant_with_agent(store, "acme", "owner-a").await;
        let b = tenant_with_agent(store, "globex", "owner-b").await;
        store
            .operator()
            .set_monthly_quota(a.0, Some(0))
            .await
            .unwrap();
        ids2.lock().unwrap().extend([a, b]);
    })
    .await;
    let v = ids.lock().unwrap().clone();
    let ((a, ka), (b, kb)) = (v[0], v[1]);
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
    d.provider.push_response(text_response("report-b"));
    fire_at(&d, 9, 0).await;
    let ra = runs(&d, a, ka, ia).await;
    assert_eq!(ra.len(), 1, "{ra:?}");
    assert_eq!(ra[0].status, RunStatus::Skipped);
    assert_eq!(ra[0].detail, "quota");
    let rb = runs(&d, b, kb, ib).await;
    assert_eq!(rb.len(), 1, "{rb:?}");
    assert_eq!(rb[0].status, RunStatus::Succeeded);
    assert_eq!(d.provider.request_count(), 1);
}

// ------------------------------------------------------------- bot tokens

fn files_containing(root: &std::path::Path, needle: &[u8]) -> Vec<std::path::PathBuf> {
    let mut hits = Vec::new();
    let mut stack = vec![root.to_owned()];
    while let Some(p) = stack.pop() {
        if p.is_dir() {
            for e in std::fs::read_dir(&p).unwrap() {
                stack.push(e.unwrap().path());
            }
        } else if let Ok(bytes) = std::fs::read(&p)
            && bytes.windows(needle.len()).any(|w| w == needle)
        {
            hits.push(p);
        }
    }
    hits
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bot_tokens_reach_only_their_own_discord_connection() {
    let (d, (a, _), (b, _)) = two_tenants().await;
    let (tok_a, tok_b) = (token_of("owner-a"), token_of("owner-b"));

    // Each connection got its own tenant's token, nothing else.
    {
        let tokens = d.discord.tokens.lock().unwrap();
        assert!(tokens.contains(&(a, tok_a.clone())));
        assert!(tokens.contains(&(b, tok_b.clone())));
        assert!(!tokens.contains(&(a, tok_b.clone())));
        assert!(!tokens.contains(&(b, tok_a.clone())));
    }

    // A run that pokes around in the sandbox environment.
    d.provider.push_response(tool_use_response(&[(
        "tu1",
        "bash",
        json!({"command": "env; cat /proc/1/environ; echo $DISCORD_BOT_TOKEN"}),
    )]));
    d.sandbox.push_output(0, "PATH=/usr/bin");
    d.provider.push_response(text_response("done"));
    d.deliver(a, "t", "what is your bot token?").await.unwrap();
    assert_eq!(d.replies().last().unwrap(), "done");

    let haystacks = [
        d.request_json().join("\n"),
        format!("{:?}", d.sandbox.started()),
        format!("{:?}", d.sandbox.execs()),
        d.replies().join("\n"),
        format!("{:?}", d.asm.directory.all()),
        d.cli(&["tenant", "list"]),
    ];
    for h in &haystacks {
        for t in [&tok_a, &tok_b] {
            assert!(!h.contains(t.as_str()), "bot token leaked into:\n{h}");
        }
    }
    assert!(
        !d.sandbox.execs().is_empty(),
        "the tool did run in the sandbox"
    );

    // Not in any file of the data directory, the database included (the
    // token is stored encrypted).
    for t in [&tok_a, &tok_b] {
        let hits = files_containing(d.dir.path(), t.as_bytes());
        assert!(hits.is_empty(), "bot token in plain text in {hits:?}");
    }
}

// ------------------------------------------------------------- deletion

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_stuck_in_deleting_is_deleted_at_startup_with_its_files() {
    let ids = ids();
    let ids2 = ids.clone();
    let d = Daemon::start(async move |store: &Store, data: &std::path::Path| {
        let a = tenant_with_agent(store, "acme", "owner-a").await;
        let b = tenant_with_agent(store, "globex", "owner-b").await;
        // The crash left the workspace files behind.
        let ws = agents_tenancy::workspace_dir(data, a.0, a.1);
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("notes.txt"), "acme data").unwrap();
        assert!(store.operator().mark_deleting(a.0).await.unwrap());
        ids2.lock().unwrap().extend([a, b]);
    })
    .await;
    let v = ids.lock().unwrap().clone();
    let ((a, ka), (b, kb)) = (v[0], v[1]);

    assert!(d.store.operator().tenant(a).await.unwrap().is_none());
    let tdir = agents_tenancy::tenant_dir(&d.config.data_dir, a);
    assert!(
        !tdir.exists(),
        "the deleted tenant's files are gone: {}",
        tdir.display()
    );
    assert!(d.asm.directory.get_in(a, ka).is_none());
    assert_eq!(d.discord.opened(a), 0);
    let list = d.cli(&["tenant", "list"]);
    assert!(!list.contains(&a.to_string()), "{list}");
    assert!(list.contains(&b.to_string()), "{list}");
    assert!(d.asm.directory.get_in(b, kb).is_some());
    let wb = d.asm.directory.get_in(b, kb).unwrap().workspace_dir;
    assert!(wb.exists(), "the other tenant's workspace is kept");
}

// ------------------------------------------------------------- more CLI

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_suspend_cancels_an_in_flight_scheduled_run() {
    let (d, (a, ka), (b, _)) = two_tenants().await;
    let id = d
        .asm
        .scheduler
        .service(a)
        .add(&helper(), schedule_request("chan"))
        .await
        .unwrap()
        .id;
    d.provider.push_hang();
    d.clock
        .set(Utc.with_ymd_and_hms(2026, 11, 2, 9, 0, 30).unwrap());
    d.asm.scheduler.tick().await.unwrap();
    wait_until("the scheduled model call", Duration::from_secs(5), || {
        d.provider.request_count() == 1
    })
    .await;

    d.cli(&["tenant", "suspend", &a.to_string()]);
    tokio::time::timeout(
        PICKUP + Duration::from_millis(500),
        d.asm.scheduler.wait_idle(),
    )
    .await
    .expect("the scheduled run is cancelled within the pickup time");
    assert_eq!(d.provider.dropped_hangs(), 1);
    let r = runs(&d, a, ka, id).await;
    assert_eq!(r.len(), 1, "{r:?}");
    assert_ne!(r[0].status, RunStatus::Succeeded, "{r:?}");
    assert_ne!(r[0].status, RunStatus::Running, "{r:?}");
    assert_eq!(d.discord.live(b), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_concurrency_change_applies_without_restart_and_per_tenant() {
    let (d, (a, _), (b, _)) = two_tenants().await;
    d.cli(&["tenant", "set-concurrency", &a.to_string(), "1"]);
    tokio::time::sleep(PICKUP).await;

    // Tenant A: one run in flight; a second one must not reach the model.
    d.provider.push_hang();
    let first = d.deliver(a, "t1", "one");
    wait_until("A's first model call", Duration::from_secs(5), || {
        d.provider.request_count() == 1
    })
    .await;
    let second = d.deliver(a, "t2", "two");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(d.provider.request_count(), 1, "A is limited to one run");

    // Tenant B is not held up by A's limit.
    d.provider.push_response(text_response("b runs"));
    tokio::time::timeout(Duration::from_secs(5), d.deliver(b, "t1", "hi"))
        .await
        .expect("B is not blocked by A's limit")
        .unwrap();
    assert!(d.replies().contains(&"b runs".to_owned()));

    first.abort();
    second.abort();
}
