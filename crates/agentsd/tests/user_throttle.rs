//! security-hardening 7.1: per-user message throttle of the chat path
//! (discord-channel spec "每位使用者的訊息節流"). A refused message starts no
//! run, calls no model, writes no usage, is not marked as working, and only
//! the first refusal of a window is answered (and logged as a security
//! event). Scheduled runs are never counted.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_agent_loop::testing::text_response;
use agents_core::channel::{Author, RunStatus};
use agents_core::config::LimitsConfig;
use agents_core::testing::TEST_TENANT_ID;
use agents_store::{RateLimitScope, SecurityEventFilter, SecurityEventKind};
use agentsd::chat::UserThrottle;
use agentsd::messages;
use chrono::{Duration as ChronoDuration, Utc};
use common::*;

/// A monotonic clock the test moves by hand.
#[derive(Clone)]
struct TestInstant(Arc<Mutex<Instant>>);

impl TestInstant {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }
    fn advance(&self, by: Duration) {
        *self.0.lock().unwrap() += by;
    }
    fn source(&self) -> agentsd::chat::InstantSource {
        let me = self.0.clone();
        Arc::new(move || *me.lock().unwrap())
    }
}

const WINDOW: Duration = Duration::from_secs(600);

/// A platform whose chat accepts `limit` messages per user per 10 minutes,
/// counted with `clock`.
async fn platform(limit: u32, clock: &TestInstant) -> Platform {
    let p = Platform::new().await;
    p.assembly.chat.set_user_throttle(Some(
        UserThrottle::new(limit, WINDOW).with_clock(clock.source()),
    ));
    p.bind("chan-a", "agent-a").await;
    p
}

/// Delivers a message from `user`; returns the texts sent because of it.
async fn say_as(p: &Platform, user: &str, text: &str) -> Vec<String> {
    let before = p.sent_texts().len();
    let mut msg = message("chan-a", "t1", text);
    msg.author = Author {
        id: user.into(),
        display_name: user.into(),
    };
    p.assembly.chat.handle_for(TEST_TENANT_ID, msg).await;
    p.sent_texts()[before..].to_vec()
}

fn working_marks(p: &Platform) -> usize {
    p.channel
        .statuses
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, s)| *s == RunStatus::Working)
        .count()
}

async fn usage_calls(p: &Platform) -> u64 {
    let now = Utc::now();
    p.store
        .usage_summary(&id("agent-a"), now - ChronoDuration::hours(1), now)
        .await
        .unwrap()
        .calls
}

async fn rate_limit_events(p: &Platform) -> Vec<agents_store::SecurityEvent> {
    p.store
        .security_events()
        .query(&SecurityEventFilter {
            kind: Some(SecurityEventKind::RateLimited),
            ..Default::default()
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn the_21st_message_is_refused_once_and_later_ones_silently() {
    let clock = TestInstant::new();
    let p = platform(20, &clock).await;
    for i in 0..20 {
        p.provider
            .push_response(text_response(&format!("answer {i}")));
        let sent = say_as(&p, "u1", &format!("question {i}")).await;
        assert_eq!(sent, vec![format!("answer {i}")]);
        clock.advance(Duration::from_secs(1));
    }
    assert_eq!(p.provider.request_count(), 20);
    assert_eq!(usage_calls(&p).await, 20);
    assert_eq!(working_marks(&p), 20);

    // The 21st within the window: one reply, no run.
    let sent = say_as(&p, "u1", "question 21").await;
    assert_eq!(sent, vec![messages::USER_RATE_LIMITED.to_owned()]);
    assert_eq!(p.provider.request_count(), 20, "no model call");
    assert_eq!(usage_calls(&p).await, 20, "no usage row");
    assert_eq!(working_marks(&p), 20, "not marked as working");

    // 5 more in the same window: no run, no reply.
    for i in 0..5 {
        clock.advance(Duration::from_secs(10));
        assert!(say_as(&p, "u1", &format!("again {i}")).await.is_empty());
    }
    assert_eq!(p.provider.request_count(), 20);
    assert_eq!(usage_calls(&p).await, 20);

    // Exactly one security event, for the first refusal.
    let events = rate_limit_events(&p).await;
    assert_eq!(events.len(), 1, "{events:?}");
    let e = &events[0];
    assert_eq!(e.tenant, Some(TEST_TENANT_ID));
    assert_eq!(e.actor_user_id.as_deref(), Some("u1"));
    assert_eq!(e.subject.as_deref(), Some("discord:u1"));
    assert_eq!(e.client_ip, None);
    assert_eq!(
        e.detail.rate_limit_scope,
        Some(RateLimitScope::DiscordMessage)
    );
}

#[tokio::test]
async fn another_user_is_not_affected() {
    let clock = TestInstant::new();
    let p = platform(2, &clock).await;
    for _ in 0..2 {
        p.provider.push_response(text_response("ok"));
        say_as(&p, "alice", "hi").await;
    }
    assert_eq!(
        say_as(&p, "alice", "hi").await,
        vec![messages::USER_RATE_LIMITED.to_owned()]
    );
    p.provider.push_response(text_response("hello bob"));
    assert_eq!(say_as(&p, "bob", "hi").await, vec!["hello bob".to_owned()]);
    assert_eq!(p.provider.request_count(), 3);
}

#[tokio::test]
async fn the_user_recovers_after_the_window() {
    let clock = TestInstant::new();
    let p = platform(2, &clock).await;
    for _ in 0..2 {
        p.provider.push_response(text_response("ok"));
        say_as(&p, "u1", "hi").await;
    }
    assert_eq!(
        say_as(&p, "u1", "hi").await,
        vec![messages::USER_RATE_LIMITED.to_owned()]
    );
    clock.advance(WINDOW);
    p.provider.push_response(text_response("back again"));
    assert_eq!(say_as(&p, "u1", "hi").await, vec!["back again".to_owned()]);
    assert_eq!(p.provider.request_count(), 3);

    // A new window full again: the first refusal is answered again.
    p.provider.push_response(text_response("ok"));
    say_as(&p, "u1", "hi").await;
    assert_eq!(
        say_as(&p, "u1", "hi").await,
        vec![messages::USER_RATE_LIMITED.to_owned()]
    );
    assert_eq!(rate_limit_events(&p).await.len(), 2);
}

#[tokio::test]
async fn a_limit_of_zero_disables_the_throttle() {
    let limits = LimitsConfig {
        user_messages_per_window: 0,
        ..LimitsConfig::default()
    };
    assert!(UserThrottle::from_limits(&limits).is_none());

    let p = Platform::new().await;
    p.assembly
        .chat
        .set_user_throttle(UserThrottle::from_limits(&limits));
    p.bind("chan-a", "agent-a").await;
    for i in 0..25 {
        p.provider
            .push_response(text_response(&format!("answer {i}")));
        assert_eq!(say_as(&p, "u1", "hi").await, vec![format!("answer {i}")]);
    }
    assert!(rate_limit_events(&p).await.is_empty());
}

#[tokio::test]
async fn the_assembled_platform_applies_the_configured_default() {
    // `assemble` wires `[limits]` (default 20 per 10 minutes) with the real
    // clock; 21 messages in a row take far less than 10 minutes.
    let p = Platform::new().await;
    p.bind("chan-a", "agent-a").await;
    for _ in 0..20 {
        p.provider.push_response(text_response("ok"));
        assert_eq!(say_as(&p, "u1", "hi").await, vec!["ok".to_owned()]);
    }
    assert_eq!(
        say_as(&p, "u1", "hi").await,
        vec![messages::USER_RATE_LIMITED.to_owned()]
    );
    assert_eq!(p.provider.request_count(), 20);
}

#[tokio::test]
async fn unbound_channels_do_not_use_up_the_quota() {
    let clock = TestInstant::new();
    let p = platform(1, &clock).await;
    let mut msg = message("nowhere", "t9", "hi");
    msg.author.id = "u1".into();
    for _ in 0..3 {
        p.assembly
            .chat
            .handle_for(TEST_TENANT_ID, msg.clone())
            .await;
    }
    assert!(
        p.sent_texts().iter().all(|t| t == messages::NOT_BOUND),
        "{:?}",
        p.sent_texts()
    );
    p.provider.push_response(text_response("ok"));
    assert_eq!(say_as(&p, "u1", "hi").await, vec!["ok".to_owned()]);
}

#[tokio::test]
async fn scheduled_runs_are_not_limited() {
    let clock = TestInstant::new();
    let p = platform(1, &clock).await;
    p.provider.push_response(text_response("ok"));
    say_as(&p, "u1", "hi").await;
    assert_eq!(
        say_as(&p, "u1", "hi").await,
        vec![messages::USER_RATE_LIMITED.to_owned()]
    );
    // Scheduled runs still run while the user is limited.
    let schedule = p.add_schedule("agent-a", "chan-a", "daily summary").await;
    for i in 0..3 {
        p.provider
            .push_response(text_response(&format!("summary {i}")));
        p.run_schedule_now("agent-a", schedule).await;
        let delivered = p.sent_texts().last().unwrap().clone();
        assert!(delivered.ends_with(&format!("summary {i}")), "{delivered}");
    }
    assert_eq!(p.provider.request_count(), 4);
}
