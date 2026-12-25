//! Multi-tenancy wave 4 acceptance (independent tester): nothing the
//! assembled daemon logs, at any level, contains a tenant's bot token —
//! through startup, bot (re)connects, CLI events, console events, runs with
//! tools, quota skips and workspace deletion.
//!
//! This file installs a process-wide TRACE subscriber, so it holds a single
//! test.

mod acc_mt4;

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acc_mt4::*;
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_store::Store;
use agents_tenancy::TenantEvent;
use agents_web::console::{ConsoleEvent, TenantEventSink};
use serde_json::json;

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Buf {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bot_tokens_never_appear_in_any_log_line() {
    let buf = Buf::default();
    let writer = buf.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();

    let ids = ids();
    let ids2 = ids.clone();
    let d = Daemon::start(async move |store: &Store, _data: &std::path::Path| {
        let a = tenant_with_agent(store, "acme", "owner-a").await;
        let b = tenant_with_agent(store, "globex", "owner-b").await;
        let c = tenant_with_agent(store, "initech", "owner-c").await;
        store.operator().mark_deleting(c.0).await.unwrap();
        ids2.lock().unwrap().extend([a, b, c]);
    })
    .await;
    let v = ids.lock().unwrap().clone();
    let ((a, _), (b, _)) = (v[0], v[1]);

    // A run with a tool call.
    d.provider.push_response(tool_use_response(&[(
        "tu1",
        "bash",
        json!({"command": "env"}),
    )]));
    d.sandbox.push_output(0, "PATH=/usr/bin");
    d.provider.push_response(text_response("done"));
    d.deliver(a, "t", "hi").await.unwrap();

    // Console: bot replaced, guilds changed.
    d.asm
        .events
        .emit(ConsoleEvent::Tenant(TenantEvent::BotChanged {
            tenant_id: b,
        }))
        .await
        .unwrap();
    d.asm
        .events
        .emit(ConsoleEvent::GuildsChanged(b))
        .await
        .unwrap();

    // CLI: suspend, quota, resume (picked up by the poller).
    d.cli(&["tenant", "suspend", &a.to_string()]);
    d.cli(&["tenant", "set-quota", &b.to_string(), "0"]);
    tokio::time::sleep(Duration::from_millis(2600)).await;
    d.deliver(b, "t", "over quota").await.unwrap();
    d.cli(&["tenant", "resume", &a.to_string()]);
    tokio::time::sleep(Duration::from_millis(2600)).await;

    // Console: delete a workspace.
    d.store.operator().mark_deleting(b).await.unwrap();
    d.asm.directory.remove_tenant(b).await;
    d.store.tenant(b).delete_tenant().await.unwrap();
    d.asm
        .events
        .emit(ConsoleEvent::Tenant(TenantEvent::Deleted { tenant_id: b }))
        .await
        .unwrap();
    d.asm.bots.as_ref().unwrap().flush().await;
    d.asm.events.poll_once().await.unwrap();

    let logs = buf.text();
    assert!(
        logs.contains("tenant event"),
        "the log capture works (polled events are logged):\n{logs}"
    );
    for owner in ["owner-a", "owner-b", "owner-c"] {
        let token = token_of(owner);
        assert!(
            !logs.contains(&token),
            "bot token of {owner} logged:\n{logs}"
        );
        // Not even a recognizable part of it.
        assert!(!logs.contains("MT4-BOT-TOKEN-SECRET"), "{logs}");
    }
    assert!(!logs.contains(MASTER_KEY), "master key logged");
}
