//! Tasks 4.1–4.3: conversation/message/usage tables, agent isolation, content
//! round trip, rebinding at the store level and usage summaries.

mod common;
use common::{Legacy, key_of};

use std::path::Path;

use agents_core::{AgentId, RunId};
use agents_store::{
    ConversationId, MessageRole, StoreError, UsageRecord, UsageSummary,
    usage::{TokenCounts, UnitPrices, cost_micros},
};
use chrono::{Duration, TimeZone, Utc};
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

// ---------------------------------------------------------------- 4.1 schema

#[tokio::test]
async fn model_usage_has_no_content_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cols.db");
    let _store = Legacy::open(&path).await.unwrap();
    let pool = raw(&path).await;
    let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('model_usage')")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        cols,
        [
            "id",
            "created_at",
            "tenant_id",
            "agent_key",
            "conversation_id",
            "run_id",
            "provider",
            "model",
            "input_tokens",
            "output_tokens",
            "cache_creation_tokens",
            "cache_read_tokens",
            "cost_micros",
            "agent_slug",
            "credential_source",
            "priced",
            "call_kind",
            // image-generation D7: token counts only, no content.
            "image_input_tokens",
            "image_output_tokens",
            "billing_account_id",
        ]
    );
}

// ------------------------------------------------------- 4.2 conversations

#[tokio::test]
async fn one_active_conversation_per_key() {
    let store = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let c = store.create_conversation(&a, "discord", "t").await.unwrap();
    assert!(c.superseded_at.is_none());
    assert!(matches!(
        store.create_conversation(&a, "discord", "t").await,
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(
        store
            .get_or_create_conversation(&a, "discord", "t")
            .await
            .unwrap(),
        c
    );
    assert_eq!(
        store.active_conversation(&a, "discord", "t").await.unwrap(),
        Some(c.clone())
    );
    // Different key, kind, or agent are independent.
    let other_key = store.create_conversation(&a, "discord", "u").await.unwrap();
    let other_kind = store.create_conversation(&a, "slack", "t").await.unwrap();
    let other_agent = store
        .create_conversation(&id("b"), "discord", "t")
        .await
        .unwrap();
    for x in [&other_key, &other_kind, &other_agent] {
        assert_ne!(x.id, c.id);
    }
}

#[tokio::test]
async fn messages_append_in_seq_order() {
    let store = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let c = store
        .get_or_create_conversation(&a, "discord", "t")
        .await
        .unwrap();
    let m1 = json!([{"type": "text", "text": "hi"}]);
    let m2 =
        json!([{"type": "tool_use", "id": "tu_1", "name": "bash", "input": {"command": "ls"}}]);
    let m3 = json!([{"type": "tool_result", "tool_use_id": "tu_1", "content": "a.txt"}]);
    assert_eq!(
        store
            .append_message(&a, c.id, MessageRole::User, &m1)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .append_message(&a, c.id, MessageRole::Assistant, &m2)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        store
            .append_message(&a, c.id, MessageRole::User, &m3)
            .await
            .unwrap(),
        3
    );
    let h = store.conversation_messages(&a, c.id).await.unwrap();
    let got: Vec<_> = h
        .iter()
        .map(|m| (m.seq, m.role, m.content.clone()))
        .collect();
    assert_eq!(
        got,
        [
            (1, MessageRole::User, m1),
            (2, MessageRole::Assistant, m2),
            (3, MessageRole::User, m3),
        ]
    );
}

#[tokio::test]
async fn content_round_trip_is_exact() {
    let store = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let c = store
        .get_or_create_conversation(&a, "discord", "t")
        .await
        .unwrap();
    let large = "長文字 0123456789 ".repeat(50_000);
    let contents: Vec<Value> = vec![
        json!("plain string content"),
        json!([{"type": "text", "text": "中文、日本語、한국어、emoji \u{1F680}\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}, \"quotes\", \\ backslash, \n newline, \u{0000} nul"}]),
        json!([{"type": "text", "text": large}]),
        json!([
            {
                "type": "thinking",
                "thinking": "",
                "signature": "EqQBCgIYAhIM1gbcDa9GJwZA2b3hGgxBdjrkzLoky3dl1pkiMOYds8m2HNSfMSpPRJyXrwzMxyNsqIY4bIKAVOYFvdRs+8KlMaGBiSxNSQdyBXWVqyuJ3RRqn6kTmEbmTfFb5sDo9u1yCg=="
            },
            {"type": "redacted_thinking", "data": "opaque-blob=="},
            {"type": "text", "text": "answer", "citations": null},
            {"type": "tool_use", "id": "toolu_01", "name": "drive_read",
             "input": {"nested": {"deep": {"list": [1, -2, 3.25, 1e300, true, false, null, {"k": []}]}},
                       "u64": 18446744073709551615u64, "i64": -9223372036854775808i64}},
            {"type": "future_block", "unknown_field": {"x": [{}, [], ""]}}
        ]),
    ];
    for (i, content) in contents.iter().enumerate() {
        let role = if i % 2 == 0 {
            MessageRole::User
        } else {
            MessageRole::Assistant
        };
        store.append_message(&a, c.id, role, content).await.unwrap();
    }
    let history = store.conversation_messages(&a, c.id).await.unwrap();
    assert_eq!(history.len(), contents.len());
    for (stored, original) in history.iter().zip(&contents) {
        assert_eq!(&stored.content, original);
        // Byte-identical when serialized again (what is sent to the model).
        assert_eq!(
            serde_json::to_string(&stored.content).unwrap(),
            serde_json::to_string(original).unwrap()
        );
    }
}

#[tokio::test]
async fn agent_isolation_for_conversations() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = (id("a"), id("b"));
    let ca = store
        .get_or_create_conversation(&a, "discord", "t")
        .await
        .unwrap();
    store
        .append_message(&a, ca.id, MessageRole::User, &json!("secret of a"))
        .await
        .unwrap();

    // B sees no active conversation of A under the same key, and reading A's
    // conversation id yields nothing.
    assert!(
        store
            .active_conversation(&b, "discord", "t")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .conversation_messages(&b, ca.id)
            .await
            .unwrap()
            .is_empty()
    );

    // B cannot append to A's conversation.
    let err = store
        .append_message(&b, ca.id, MessageRole::User, &json!("from b"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");

    // B cannot supersede A's conversation.
    assert!(!store.supersede_conversation(&b, ca.id).await.unwrap());
    assert_eq!(
        store.active_conversation(&a, "discord", "t").await.unwrap(),
        Some(ca.clone())
    );

    // A's history is untouched.
    let h = store.conversation_messages(&a, ca.id).await.unwrap();
    assert_eq!(h.len(), 1);
    assert_eq!(h[0].content, json!("secret of a"));

    // B's own conversation under the same key is separate.
    let cb = store
        .get_or_create_conversation(&b, "discord", "t")
        .await
        .unwrap();
    assert_ne!(cb.id, ca.id);
    assert!(
        store
            .conversation_messages(&b, cb.id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn unknown_conversation_is_rejected() {
    let store = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let ghost = ConversationId(Uuid::new_v4());
    assert!(matches!(
        store
            .append_message(&a, ghost, MessageRole::User, &json!("x"))
            .await,
        Err(StoreError::NotFound(_))
    ));
    assert!(!store.supersede_conversation(&a, ghost).await.unwrap());
    assert!(
        store
            .conversation_messages(&a, ghost)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn rebinding_supersedes_and_starts_empty_history() {
    let store = Legacy::open_in_memory().await.unwrap();
    let a = id("a");
    let old = store
        .get_or_create_conversation(&a, "discord", "chan")
        .await
        .unwrap();
    store
        .append_message(&a, old.id, MessageRole::User, &json!("before rebind"))
        .await
        .unwrap();

    assert!(store.supersede_conversation(&a, old.id).await.unwrap());
    // Superseding twice is a no-op.
    assert!(!store.supersede_conversation(&a, old.id).await.unwrap());
    assert!(
        store
            .active_conversation(&a, "discord", "chan")
            .await
            .unwrap()
            .is_none()
    );
    // The superseded conversation no longer accepts messages.
    assert!(matches!(
        store
            .append_message(&a, old.id, MessageRole::User, &json!("late"))
            .await,
        Err(StoreError::NotFound(_))
    ));

    let new = store
        .get_or_create_conversation(&a, "discord", "chan")
        .await
        .unwrap();
    assert_ne!(new.id, old.id);
    assert!(new.superseded_at.is_none());
    assert!(
        store
            .conversation_messages(&a, new.id)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .append_message(&a, new.id, MessageRole::User, &json!("after"))
            .await
            .unwrap(),
        1
    );

    // Old history is kept (not deleted), only no longer active.
    let kept = store.conversation_messages(&a, old.id).await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].content, json!("before rebind"));

    // create_conversation also works once the old one is superseded.
    assert!(store.supersede_conversation(&a, new.id).await.unwrap());
    let third = store
        .create_conversation(&a, "discord", "chan")
        .await
        .unwrap();
    assert!(
        store
            .conversation_messages(&a, third.id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn history_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.db");
    let a = id("a");
    let c = {
        let store = Legacy::open(&path).await.unwrap();
        let c = store
            .get_or_create_conversation(&a, "discord", "t")
            .await
            .unwrap();
        store
            .append_message(&a, c.id, MessageRole::User, &json!("persisted"))
            .await
            .unwrap();
        c
    };
    let store = Legacy::open(&path).await.unwrap();
    assert_eq!(
        store
            .get_or_create_conversation(&a, "discord", "t")
            .await
            .unwrap()
            .id,
        c.id
    );
    assert_eq!(
        store.conversation_messages(&a, c.id).await.unwrap()[0].content,
        json!("persisted")
    );
}

// ---------------------------------------------------------------- 4.3 usage

fn record(agent: &AgentId, conv: Option<ConversationId>, run: RunId, n: u64) -> UsageRecord {
    UsageRecord {
        agent_key: key_of(agent),
        conversation_id: conv,
        run_id: run,
        provider: "anthropic".into(),
        model: "claude-opus-5-5".into(),
        input_tokens: 1000 * n,
        output_tokens: 500 * n,
        cache_creation_tokens: 10 * n,
        cache_read_tokens: 20 * n,
        cost_micros: 14_000 * n,
    }
}

#[tokio::test]
async fn usage_summary_sums_only_the_given_agent() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = (id("a"), id("b"));
    let ca = store
        .get_or_create_conversation(&a, "discord", "t")
        .await
        .unwrap();
    let run = RunId::new();
    // Three calls in one run (two tool rounds + final answer), plus one
    // outside any conversation.
    for n in [1, 2, 3] {
        store
            .record_usage(&record(&a, Some(ca.id), run, n))
            .await
            .unwrap();
    }
    store
        .record_usage(&record(&a, None, RunId::new(), 1))
        .await
        .unwrap();
    store
        .record_usage(&record(&b, None, RunId::new(), 100))
        .await
        .unwrap();

    let from = Utc::now() - Duration::hours(1);
    let to = Utc::now() + Duration::hours(1);
    assert_eq!(
        store.usage_summary(&a, from, to).await.unwrap(),
        UsageSummary {
            calls: 4,
            input_tokens: 7000,
            output_tokens: 3500,
            cache_creation_tokens: 70,
            cache_read_tokens: 140,
            cost_micros: 98_000,
        }
    );
    assert_eq!(store.usage_summary(&b, from, to).await.unwrap().calls, 1);
    assert_eq!(
        store.usage_summary(&id("nobody"), from, to).await.unwrap(),
        UsageSummary::default()
    );
}

#[tokio::test]
async fn usage_summary_respects_time_range() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("u.db");
    let store = Legacy::open(&path).await.unwrap();
    let a = id("a");
    for n in [1, 2, 3] {
        store
            .record_usage(&record(&a, None, RunId::new(), n))
            .await
            .unwrap();
    }
    // Move rows to fixed instants through a raw connection, encoded the way
    // the store encodes timestamps: n=1 → mid October, n=2 → exactly 1 Nov
    // 00:00:00, n=3 → mid November.
    let pool = raw(&path).await;
    let oct = Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap();
    let nov = Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
    let dec = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
    for (cost, at) in [
        (
            14_000,
            Utc.with_ymd_and_hms(2026, 10, 15, 12, 0, 0).unwrap(),
        ),
        (28_000, nov),
        (
            42_000,
            Utc.with_ymd_and_hms(2026, 11, 20, 8, 30, 0).unwrap(),
        ),
    ] {
        sqlx::query("UPDATE model_usage SET created_at = ? WHERE cost_micros = ?")
            .bind(at)
            .bind(cost)
            .execute(&pool)
            .await
            .unwrap();
    }
    // [from, to): the row at exactly `nov` belongs to November, not October.
    let october = store.usage_summary(&a, oct, nov).await.unwrap();
    assert_eq!((october.calls, october.cost_micros), (1, 14_000));
    let since_nov = store.usage_summary(&a, nov, dec).await.unwrap();
    assert_eq!((since_nov.calls, since_nov.cost_micros), (2, 70_000));
}

#[tokio::test]
async fn usage_rows_hold_only_metering_fields() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.db");
    let store = Legacy::open(&path).await.unwrap();
    let a = id("a");
    let c = store
        .get_or_create_conversation(&a, "discord", "t")
        .await
        .unwrap();
    let secret_text = "the user's private prompt text";
    store
        .append_message(&a, c.id, MessageRole::User, &json!(secret_text))
        .await
        .unwrap();
    let run = RunId::new();
    store
        .record_usage(&record(&a, Some(c.id), run, 1))
        .await
        .unwrap();

    let pool = raw(&path).await;
    let row: (String, Option<String>, String, String, String) = sqlx::query_as(
        "SELECT agent_key, conversation_id, run_id, provider, model FROM model_usage",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            key_of(&a).to_string(),
            Some(c.id.to_string()),
            run.to_string(),
            "anthropic".into(),
            "claude-opus-5-5".into()
        )
    );
    let dump: String = sqlx::query_scalar(
        "SELECT group_concat(quote(created_at) || quote(tenant_id) || quote(agent_key) || quote(conversation_id) || \
         quote(run_id) || quote(provider) || quote(model)) FROM model_usage",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!dump.contains(secret_text));
}

#[tokio::test]
async fn record_usage_rejects_values_beyond_sqlite_integer() {
    let store = Legacy::open_in_memory().await.unwrap();
    let mut r = record(&id("a"), None, RunId::new(), 1);
    r.cost_micros = u64::MAX;
    assert!(matches!(
        store.record_usage(&r).await,
        Err(StoreError::InvalidArgument(_))
    ));
}

#[test]
fn cost_examples() {
    let prices = UnitPrices {
        input_per_mtok_micros: 4_000_000,
        output_per_mtok_micros: 20_000_000,
        cache_write_per_mtok_micros: 5_000_000,
        cache_read_per_mtok_micros: 200_000,
    };
    let t = |i, o, cw, cr| TokenCounts {
        input_tokens: i,
        output_tokens: o,
        cache_creation_tokens: cw,
        cache_read_tokens: cr,
    };
    // Spec: 1,000 input @ 4 USD/MTok + 500 output @ 20 USD/MTok = 0.014 USD.
    assert_eq!(cost_micros(t(1000, 500, 0, 0), prices), 14_000);
    // With cache: + 4,000 cache writes @ 5 USD (20,000) + 100,000 reads @ 0.2 USD (20,000).
    assert_eq!(cost_micros(t(1000, 500, 4000, 100_000), prices), 54_000);
    // Rounding half up: 1 input token = 4 micros exactly; 1 cache read = 0.2 → 0;
    // 3 cache reads = 0.6 → 1; 5 cache reads = 1.0; 1 output + 1 read = 20.2 → 20.
    assert_eq!(cost_micros(t(1, 0, 0, 0), prices), 4);
    assert_eq!(cost_micros(t(0, 0, 0, 1), prices), 0);
    assert_eq!(cost_micros(t(0, 0, 0, 3), prices), 1);
    assert_eq!(cost_micros(t(0, 0, 0, 5), prices), 1);
    assert_eq!(cost_micros(t(0, 1, 0, 1), prices), 20);
    // Exactly half rounds up: 1 token @ 0.5 micros → 1, 3 tokens = 1.5 → 2.
    let half = UnitPrices {
        cache_read_per_mtok_micros: 500_000,
        ..UnitPrices::default()
    };
    assert_eq!(cost_micros(t(0, 0, 0, 1), half), 1);
    assert_eq!(cost_micros(t(0, 0, 0, 3), half), 2); // 1.5 → 2
}

// ---------------------------------------------------------------- move

#[tokio::test]
async fn move_conversation_rekeys_only_the_owners_active_conversation() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = (id("agent-a"), id("agent-b"));
    let conv = store
        .create_conversation(&a, "discord", "schedule:1")
        .await
        .unwrap();
    store
        .append_message(&a, conv.id, MessageRole::User, &json!("hi"))
        .await
        .unwrap();
    // Another agent cannot move it.
    assert!(
        !store
            .move_conversation(&b, conv.id, "thread-1")
            .await
            .unwrap()
    );
    assert!(
        store
            .move_conversation(&a, conv.id, "thread-1")
            .await
            .unwrap()
    );
    let moved = store
        .active_conversation(&a, "discord", "thread-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.id, conv.id);
    assert!(
        store
            .active_conversation(&a, "discord", "schedule:1")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .conversation_messages(&a, conv.id)
            .await
            .unwrap()
            .len(),
        1
    );

    // Moving onto a key that already has an active conversation conflicts.
    let other = store
        .create_conversation(&a, "discord", "thread-2")
        .await
        .unwrap();
    assert!(matches!(
        store.move_conversation(&a, other.id, "thread-1").await,
        Err(StoreError::Conflict(_))
    ));
    // A superseded conversation is not moved.
    store.supersede_conversation(&a, other.id).await.unwrap();
    assert!(
        !store
            .move_conversation(&a, other.id, "thread-9")
            .await
            .unwrap()
    );
}
