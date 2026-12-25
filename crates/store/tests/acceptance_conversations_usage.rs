//! Black-box acceptance tests for agent-tool-loop tasks 4.1–4.3 (store track):
//! conversations, append-only messages, model usage metering and cost.

mod common;
use common::{Legacy, key_of};

use std::path::Path;

use agents_core::{AgentId, RunId};
use agents_store::{
    ConversationId, MessageRole, UsageRecord, UsageSummary,
    usage::{TokenCounts, UnitPrices, cost_micros},
};
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};
use uuid::Uuid;

fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

async fn raw(path: &Path) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

// ------------------------------------------------------------ 4.1 migration

#[tokio::test]
async fn partial_unique_index_allows_many_superseded_but_one_active() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("idx.db");
    let store = Legacy::open(&path).await.unwrap();
    let agent = store.agent(&id("a")).await;
    let (tenant, akey) = (agent.tenant_id().to_string(), agent.key().to_string());
    drop(store);
    let pool = raw(&path).await;
    let insert = |superseded: Option<&'static str>| {
        let pool = pool.clone();
        let (tenant, akey) = (tenant.clone(), akey.clone());
        async move {
            sqlx::query(
                "INSERT INTO conversations
                    (id, tenant_id, agent_key, channel_kind, conversation_key, created_at, superseded_at)
                 VALUES (?, ?, ?, 'discord', 'k', '2026-01-01T00:00:00Z', ?)",
            )
            .bind(Uuid::new_v4().hyphenated().to_string())
            .bind(tenant)
            .bind(akey)
            .bind(superseded)
            .execute(&pool)
            .await
        }
    };
    insert(Some("2026-01-02T00:00:00Z")).await.unwrap();
    insert(Some("2026-01-03T00:00:00Z")).await.unwrap();
    insert(None).await.unwrap();
    assert!(
        insert(None).await.is_err(),
        "second active conversation must violate the unique index"
    );
}

// ---------------------------------------------------------- 4.2 conversations

#[tokio::test]
async fn conversation_identity_is_agent_channel_and_key() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let b = id("b");
    let c1 = s
        .get_or_create_conversation(&a, "discord", "k")
        .await
        .unwrap();
    let c1_again = s
        .get_or_create_conversation(&a, "discord", "k")
        .await
        .unwrap();
    assert_eq!(c1.id, c1_again.id);
    assert!(c1.superseded_at.is_none());
    assert_eq!(c1.agent_key, key_of(&a));
    assert_eq!(c1.channel_kind, "discord");
    assert_eq!(c1.conversation_key, "k");

    let other_kind = s
        .get_or_create_conversation(&a, "slack", "k")
        .await
        .unwrap();
    let other_key = s
        .get_or_create_conversation(&a, "discord", "k2")
        .await
        .unwrap();
    let other_agent = s
        .get_or_create_conversation(&b, "discord", "k")
        .await
        .unwrap();
    let ids = [c1.id, other_kind.id, other_key.id, other_agent.id];
    for i in 0..ids.len() {
        for j in (i + 1)..ids.len() {
            assert_ne!(ids[i], ids[j]);
        }
    }
}

#[tokio::test]
async fn create_fails_while_active_and_succeeds_after_supersede() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    assert!(
        s.active_conversation(&a, "discord", "k")
            .await
            .unwrap()
            .is_none()
    );
    let c = s.create_conversation(&a, "discord", "k").await.unwrap();
    assert!(s.create_conversation(&a, "discord", "k").await.is_err());
    // The failed create must not have disturbed the active one.
    assert_eq!(
        s.active_conversation(&a, "discord", "k")
            .await
            .unwrap()
            .map(|x| x.id),
        Some(c.id)
    );
    s.supersede_conversation(&a, c.id).await.unwrap();
    assert!(
        s.active_conversation(&a, "discord", "k")
            .await
            .unwrap()
            .is_none()
    );
    let c2 = s.create_conversation(&a, "discord", "k").await.unwrap();
    assert_ne!(c.id, c2.id);
    // Superseding twice is harmless.
    let _ = s.supersede_conversation(&a, c.id).await;
    assert_eq!(
        s.active_conversation(&a, "discord", "k")
            .await
            .unwrap()
            .map(|x| x.id),
        Some(c2.id)
    );
}

#[tokio::test]
async fn seq_starts_at_one_and_is_per_conversation() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let c1 = s.create_conversation(&a, "discord", "k1").await.unwrap();
    let c2 = s.create_conversation(&a, "discord", "k2").await.unwrap();
    let u = MessageRole::User;
    assert_eq!(
        s.append_message(&a, c1.id, u, &json!("x")).await.unwrap(),
        1
    );
    assert_eq!(
        s.append_message(&a, c2.id, u, &json!("y")).await.unwrap(),
        1
    );
    assert_eq!(
        s.append_message(&a, c1.id, MessageRole::Assistant, &json!("z"))
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        s.append_message(&a, c1.id, u, &json!("w")).await.unwrap(),
        3
    );
    let h = s.conversation_messages(&a, c1.id).await.unwrap();
    assert_eq!(h.iter().map(|m| m.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert_eq!(
        h.iter().map(|m| m.role).collect::<Vec<_>>(),
        vec![MessageRole::User, MessageRole::Assistant, MessageRole::User]
    );
    assert_eq!(
        h.iter().map(|m| m.content.clone()).collect::<Vec<_>>(),
        vec![json!("x"), json!("z"), json!("w")]
    );
    assert_eq!(s.conversation_messages(&a, c2.id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn concurrent_appends_get_unique_consecutive_seqs() {
    let dir = tempfile::tempdir().unwrap();
    let s = Legacy::open(dir.path().join("c.db")).await.unwrap();
    let a = id("a");
    let c = s.create_conversation(&a, "discord", "k").await.unwrap();
    let mut handles = Vec::new();
    for i in 0..20 {
        let s = s.clone();
        let a = a.clone();
        handles.push(tokio::spawn(async move {
            s.append_message(&a, c.id, MessageRole::User, &json!({ "n": i }))
                .await
        }));
    }
    let mut seqs = Vec::new();
    for h in handles {
        seqs.push(h.await.unwrap().expect("concurrent append must succeed"));
    }
    seqs.sort();
    assert_eq!(seqs, (1..=20).collect::<Vec<u32>>());
    let h = s.conversation_messages(&a, c.id).await.unwrap();
    assert_eq!(h.len(), 20);
    let mut ns: Vec<i64> = h.iter().map(|m| m.content["n"].as_i64().unwrap()).collect();
    ns.sort();
    assert_eq!(ns, (0..20).collect::<Vec<i64>>());
}

#[tokio::test]
async fn append_to_unknown_conversation_fails() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let ghost = ConversationId(Uuid::new_v4());
    assert!(
        s.append_message(&a, ghost, MessageRole::User, &json!("hi"))
            .await
            .is_err()
    );
    assert!(
        s.conversation_messages(&a, ghost)
            .await
            .unwrap_or_default()
            .is_empty()
    );
}

fn tricky_contents() -> Vec<Value> {
    let big = "長文 long text ".repeat(100_000); // ~1.7 MB
    vec![
        json!("plain string content"),
        json!([]),
        json!([{"type": "text", "text": "中文、日本語、한국어、emoji 😀👨‍👩‍👧, combining é, RTL עברית"}]),
        json!([{"type": "text", "text": "control \u{0000} \u{0001} \t\n\r \" \\ / \u{2028}"}]),
        json!([{
            "type": "thinking",
            "thinking": "Let me reason step by step…",
            "signature": "EqQBCkgIARABGAIiQL+/sig/with+base64==",
        }, {
            "type": "redacted_thinking",
            "data": "opaque-encrypted-blob==",
        }, {
            "type": "tool_use",
            "id": "toolu_01",
            "name": "read_file",
            "input": {"path": "/workspace/a.txt", "opts": {"deep": [1, {"x": null}, true]}},
        }]),
        json!([{
            "type": "tool_result",
            "tool_use_id": "toolu_01",
            "is_error": false,
            "content": [{"type": "text", "text": big}],
        }]),
        json!({
            "numbers": [0, -1, 1.5, -2.25e-10, 1e300, u64::MAX, i64::MIN],
            "nested": {"a": {"b": {"c": {"d": {"e": [[[[]]]]}}}}},
            "empty": {},
            "unknown_future_field": {"z": 1, "a": 2},
        }),
    ]
}

#[tokio::test]
async fn content_round_trips_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rt.db");
    let a = id("a");
    let contents = tricky_contents();
    let cid;
    {
        let s = Legacy::open(&path).await.unwrap();
        let c = s.create_conversation(&a, "discord", "k").await.unwrap();
        cid = c.id;
        for (i, v) in contents.iter().enumerate() {
            let role = if i % 2 == 0 {
                MessageRole::User
            } else {
                MessageRole::Assistant
            };
            s.append_message(&a, c.id, role, v).await.unwrap();
        }
        let h = s.conversation_messages(&a, c.id).await.unwrap();
        assert_eq!(h.len(), contents.len());
        for (m, v) in h.iter().zip(&contents) {
            assert_eq!(&m.content, v, "seq {} differs", m.seq);
        }
    }
    // Byte-exact storage and survival across restart.
    let pool = raw(&path).await;
    let stored: Vec<String> = sqlx::query_scalar("SELECT content_json FROM messages ORDER BY seq")
        .fetch_all(&pool)
        .await
        .unwrap();
    for (raw_json, v) in stored.iter().zip(&contents) {
        assert_eq!(raw_json, &serde_json::to_string(v).unwrap());
    }
    pool.close().await;
    let s = Legacy::open(&path).await.unwrap();
    let h = s.conversation_messages(&a, cid).await.unwrap();
    let back: Vec<Value> = h.into_iter().map(|m| m.content).collect();
    assert_eq!(back, contents);
    // Re-serializing what we read gives the same bytes (thinking signature intact).
    assert_eq!(
        serde_json::to_string(&back[4]).unwrap(),
        serde_json::to_string(&contents[4]).unwrap()
    );
}

#[tokio::test]
async fn agent_b_cannot_touch_agent_a_conversation() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("agent-a");
    let b = id("agent-b");
    let ca = s
        .create_conversation(&a, "discord", "thread")
        .await
        .unwrap();
    let secret = json!([{"type": "text", "text": "A-private-content"}]);
    s.append_message(&a, ca.id, MessageRole::User, &secret)
        .await
        .unwrap();

    // Lookup by the same key does not reveal A's conversation.
    assert!(
        s.active_conversation(&b, "discord", "thread")
            .await
            .unwrap()
            .is_none()
    );
    // Reading by id leaks nothing.
    let leaked = s.conversation_messages(&b, ca.id).await.unwrap_or_default();
    assert!(leaked.is_empty(), "B read A's history: {leaked:?}");
    // Appending is rejected and A's history is unchanged.
    let err = s
        .append_message(&b, ca.id, MessageRole::User, &json!("from B"))
        .await;
    assert!(err.is_err(), "B appended to A's conversation");
    let err_text = format!("{}", err.unwrap_err());
    assert!(
        !err_text.contains("from B"),
        "error echoes content: {err_text}"
    );
    // Superseding is rejected / a no-op.
    let r = s.supersede_conversation(&b, ca.id).await;
    assert!(!matches!(r, Ok(true)), "B superseded A's conversation");
    let still = s
        .active_conversation(&a, "discord", "thread")
        .await
        .unwrap()
        .expect("A's conversation must still be active");
    assert_eq!(still.id, ca.id);
    let h = s.conversation_messages(&a, ca.id).await.unwrap();
    assert_eq!(h.len(), 1);
    assert_eq!(h[0].content, secret);

    // B's own conversation on the same key is independent and empty.
    let cb = s
        .get_or_create_conversation(&b, "discord", "thread")
        .await
        .unwrap();
    assert_ne!(cb.id, ca.id);
    assert!(s.conversation_messages(&b, cb.id).await.unwrap().is_empty());
    assert_eq!(
        s.append_message(&b, cb.id, MessageRole::User, &json!("b1"))
            .await
            .unwrap(),
        1
    );
    // A still sees only its own message.
    assert_eq!(s.conversation_messages(&a, ca.id).await.unwrap().len(), 1);
    assert!(
        s.conversation_messages(&a, cb.id)
            .await
            .unwrap_or_default()
            .is_empty()
    );
}

#[tokio::test]
async fn rebinding_and_context_loss_start_with_empty_history() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let b = id("b");
    let old = s
        .get_or_create_conversation(&a, "discord", "t")
        .await
        .unwrap();
    for i in 0..3 {
        s.append_message(&a, old.id, MessageRole::User, &json!(format!("m{i}")))
            .await
            .unwrap();
    }

    // Rebind to another agent: B starts empty for the same thread.
    let cb = s
        .get_or_create_conversation(&b, "discord", "t")
        .await
        .unwrap();
    assert!(s.conversation_messages(&b, cb.id).await.unwrap().is_empty());

    // Context lost for A: supersede, then a new conversation for the same key.
    assert!(matches!(
        s.supersede_conversation(&a, old.id).await,
        Ok(true)
    ));
    let fresh = s
        .get_or_create_conversation(&a, "discord", "t")
        .await
        .unwrap();
    assert_ne!(fresh.id, old.id);
    assert!(fresh.superseded_at.is_none());
    assert!(
        s.conversation_messages(&a, fresh.id)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        s.append_message(&a, fresh.id, MessageRole::User, &json!("new"))
            .await
            .unwrap(),
        1
    );
    // The superseded history is kept (never deleted).
    let kept = s.conversation_messages(&a, old.id).await.unwrap();
    assert_eq!(kept.len(), 3);
}

#[tokio::test]
async fn messages_are_never_updated_or_deleted_by_store_operations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ao.db");
    let s = Legacy::open(&path).await.unwrap();
    let a = id("a");
    let c = s.create_conversation(&a, "discord", "k").await.unwrap();
    s.append_message(&a, c.id, MessageRole::User, &json!("first"))
        .await
        .unwrap();
    s.supersede_conversation(&a, c.id).await.unwrap();
    let c2 = s.create_conversation(&a, "discord", "k").await.unwrap();
    s.append_message(&a, c2.id, MessageRole::User, &json!("second"))
        .await
        .unwrap();
    let pool = raw(&path).await;
    let rows: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT conversation_id, seq, content_json FROM messages ORDER BY created_at, seq",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|r| r.2 == "\"first\""));
    assert!(rows.iter().any(|r| r.2 == "\"second\""));
}

// ------------------------------------------------------------- 4.3 usage

fn rec(agent: &AgentId, conv: Option<ConversationId>, run: RunId, n: u64) -> UsageRecord {
    UsageRecord {
        agent_key: key_of(agent),
        conversation_id: conv,
        run_id: run,
        provider: "anthropic".into(),
        model: "claude-test".into(),
        input_tokens: n,
        output_tokens: 2 * n,
        cache_creation_tokens: 3 * n,
        cache_read_tokens: 4 * n,
        cost_micros: 5 * n,
    }
}

fn window() -> (chrono::DateTime<Utc>, chrono::DateTime<Utc>) {
    let now = Utc::now();
    (now - Duration::days(1), now + Duration::days(1))
}

#[tokio::test]
async fn empty_summary_is_zero() {
    let s = Legacy::open_in_memory().await.unwrap();
    let (from, to) = window();
    assert_eq!(
        s.usage_summary(&id("a"), from, to).await.unwrap(),
        UsageSummary::default()
    );
}

#[tokio::test]
async fn summary_sums_only_the_given_agent_and_range() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let b = id("b");
    let ca = s.create_conversation(&a, "discord", "k").await.unwrap();
    let run = RunId::new();
    // Three calls in one run (multi-turn tool loop), one outside a conversation.
    for n in [1, 10, 100] {
        s.record_usage(&rec(&a, Some(ca.id), run, n)).await.unwrap();
    }
    s.record_usage(&rec(&a, None, RunId::new(), 1000))
        .await
        .unwrap();
    s.record_usage(&rec(&b, None, RunId::new(), 7))
        .await
        .unwrap();

    let (from, to) = window();
    let sa = s.usage_summary(&a, from, to).await.unwrap();
    assert_eq!(
        sa,
        UsageSummary {
            calls: 4,
            input_tokens: 1111,
            output_tokens: 2222,
            cache_creation_tokens: 3333,
            cache_read_tokens: 4444,
            cost_micros: 5555,
        }
    );
    let sb = s.usage_summary(&b, from, to).await.unwrap();
    assert_eq!(sb.calls, 1);
    assert_eq!(sb.input_tokens, 7);
    assert_eq!(sb.cost_micros, 35);
    assert_eq!(
        s.usage_summary(&id("c"), from, to).await.unwrap(),
        UsageSummary::default()
    );

    // Ranges entirely in the past or future exclude everything.
    let now = Utc::now();
    let past = s
        .usage_summary(&a, now - Duration::days(30), now - Duration::days(29))
        .await
        .unwrap();
    assert_eq!(past, UsageSummary::default());
    let future = s
        .usage_summary(&a, now + Duration::days(29), now + Duration::days(30))
        .await
        .unwrap();
    assert_eq!(future, UsageSummary::default());
}

#[tokio::test]
async fn usage_rows_carry_attribution_and_no_content() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("u.db");
    let s = Legacy::open(&path).await.unwrap();
    let a = id("a");
    let c = s.create_conversation(&a, "discord", "k").await.unwrap();
    let prompt_text = "SECRET-PROMPT-TEXT sk-ant-api03-XXXX";
    s.append_message(&a, c.id, MessageRole::User, &json!(prompt_text))
        .await
        .unwrap();
    let run = RunId::new();
    s.record_usage(&rec(&a, Some(c.id), run, 3)).await.unwrap();
    s.record_usage(&rec(&a, None, run, 4)).await.unwrap();

    let pool = raw(&path).await;
    let rows: Vec<(String, Option<String>, String, String, String)> = sqlx::query_as(
        "SELECT agent_key, conversation_id, run_id, provider, model FROM model_usage ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, key_of(&a).to_string());
    assert_eq!(rows[0].1.as_deref(), Some(c.id.to_string().as_str()));
    assert_eq!(Uuid::parse_str(&rows[0].2).unwrap(), run.0);
    assert_eq!(rows[0].3, "anthropic");
    assert_eq!(rows[0].4, "claude-test");
    assert_eq!(rows[1].1, None);

    // No column of any usage row contains conversation text.
    let dump: Vec<String> = sqlx::query_scalar(
        "SELECT created_at || '|' || tenant_id || '|' || agent_key || '|' || COALESCE(conversation_id, '') || '|' ||
                run_id || '|' || provider || '|' || model || '|' || input_tokens || '|' ||
                output_tokens || '|' || cache_creation_tokens || '|' || cache_read_tokens ||
                '|' || cost_micros
         FROM model_usage",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    for row in dump {
        assert!(!row.contains("SECRET-PROMPT-TEXT"), "{row}");
        assert!(!row.contains("sk-ant"), "{row}");
    }
}

#[tokio::test]
async fn record_usage_rejects_out_of_range_values_without_partial_write() {
    let s = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let mut r = rec(&a, None, RunId::new(), 1);
    r.cost_micros = u64::MAX;
    assert!(s.record_usage(&r).await.is_err());
    let (from, to) = window();
    assert_eq!(s.usage_summary(&a, from, to).await.unwrap().calls, 0);
}

// -------------------------------------------------------------- cost

fn design_prices() -> UnitPrices {
    // Example price table from design.md.
    UnitPrices {
        input_per_mtok_micros: 4_000_000,
        output_per_mtok_micros: 20_000_000,
        cache_write_per_mtok_micros: 5_000_000,
        cache_read_per_mtok_micros: 200_000,
    }
}

fn t(i: u64, o: u64, cw: u64, cr: u64) -> TokenCounts {
    TokenCounts {
        input_tokens: i,
        output_tokens: o,
        cache_creation_tokens: cw,
        cache_read_tokens: cr,
    }
}

#[test]
fn cost_spec_example_is_0_014_usd() {
    assert_eq!(cost_micros(t(1000, 500, 0, 0), design_prices()), 14_000);
}

#[test]
fn cost_includes_cache_write_and_read() {
    // cache write: 1_000_000 * 5 USD/MTok = 5 USD; cache read 1_000_000 * 0.2 = 0.2 USD
    assert_eq!(
        cost_micros(t(0, 0, 1_000_000, 0), design_prices()),
        5_000_000
    );
    assert_eq!(cost_micros(t(0, 0, 0, 1_000_000), design_prices()), 200_000);
    // 1000 in (4000) + 500 out (10000) + 2000 cw (10000) + 10000 cr (2000)
    assert_eq!(
        cost_micros(t(1000, 500, 2000, 10_000), design_prices()),
        26_000
    );
    // Each kind uses its own price, not another kind's.
    let only_read = UnitPrices {
        cache_read_per_mtok_micros: 1_000_000,
        ..Default::default()
    };
    assert_eq!(cost_micros(t(5, 5, 5, 3_000_000), only_read), 3_000_000);
}

#[test]
fn cost_rounds_half_up_to_nearest_micro() {
    let p = UnitPrices {
        input_per_mtok_micros: 3,
        ..Default::default()
    };
    // 1 token * 3 micro/MTok = 0.000003 micro -> 0
    assert_eq!(cost_micros(t(1, 0, 0, 0), p), 0);
    // 166_666 * 3 = 499_998 -> 0.499998 -> 0
    assert_eq!(cost_micros(t(166_666, 0, 0, 0), p), 0);
    // 166_667 * 3 = 500_001 -> 1
    assert_eq!(cost_micros(t(166_667, 0, 0, 0), p), 1);
    let one = UnitPrices {
        input_per_mtok_micros: 1,
        ..Default::default()
    };
    assert_eq!(cost_micros(t(500_000, 0, 0, 0), one), 1); // exactly .5 rounds up
    assert_eq!(cost_micros(t(2_500_000, 0, 0, 0), one), 3); // half up, not half even
    assert_eq!(cost_micros(t(2_499_999, 0, 0, 0), one), 2);
    // Cache read at 0.2 USD/MTok: 7 tokens = 1.4 micro -> 1; 8 tokens = 1.6 -> 2
    assert_eq!(cost_micros(t(0, 0, 0, 7), design_prices()), 1);
    assert_eq!(cost_micros(t(0, 0, 0, 8), design_prices()), 2);
    assert_eq!(cost_micros(t(0, 0, 0, 0), design_prices()), 0);
}

#[test]
fn cost_large_values_do_not_overflow() {
    // 10^12 tokens at 10^9 micro/MTok = 10^21 / 10^6 = 10^15 micro; the
    // intermediate product exceeds u64.
    let p = UnitPrices {
        input_per_mtok_micros: 1_000_000_000,
        output_per_mtok_micros: 1_000_000_000,
        ..Default::default()
    };
    assert_eq!(
        cost_micros(t(1_000_000_000_000, 1_000_000_000_000, 0, 0), p),
        2_000_000_000_000_000
    );
    let huge = UnitPrices {
        input_per_mtok_micros: u64::MAX,
        ..Default::default()
    };
    assert_eq!(cost_micros(t(1_000_000, 0, 0, 0), huge), u64::MAX);
}

#[test]
fn usage_types_do_not_expose_content_fields() {
    // Debug output of a usage record contains only metering data.
    let r = rec(&id("a"), None, RunId::new(), 1);
    let dbg = format!("{r:?}");
    for word in ["prompt", "content", "text", "api_key", "token:"] {
        assert!(!dbg.to_lowercase().contains(word), "{word} in {dbg}");
    }
}
