//! Round-2 black-box acceptance tests for agent-tool-loop tasks 4.1–4.3
//! (store track): edge cases of conversations, append-only history, usage
//! summaries and cost rounding that round 1 did not cover.

mod common;
use common::{Legacy, key_of};

use std::collections::HashSet;

use agents_core::{AgentId, RunId};
use agents_store::{
    ConversationId, MessageRole, StoreError, UsageRecord, UsageSummary,
    usage::{TokenCounts, UnitPrices, cost_micros},
};
use chrono::{Duration, Utc};
use serde_json::{Value, json};

fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

fn rec(agent: &AgentId, conv: Option<ConversationId>, n: u64) -> UsageRecord {
    UsageRecord {
        agent_key: key_of(agent),
        conversation_id: conv,
        run_id: RunId::new(),
        provider: "bedrock".into(),
        model: "claude-test".into(),
        input_tokens: n,
        output_tokens: 10 * n,
        cache_creation_tokens: 100 * n,
        cache_read_tokens: 1000 * n,
        cost_micros: 7 * n,
    }
}

// ------------------------------------------------------- conversations

#[tokio::test]
async fn get_or_create_returns_the_same_conversation_as_active_lookup() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let before = Utc::now() - Duration::seconds(1);
    let c1 = s
        .get_or_create_conversation(&a, "discord", "t1")
        .await
        .unwrap();
    let c2 = s
        .get_or_create_conversation(&a, "discord", "t1")
        .await
        .unwrap();
    let active = s.active_conversation(&a, "discord", "t1").await.unwrap();
    assert_eq!(c1, c2);
    assert_eq!(Some(c1.clone()), active);
    assert_eq!(c1.agent_key, key_of(&a));
    assert_eq!(c1.channel_kind, "discord");
    assert_eq!(c1.conversation_key, "t1");
    assert!(c1.superseded_at.is_none());
    assert!(c1.created_at >= before && c1.created_at <= Utc::now());
}

#[tokio::test]
async fn conversation_identity_is_exact_and_case_sensitive() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let keys = ["T1", "t1", "t1 ", "t%", "t_", "對話-1"];
    let mut ids = HashSet::new();
    for k in keys {
        ids.insert(
            s.get_or_create_conversation(&a, "discord", k)
                .await
                .unwrap()
                .id,
        );
    }
    ids.insert(
        s.get_or_create_conversation(&a, "Discord", "t1")
            .await
            .unwrap()
            .id,
    );
    assert_eq!(ids.len(), keys.len() + 1);
    // A LIKE-style match would let "t%" find "t1".
    assert_eq!(
        s.active_conversation(&a, "discord", "t%")
            .await
            .unwrap()
            .unwrap()
            .conversation_key,
        "t%"
    );
    assert!(
        s.active_conversation(&a, "discord", "t")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn concurrent_get_or_create_on_file_db_yields_one_active_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let s = Legacy::open(dir.path().join("agents.db")).await.unwrap();
    let a = id("a");
    let mut handles = Vec::new();
    for _ in 0..16 {
        let s = s.clone();
        let a = a.clone();
        handles.push(tokio::spawn(async move {
            s.get_or_create_conversation(&a, "discord", "race").await
        }));
    }
    let mut ids = HashSet::new();
    for h in handles {
        ids.insert(h.await.unwrap().unwrap().id);
    }
    assert_eq!(
        ids.len(),
        1,
        "concurrent creators must converge on one conversation"
    );
}

#[tokio::test]
async fn superseded_conversation_is_read_only_but_keeps_history() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let b = id("b");
    let c = s.create_conversation(&a, "discord", "t").await.unwrap();
    s.append_message(&a, c.id, MessageRole::User, &json!("hi"))
        .await
        .unwrap();
    assert!(s.supersede_conversation(&a, c.id).await.unwrap());
    // Superseding twice is a no-op.
    assert!(!s.supersede_conversation(&a, c.id).await.unwrap());
    assert!(
        s.active_conversation(&a, "discord", "t")
            .await
            .unwrap()
            .is_none()
    );

    let err = s
        .append_message(&a, c.id, MessageRole::Assistant, &json!("late"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");

    let hist = s.conversation_messages(&a, c.id).await.unwrap();
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].content, json!("hi"));
    // The superseded history is still invisible to other agents.
    assert!(s.conversation_messages(&b, c.id).await.unwrap().is_empty());

    // A new conversation for the same key starts empty and gets a new id.
    let n = s
        .get_or_create_conversation(&a, "discord", "t")
        .await
        .unwrap();
    assert_ne!(n.id, c.id);
    assert!(s.conversation_messages(&a, n.id).await.unwrap().is_empty());
    assert_eq!(
        s.append_message(&a, n.id, MessageRole::User, &json!("x"))
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn foreign_agent_attempts_leave_owner_state_untouched() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    // Agent ids that share a prefix must not match each other.
    let b = id("ab");
    let c = s.create_conversation(&a, "discord", "t").await.unwrap();
    s.append_message(&a, c.id, MessageRole::User, &json!("one"))
        .await
        .unwrap();

    assert!(
        s.append_message(&b, c.id, MessageRole::User, &json!("x"))
            .await
            .is_err()
    );
    assert!(!s.supersede_conversation(&b, c.id).await.unwrap());
    assert!(s.conversation_messages(&b, c.id).await.unwrap().is_empty());
    assert!(
        s.active_conversation(&b, "discord", "t")
            .await
            .unwrap()
            .is_none()
    );

    // Owner's conversation is still active and its seq was not consumed.
    assert_eq!(
        s.active_conversation(&a, "discord", "t")
            .await
            .unwrap()
            .unwrap()
            .id,
        c.id
    );
    assert_eq!(
        s.append_message(&a, c.id, MessageRole::Assistant, &json!("two"))
            .await
            .unwrap(),
        2
    );
    assert_eq!(s.conversation_messages(&a, c.id).await.unwrap().len(), 2);
}

#[tokio::test]
async fn errors_do_not_echo_message_content() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let b = id("b");
    let c = s.create_conversation(&a, "discord", "t").await.unwrap();
    let secret = "sk-ant-api03-SECRETSECRETSECRET";
    let content = json!([{"type": "text", "text": format!("my key is {secret}")}]);
    let err = s
        .append_message(&b, c.id, MessageRole::User, &content)
        .await
        .unwrap_err();
    assert!(!err.to_string().contains(secret));
    assert!(!format!("{err:?}").contains(secret));
    let unknown = ConversationId(uuid::Uuid::new_v4());
    let err = s
        .append_message(&a, unknown, MessageRole::User, &content)
        .await
        .unwrap_err();
    assert!(!err.to_string().contains(secret));
    assert!(!format!("{err:?}").contains(secret));
}

// ------------------------------------------------------- content round trip

fn edge_contents() -> Vec<Value> {
    vec![
        // Messages API allows plain string content.
        json!("plain string content"),
        json!([]),
        json!({}),
        json!(""),
        json!([{"type": "text", "text": "nul\u{0000}tab\tquote\"backslash\\ /slash"}]),
        json!([{"type": "text", "text": "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} עברית 中文 \u{FEFF}"}]),
        json!({"n": [u64::MAX, i64::MIN, 0, -1, 0.1, 1e-7, 1.7976931348623157e308, 5e-324]}),
        json!([{
            "type": "thinking",
            "thinking": "Let me think…\n\n```rust\nfn main() {}\n```",
            "signature": "EqQBCkYIARgCIkB".repeat(64),
        }, {
            "type": "redacted_thinking",
            "data": "AAAA/+==".repeat(100),
        }, {
            "type": "tool_use",
            "id": "toolu_01",
            "name": "bash",
            "input": {"command": "echo 'a\nb'", "deep": {"x": {"y": {"z": [[[null, true, false]]]}}}},
        }]),
        json!([{"type": "tool_result", "tool_use_id": "toolu_01", "content": [{"type": "text", "text": "x".repeat(4 * 1024 * 1024)}], "is_error": false}]),
    ]
}

#[tokio::test]
async fn edge_contents_round_trip_to_identical_bytes() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let c = s.create_conversation(&a, "discord", "t").await.unwrap();
    let contents = edge_contents();
    for (i, v) in contents.iter().enumerate() {
        let role = if i % 2 == 0 {
            MessageRole::User
        } else {
            MessageRole::Assistant
        };
        let seq = s.append_message(&a, c.id, role, v).await.unwrap();
        assert_eq!(seq as usize, i + 1);
    }
    let hist = s.conversation_messages(&a, c.id).await.unwrap();
    assert_eq!(hist.len(), contents.len());
    for (i, (m, v)) in hist.iter().zip(&contents).enumerate() {
        assert_eq!(m.seq as usize, i + 1);
        let role = if i % 2 == 0 {
            MessageRole::User
        } else {
            MessageRole::Assistant
        };
        assert_eq!(m.role, role);
        assert_eq!(&m.content, v, "message {i}");
        assert_eq!(
            serde_json::to_string(&m.content).unwrap(),
            serde_json::to_string(v).unwrap(),
            "message {i} bytes"
        );
    }
}

#[tokio::test]
async fn long_history_stays_contiguous_and_ordered_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let a = id("a");
    let (live, old) = {
        let s = Legacy::open(&path).await.unwrap();
        let old = s.create_conversation(&a, "discord", "t").await.unwrap();
        s.append_message(&a, old.id, MessageRole::User, &json!("old"))
            .await
            .unwrap();
        s.supersede_conversation(&a, old.id).await.unwrap();
        let live = s.create_conversation(&a, "discord", "t").await.unwrap();
        for i in 0..300u32 {
            s.append_message(&a, live.id, MessageRole::User, &json!({ "i": i }))
                .await
                .unwrap();
        }
        (live.id, old.id)
    };
    let s = Legacy::open(&path).await.unwrap();
    let active = s
        .active_conversation(&a, "discord", "t")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.id, live, "superseded state must survive restart");
    let hist = s.conversation_messages(&a, live).await.unwrap();
    assert_eq!(hist.len(), 300);
    for (i, m) in hist.iter().enumerate() {
        assert_eq!(m.seq as usize, i + 1);
        assert_eq!(m.content, json!({ "i": i }));
    }
    assert_eq!(s.conversation_messages(&a, old).await.unwrap().len(), 1);
    assert_eq!(
        s.append_message(&a, live, MessageRole::Assistant, &json!("next"))
            .await
            .unwrap(),
        301
    );
}

// ------------------------------------------------------------- usage

#[tokio::test]
async fn summary_up_to_now_includes_a_call_recorded_just_before() {
    // `agentsd usage --to <now>` right after a model call must count it.
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let from = Utc::now() - Duration::hours(1);
    s.record_usage(&rec(&a, None, 1)).await.unwrap();
    let to = Utc::now();
    let sum = s.usage_summary(&a, from, to).await.unwrap();
    assert_eq!(sum.calls, 1, "a call recorded before `to` must be included");
}

#[tokio::test]
async fn summary_counts_calls_with_and_without_conversation() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let c = s.create_conversation(&a, "discord", "t").await.unwrap();
    // Three loop rounds in one conversation plus one call outside it.
    for _ in 0..3 {
        s.record_usage(&rec(&a, Some(c.id), 1)).await.unwrap();
    }
    s.record_usage(&rec(&a, None, 2)).await.unwrap();
    let now = Utc::now();
    let sum = s
        .usage_summary(&a, now - Duration::days(1), now + Duration::days(1))
        .await
        .unwrap();
    assert_eq!(
        sum,
        UsageSummary {
            calls: 4,
            input_tokens: 5,
            output_tokens: 50,
            cache_creation_tokens: 500,
            cache_read_tokens: 5000,
            cost_micros: 35,
        }
    );
}

#[tokio::test]
async fn summary_isolation_with_prefix_agent_ids_and_empty_ranges() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let ab = id("ab");
    s.record_usage(&rec(&a, None, 1)).await.unwrap();
    s.record_usage(&rec(&ab, None, 100)).await.unwrap();
    let now = Utc::now();
    let (from, to) = (now - Duration::days(1), now + Duration::days(1));
    assert_eq!(s.usage_summary(&a, from, to).await.unwrap().input_tokens, 1);
    assert_eq!(
        s.usage_summary(&ab, from, to).await.unwrap().input_tokens,
        100
    );
    // Inverted and future ranges are empty rather than errors.
    assert_eq!(
        s.usage_summary(&a, to, from).await.unwrap(),
        UsageSummary::default()
    );
    assert_eq!(
        s.usage_summary(&a, now + Duration::days(2), now + Duration::days(3))
            .await
            .unwrap(),
        UsageSummary::default()
    );
}

#[tokio::test]
async fn record_with_zero_tokens_still_counts_as_a_call() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    s.record_usage(&rec(&a, None, 0)).await.unwrap();
    let now = Utc::now();
    let sum = s
        .usage_summary(&a, now - Duration::days(1), now + Duration::days(1))
        .await
        .unwrap();
    assert_eq!(sum.calls, 1);
    assert_eq!(sum.cost_micros, 0);
}

#[test]
fn usage_record_debug_has_no_content() {
    let r = rec(&id("a"), None, 3);
    let dbg = format!("{r:?}");
    assert!(dbg.contains("claude-test"));
    for forbidden in ["prompt", "text", "content", "reply"] {
        assert!(!dbg.to_lowercase().contains(forbidden), "{dbg}");
    }
}

// --------------------------------------------------------------- cost

fn only(f: impl FnOnce(&mut TokenCounts, &mut UnitPrices)) -> u64 {
    let mut t = TokenCounts::default();
    let mut p = UnitPrices::default();
    f(&mut t, &mut p);
    cost_micros(t, p)
}

#[test]
fn each_token_kind_uses_its_own_price() {
    assert_eq!(
        only(|t, p| {
            t.input_tokens = 1_000_000;
            p.input_per_mtok_micros = 3
        }),
        3
    );
    assert_eq!(
        only(|t, p| {
            t.output_tokens = 1_000_000;
            p.output_per_mtok_micros = 5
        }),
        5
    );
    assert_eq!(
        only(|t, p| {
            t.cache_creation_tokens = 1_000_000;
            p.cache_write_per_mtok_micros = 7
        }),
        7
    );
    assert_eq!(
        only(|t, p| {
            t.cache_read_tokens = 1_000_000;
            p.cache_read_per_mtok_micros = 11
        }),
        11
    );
    // Tokens of one kind are never priced with another kind's price.
    assert_eq!(
        only(|t, p| {
            t.input_tokens = 1_000_000;
            p.output_per_mtok_micros = 99
        }),
        0
    );
    assert_eq!(
        only(|t, p| {
            t.cache_read_tokens = 1_000_000;
            p.input_per_mtok_micros = 99
        }),
        0
    );
}

#[test]
fn half_up_rounding_at_single_token_granularity() {
    assert_eq!(
        only(|t, p| {
            t.input_tokens = 1;
            p.input_per_mtok_micros = 499_999
        }),
        0
    );
    assert_eq!(
        only(|t, p| {
            t.input_tokens = 1;
            p.input_per_mtok_micros = 500_000
        }),
        1
    );
    assert_eq!(
        only(|t, p| {
            t.input_tokens = 1;
            p.input_per_mtok_micros = 1_499_999
        }),
        1
    );
    assert_eq!(
        only(|t, p| {
            t.input_tokens = 1;
            p.input_per_mtok_micros = 1_500_000
        }),
        2
    );
    // Cache read at 0.2 USD/MTok: 2500 tokens = exactly 500 micros.
    assert_eq!(
        only(|t, p| {
            t.cache_read_tokens = 2500;
            p.cache_read_per_mtok_micros = 200_000
        }),
        500
    );
    // 3 cache-read tokens at 0.2 USD/MTok = 0.6 micros -> 1.
    assert_eq!(
        only(|t, p| {
            t.cache_read_tokens = 3;
            p.cache_read_per_mtok_micros = 200_000
        }),
        1
    );
}

#[test]
fn realistic_large_bill_is_exact() {
    let t = TokenCounts {
        input_tokens: 3_000_000_000,
        output_tokens: 1_000_000_000,
        cache_creation_tokens: 2_000_000_000,
        cache_read_tokens: 50_000_000_000,
    };
    let p = UnitPrices {
        input_per_mtok_micros: 15_000_000,
        output_per_mtok_micros: 75_000_000,
        cache_write_per_mtok_micros: 18_750_000,
        cache_read_per_mtok_micros: 1_500_000,
    };
    // 45_000 + 75_000 + 37_500 + 75_000 USD
    assert_eq!(cost_micros(t, p), 232_500_000_000);
}
