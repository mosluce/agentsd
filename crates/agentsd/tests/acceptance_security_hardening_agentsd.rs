//! Blind acceptance tests of security-hardening on the daemon side:
//! discord-channel 「每位使用者的訊息節流」 (driven through the assembled
//! platform's chat handler with the fake model and in-memory channel),
//! security-audit-log retention / tenant deletion / operator CLI query, and
//! web-security 「公開 listener 綁定位址」 (the real `agentsd run` binary and
//! the public startup check).

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::net::IpAddr;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_agent_loop::testing::text_response;
use agents_core::config::{SecurityConfig, ServerConfig};
use agents_core::testing::TEST_TENANT_ID;
use agents_store::{NewSecurityEvent, SecurityEventFilter, SecurityEventKind, Store};
use agentsd::chat::UserThrottle;
use agentsd::messages;
use agentsd::sweep::{AuditPruneSettings, run_audit_prune};
use chrono::Utc;
use common::*;

// ===== 每位使用者的訊息節流 =========================================================

#[derive(Clone)]
struct Mono(Arc<Mutex<Instant>>);

impl Mono {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }
    fn advance(&self, d: Duration) {
        *self.0.lock().unwrap() += d;
    }
    fn source(&self) -> agentsd::chat::InstantSource {
        let c = self.0.clone();
        Arc::new(move || *c.lock().unwrap())
    }
}

fn from_user(
    channel: &str,
    thread: &str,
    text: &str,
    user: &str,
) -> agents_core::channel::InboundMessage {
    let mut m = message(channel, thread, text);
    m.author.id = user.into();
    m.author.display_name = format!("User {user}");
    m
}

async fn usage_calls(p: &Platform) -> u64 {
    p.store
        .operator()
        .usage_summary(
            TEST_TENANT_ID,
            None,
            Utc::now() - chrono::Duration::days(60),
            Utc::now() + chrono::Duration::days(60),
        )
        .await
        .unwrap()
        .calls
}

async fn deliver(p: &Platform, msg: agents_core::channel::InboundMessage) -> Vec<String> {
    let before = p.sent_texts().len();
    p.assembly.chat.handle_for(TEST_TENANT_ID, msg).await;
    p.sent_texts()[before..].to_vec()
}

/// 連續大量提及 / 超量後繼續送出 / 其他使用者不受影響 / 時間窗過後恢復,
/// with 20 messages per 10 minutes.
#[tokio::test]
async fn per_user_throttle_20_per_10_minutes() {
    let p = Platform::new().await;
    p.bind("chan", "agent-a").await;
    let mono = Mono::new();
    p.assembly.chat.set_user_throttle(Some(
        UserThrottle::new(20, Duration::from_secs(600)).with_clock(mono.source()),
    ));

    for i in 0..20 {
        p.provider
            .push_response(text_response(&format!("answer {i}")));
        let out = deliver(&p, from_user("chan", &format!("t{i}"), "hi", "uA")).await;
        assert_eq!(out, vec![format!("answer {i}")], "message {i}");
        mono.advance(Duration::from_secs(1));
    }
    assert_eq!(p.provider.request_count(), 20);
    let calls = usage_calls(&p).await;
    assert_eq!(calls, 20);

    // 21st within the window: no run, no model call, no usage, one reply.
    p.provider.push_response(text_response("MUST NOT BE USED"));
    let out = deliver(&p, from_user("chan", "t21", "hi again", "uA")).await;
    assert_eq!(out.len(), 1, "exactly one try-later reply: {out:?}");
    assert_eq!(out[0], messages::USER_RATE_LIMITED);
    assert!(
        out[0].to_lowercase().contains("try again"),
        "reply does not say to try later: {}",
        out[0]
    );
    assert_eq!(
        p.provider.request_count(),
        20,
        "21st message called the model"
    );
    assert_eq!(usage_calls(&p).await, calls, "21st message produced usage");

    // 5 more in the same window: still no runs, no further replies.
    for i in 0..5 {
        mono.advance(Duration::from_secs(1));
        let out = deliver(&p, from_user("chan", &format!("x{i}"), "more", "uA")).await;
        assert!(out.is_empty(), "extra reply #{i}: {out:?}");
    }
    assert_eq!(p.provider.request_count(), 20);
    assert_eq!(usage_calls(&p).await, calls);

    // At most one rate-limit security event for this user in this window.
    let ev = wait_events(&p.store, SecurityEventKind::RateLimited, 1).await;
    assert_eq!(ev.len(), 1, "{ev:#?}");

    // User B in the same channel is unaffected (the unused response is first
    // in the queue, so B gets it).
    let out = deliver(&p, from_user("chan", "tb", "hello", "uB")).await;
    assert_eq!(
        out,
        vec!["MUST NOT BE USED".to_owned()],
        "user B was throttled"
    );
    assert_eq!(p.provider.request_count(), 21);

    // After the window, A runs again.
    mono.advance(Duration::from_secs(601));
    p.provider.push_response(text_response("welcome back"));
    let out = deliver(&p, from_user("chan", "tz", "back", "uA")).await;
    assert_eq!(out, vec!["welcome back".to_owned()]);
    assert_eq!(p.provider.request_count(), 22);
}

async fn wait_events(
    store: &Store,
    kind: SecurityEventKind,
    n: usize,
) -> Vec<agents_store::SecurityEvent> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ev = store
            .security_events()
            .query(&SecurityEventFilter {
                kind: Some(kind),
                limit: Some(10_000),
                ..SecurityEventFilter::default()
            })
            .await
            .unwrap();
        if ev.len() >= n || Instant::now() > deadline {
            // Give a late duplicate a chance to show up.
            tokio::time::sleep(Duration::from_millis(200)).await;
            return store
                .security_events()
                .query(&SecurityEventFilter {
                    kind: Some(kind),
                    limit: Some(10_000),
                    ..SecurityEventFilter::default()
                })
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 排程執行不受此限制: a throttled user's channel still gets its scheduled
/// run.
#[tokio::test]
async fn scheduled_runs_are_not_throttled() {
    let p = Platform::new().await;
    p.bind("chan", "agent-a").await;
    let mono = Mono::new();
    p.assembly.chat.set_user_throttle(Some(
        UserThrottle::new(1, Duration::from_secs(600)).with_clock(mono.source()),
    ));
    p.provider.push_response(text_response("first"));
    assert_eq!(
        deliver(&p, from_user("chan", "t1", "hi", "u1")).await,
        vec!["first"]
    );
    let out = deliver(&p, from_user("chan", "t2", "hi", "u1")).await;
    assert_eq!(out, vec![messages::USER_RATE_LIMITED.to_owned()]);
    let before = p.provider.request_count();

    let sched = p.add_schedule("agent-a", "chan", "daily report").await;
    p.provider.push_response(text_response("scheduled result"));
    p.run_schedule_now("agent-a", sched).await;
    assert_eq!(
        p.provider.request_count(),
        before + 1,
        "scheduled run did not call the model"
    );
    assert!(
        p.sent_texts()
            .iter()
            .any(|t| t.contains("scheduled result")),
        "scheduled result not posted: {:?}",
        p.sent_texts()
    );
}

// ===== 保留期限 ======================================================================

/// 過期紀錄 via the public prune API: 181-day-old row gone, 179-day-old
/// row kept, with the default 180-day retention.
#[tokio::test]
async fn prune_removes_rows_past_the_default_retention() {
    let store = Store::open_in_memory().await.unwrap();
    let ev = store.security_events();
    let now = Utc::now();
    ev.record(
        &NewSecurityEvent::new(SecurityEventKind::Logout).subject("old-181"),
        now - chrono::Duration::days(181),
    )
    .await
    .unwrap();
    ev.record(
        &NewSecurityEvent::new(SecurityEventKind::Logout).subject("recent-179"),
        now - chrono::Duration::days(179),
    )
    .await
    .unwrap();
    let retention = SecurityConfig::default().audit_retention();
    assert_eq!(
        retention,
        Duration::from_secs(180 * 86_400),
        "default retention"
    );
    let before = now - chrono::Duration::from_std(retention).unwrap();
    let n = ev.prune(before).await.unwrap();
    assert_eq!(n, 1);
    let left: Vec<_> = ev
        .query(&SecurityEventFilter {
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| e.subject)
        .collect();
    assert_eq!(left, vec!["recent-179".to_owned()]);
}

/// 過期紀錄 via the daemon's background prune task.
#[tokio::test]
async fn background_prune_task_removes_expired_rows() {
    let store = Store::open_in_memory().await.unwrap();
    let ev = store.security_events();
    let now = Utc::now();
    ev.record(
        &NewSecurityEvent::new(SecurityEventKind::Logout).subject("old-181"),
        now - chrono::Duration::days(181),
    )
    .await
    .unwrap();
    ev.record(
        &NewSecurityEvent::new(SecurityEventKind::Logout).subject("recent-1"),
        now - chrono::Duration::days(1),
    )
    .await
    .unwrap();
    let clock = Arc::new(agents_scheduler::ManualClock::new(now));
    let settings = AuditPruneSettings {
        first_after: Duration::from_millis(10),
        interval: Duration::from_secs(3600),
        ..AuditPruneSettings::from_config(&SecurityConfig::default())
    };
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(run_audit_prune(
        store.clone(),
        clock,
        settings,
        async move {
            let _ = rx.await;
        },
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let subjects: Vec<_> = ev
            .query(&SecurityEventFilter {
                limit: Some(100),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .filter_map(|e| e.subject)
            .collect();
        if subjects == vec!["recent-1".to_owned()] {
            break;
        }
        assert!(Instant::now() < deadline, "not pruned: {subjects:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = tx.send(());
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("prune task stops")
        .unwrap();
}

/// 刪除租戶: A's rows are deleted, B's and tenant-less rows stay.
#[tokio::test]
async fn deleting_a_tenant_deletes_only_its_rows() {
    let store = Store::open_in_memory().await.unwrap();
    let a = store
        .operator()
        .create_tenant("A", "700000000000000001")
        .await
        .unwrap()
        .id;
    let b = store
        .operator()
        .create_tenant("B", "700000000000000002")
        .await
        .unwrap()
        .id;
    let ev = store.security_events();
    let now = Utc::now();
    for (t, s) in [
        (Some(a), "a1"),
        (Some(a), "a2"),
        (Some(b), "b1"),
        (None, "none1"),
    ] {
        let mut e = NewSecurityEvent::new(SecurityEventKind::GuildAdded).subject(s);
        if let Some(t) = t {
            e = e.tenant(t);
        }
        ev.record(&e, now).await.unwrap();
    }
    store.tenant(a).delete_tenant().await.unwrap();
    let mut left: Vec<_> = ev
        .query(&SecurityEventFilter {
            limit: Some(100),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| e.subject)
        .collect();
    left.sort();
    assert_eq!(left, vec!["b1".to_owned(), "none1".to_owned()]);
    assert_eq!(ev.list_for_tenant(b, 100).await.unwrap().len(), 1);
}

// ===== 營運者查詢全平台紀錄 =========================================================

fn agentsd(config: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(config).args(args);
    for k in [
        "AGENTS_CONFIG",
        "DISCORD_BOT_TOKEN",
        "AGENTS_MASTER_KEY",
        "AGENTS_LINK_SIGNING_KEY",
        "GOOGLE_CLIENT_SECRET",
        "ANTHROPIC_API_KEY",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("NO_COLOR", "1").env("RUST_LOG", "warn");
    cmd.output().unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// 查詢某 IP: all rows of that IP in the past 24 h, with tenant-less rows,
/// and nothing older or from another IP.
#[tokio::test]
async fn operator_cli_lists_one_ips_rows_of_the_last_24h_including_tenantless() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let cfg = dir.path().join("agents.toml");
    std::fs::write(&cfg, "data_dir = \"data\"\n").unwrap();
    let store = Store::open(dir.path().join("data").join("agents.db"))
        .await
        .unwrap();
    let t = store
        .operator()
        .create_tenant("T", "710000000000000001")
        .await
        .unwrap()
        .id;
    let ev = store.security_events();
    let target: IpAddr = "203.0.113.77".parse().unwrap();
    let other: IpAddr = "203.0.113.78".parse().unwrap();
    let now = Utc::now();
    let rows = [
        (
            SecurityEventKind::LoginFailed,
            None,
            Some(target),
            60,
            "mark-failed-login",
        ),
        (
            SecurityEventKind::RateLimited,
            None,
            Some(target),
            30,
            "mark-rate-limited",
        ),
        (
            SecurityEventKind::MemberAdded,
            Some(t),
            Some(target),
            10,
            "mark-member-added",
        ),
        (
            SecurityEventKind::LoginFailed,
            None,
            Some(target),
            25 * 60,
            "mark-too-old",
        ),
        (
            SecurityEventKind::LoginFailed,
            None,
            Some(other),
            5,
            "mark-other-ip",
        ),
    ];
    for (kind, tenant, ip, mins, mark) in rows {
        let mut e = NewSecurityEvent::new(kind).subject(mark).ip(ip);
        if let Some(t) = tenant {
            e = e.tenant(t);
        }
        ev.record(&e, now - chrono::Duration::minutes(mins))
            .await
            .unwrap();
    }
    drop(store);

    for json in [false, true] {
        let mut args = vec![
            "admin",
            "security-events",
            "--ip",
            "203.0.113.77",
            "--since",
            "24h",
        ];
        if json {
            args.push("--json");
        }
        let out = agentsd(&cfg, &args);
        let s = text(&out);
        assert!(out.status.success(), "{s}");
        for want in [
            "mark-failed-login",
            "mark-rate-limited",
            "mark-member-added",
        ] {
            assert!(s.contains(want), "missing {want} (json={json}):\n{s}");
        }
        for not in ["mark-too-old", "mark-other-ip"] {
            assert!(!s.contains(not), "{not} listed (json={json}):\n{s}");
        }
        if json {
            let v: serde_json::Value = serde_json::from_slice(&out.stdout)
                .unwrap_or_else(|e| panic!("not JSON ({e}):\n{s}"));
            assert_eq!(v.as_array().map(Vec::len), Some(3), "{s}");
        }
    }
}

// ===== 公開 listener 綁定位址 =======================================================

const MASTER_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

/// Runs `agentsd run` with `[server]` `server_toml` (killed after a few
/// seconds if still running); returns (exited with success or still
/// running, exited at all, output).
fn run_daemon(server_toml: &str) -> (Option<bool>, String) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let path = dir.path().join("agents.toml");
    std::fs::write(
        &path,
        format!(
            "data_dir = \"{}\"\npublic_url = \"https://agents.example.com\"\n\
             [server]\n{server_toml}\n\
             [runtime_image]\nimage = \"x:1\"\n\
             [model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n",
            data.display()
        ),
    )
    .unwrap();
    let log = dir.path().join("out.log");
    let f = std::fs::File::create(&log).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(&path).arg("run");
    for k in [
        "AGENTS_CONFIG",
        "OPENAI_API_KEY",
        "AWS_BEARER_TOKEN_BEDROCK",
        "DISCORD_CLIENT_SECRET",
        "GOOGLE_CLIENT_SECRET",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("AGENTS_MASTER_KEY", MASTER_KEY)
        .env(
            "AGENTS_LINK_SIGNING_KEY",
            "fake-link-signing-key-0123456789",
        )
        .env("ANTHROPIC_API_KEY", "sk-ant-test-FAKE-0123456789abcdef")
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "debug")
        .env("DOCKER_HOST", "unix:///nonexistent/sh-docker.sock");
    let mut child = cmd
        .stdout(Stdio::from(f.try_clone().unwrap()))
        .stderr(Stdio::from(f))
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break Some(st.success());
        }
        if start.elapsed() > Duration::from_secs(8) {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    (status, std::fs::read_to_string(&log).unwrap_or_default())
}

fn is_listen_refusal(s: &str) -> bool {
    let l = s.to_lowercase();
    l.contains("reverse proxy") && l.contains("allow_public_listen")
}

/// 誤設為所有介面: `listen = "0.0.0.0:8080"` without the allow flag refuses
/// to start, explaining reverse proxy / explicit allow.
#[test]
fn public_listen_without_allow_refuses_to_start() {
    let (status, s) = run_daemon("listen = \"0.0.0.0:8080\"");
    assert_eq!(status, Some(false), "must exit with failure:\n{s}");
    assert!(
        is_listen_refusal(&s),
        "error does not mention reverse proxy and allow_public_listen:\n{s}"
    );
}

/// 明確允許: with `allow_public_listen = true` the listen check passes and
/// a warning is logged (startup may fail later for unrelated reasons, e.g.
/// the unreachable Docker of this test).
#[test]
fn public_listen_with_allow_passes_the_check_and_warns() {
    let (_status, s) = run_daemon("listen = \"0.0.0.0:0\"\nallow_public_listen = true");
    // The allowed case logs a warning that may name the same words; a
    // refusal is an error line.
    assert!(
        !s.lines()
            .filter(|l| !l.contains(" WARN "))
            .any(is_listen_refusal),
        "refused although allowed:\n{s}"
    );
    assert!(
        s.lines()
            .any(|l| l.contains("WARN") && l.to_lowercase().contains("listen")),
        "no warning about the public listener:\n{s}"
    );
}

/// The same policy through the public startup check.
#[tokio::test]
async fn check_listen_address_policy() {
    let server = |listen: &str, allow: bool| ServerConfig {
        listen: listen.into(),
        allow_public_listen: allow,
        ..ServerConfig::default()
    };
    let err = agentsd::app::check_listen_address(&server("0.0.0.0:8080", false))
        .await
        .expect_err("0.0.0.0 without allow must be refused");
    let msg = format!("{err:#}");
    assert!(is_listen_refusal(&msg), "{msg}");
    agentsd::app::check_listen_address(&server("0.0.0.0:8080", true))
        .await
        .expect("allowed public listen");
    agentsd::app::check_listen_address(&server("127.0.0.1:8080", false))
        .await
        .expect("loopback");
    assert!(
        agentsd::app::check_listen_address(&server("[::]:8080", false))
            .await
            .is_err(),
        "[::] is not loopback"
    );
}
