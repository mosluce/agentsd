//! Blind acceptance tests for the line-shared-oa foundation layers:
//! webhook security (D1), event parsing, output format (D10) and the HTTP
//! Messaging API client (D5 request shapes, token hygiene).
//!
//! Written from the specs, the design and the public signatures only.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agents_channel_line::WEBHOOK_PATH;
use agents_channel_line::api::{HttpLineApi, LineApi, LineApiError, LineMessage};
use agents_channel_line::events::{
    AttachmentKind, EventKind, LineEvent, MessageContent, Source, parse_events, parse_stored_event,
};
use agents_channel_line::format::{LINE_TEXT_LIMIT, split_for_line, to_plain_text};
use agents_channel_line::testing::{json, sign, webhook_body};
use agents_channel_line::webhook::{SIGNATURE_HEADER, WebhookState, router, verify_signature};
use agents_store::{InboundOutcome, Store};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::StreamExt;
use serde_json::{Value, json as j};
use tower::ServiceExt;

const SECRET: &[u8] = b"test-channel-secret-0123456789ab";

// ---------------------------------------------------------------------------
// Webhook
// ---------------------------------------------------------------------------

async fn webhook() -> (axum::Router, Store) {
    let store = Store::open_in_memory().await.expect("store");
    let state = WebhookState {
        channel_secret: SECRET.to_vec(),
        events: store.inbound_events(),
        wake: None,
    };
    (router(state), store)
}

async fn post(router: &axum::Router, body: &[u8], signature: Option<&str>) -> StatusCode {
    let mut req = Request::builder()
        .method("POST")
        .uri(WEBHOOK_PATH)
        .header("content-type", "application/json");
    if let Some(sig) = signature {
        req = req.header(SIGNATURE_HEADER, sig);
    }
    let req = req.body(Body::from(body.to_vec())).unwrap();
    router.clone().oneshot(req).await.unwrap().status()
}

/// Every event saved to the inbound queue and not taken yet, in claim
/// order (each claimed and finished, as the consumer does).
async fn drain(store: &mut Store) -> Vec<LineEvent> {
    let q = store.inbound_events();
    let mut out = Vec::new();
    while let Some(ev) = q
        .claim_next("test", chrono::TimeDelta::seconds(60), chrono::Utc::now())
        .await
        .expect("claim")
    {
        q.finish(&ev.id, "test", InboundOutcome::Done, chrono::Utc::now())
            .await
            .expect("finish");
        out.push(parse_stored_event(&ev.payload).expect("saved event"));
    }
    out
}

fn ids(events: &[LineEvent]) -> Vec<String> {
    events.iter().map(|e| e.webhook_event_id.clone()).collect()
}

fn group_mention(id: &str) -> Value {
    json::text(
        id,
        json::group_source("Cgroup1", "Uuser1"),
        &format!("m-{id}"),
        &format!("rt-{id}"),
        "@OA hello",
        Some((0, 3)),
    )
}

#[tokio::test]
async fn forged_signature_is_401_and_nothing_queued() {
    let (r, mut rx) = webhook().await;
    let body = webhook_body(&[group_mention("ev1")]);
    // Well-formed base64 of the right length, but not the HMAC.
    let forged = base64_of(&[7u8; 32]);
    assert_eq!(
        post(&r, &body, Some(&forged)).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(
        drain(&mut rx).await.is_empty(),
        "forged webhook queued events"
    );
}

#[tokio::test]
async fn missing_signature_is_401_and_nothing_queued() {
    let (r, mut rx) = webhook().await;
    let body = webhook_body(&[group_mention("ev1")]);
    assert_eq!(post(&r, &body, None).await, StatusCode::UNAUTHORIZED);
    assert!(drain(&mut rx).await.is_empty());
}

#[tokio::test]
async fn body_signed_with_another_secret_is_401() {
    let (r, mut rx) = webhook().await;
    let body = webhook_body(&[group_mention("ev1")]);
    let sig = sign(b"some-other-channel-secret", &body);
    assert_eq!(post(&r, &body, Some(&sig)).await, StatusCode::UNAUTHORIZED);
    assert!(drain(&mut rx).await.is_empty());
}

#[tokio::test]
async fn signature_of_another_body_is_401() {
    let (r, mut rx) = webhook().await;
    let signed = webhook_body(&[group_mention("ev1")]);
    let sent = webhook_body(&[group_mention("ev2")]);
    let sig = sign(SECRET, &signed);
    assert_eq!(post(&r, &sent, Some(&sig)).await, StatusCode::UNAUTHORIZED);
    assert!(drain(&mut rx).await.is_empty());
}

#[tokio::test]
async fn correct_signature_is_200_and_events_queued_in_order() {
    let (r, mut rx) = webhook().await;
    let body = webhook_body(&[
        group_mention("ev1"),
        json::join("ev2", "Cgroup2", "rt-join"),
        json::follow("ev3", "Uowner", "rt-follow"),
    ]);
    let sig = sign(SECRET, &body);
    assert_eq!(post(&r, &body, Some(&sig)).await, StatusCode::OK);
    let got = drain(&mut rx).await;
    assert_eq!(ids(&got), vec!["ev1", "ev2", "ev3"]);
    assert!(matches!(got[0].kind, EventKind::Message { .. }));
    assert!(matches!(got[1].kind, EventKind::Join { .. }));
    assert!(matches!(got[2].kind, EventKind::Follow { .. }));
}

#[tokio::test]
async fn empty_events_body_verification_request_is_200() {
    // LINE's "Verify" button sends a signed body with no events.
    let (r, mut rx) = webhook().await;
    let body = webhook_body(&[]);
    let sig = sign(SECRET, &body);
    assert_eq!(post(&r, &body, Some(&sig)).await, StatusCode::OK);
    assert!(drain(&mut rx).await.is_empty());
}

#[tokio::test]
async fn duplicate_event_id_in_one_body_is_delivered_once() {
    let (r, mut rx) = webhook().await;
    let body = webhook_body(&[
        group_mention("dup"),
        group_mention("dup"),
        group_mention("ev2"),
    ]);
    let sig = sign(SECRET, &body);
    assert_eq!(post(&r, &body, Some(&sig)).await, StatusCode::OK);
    assert_eq!(ids(&drain(&mut rx).await), vec!["dup", "ev2"]);
}

#[tokio::test]
async fn duplicate_event_id_across_requests_is_delivered_once() {
    let (r, mut rx) = webhook().await;
    let first = webhook_body(&[group_mention("dup")]);
    let second = webhook_body(&[group_mention("dup"), group_mention("ev3")]);
    assert_eq!(
        post(&r, &first, Some(&sign(SECRET, &first))).await,
        StatusCode::OK
    );
    assert_eq!(
        post(&r, &second, Some(&sign(SECRET, &second))).await,
        StatusCode::OK
    );
    assert_eq!(ids(&drain(&mut rx).await), vec!["dup", "ev3"]);
}

#[tokio::test]
async fn rejected_request_does_not_mark_event_as_seen() {
    // A forged request must not poison the de-duplication of the real one.
    let (r, mut rx) = webhook().await;
    let body = webhook_body(&[group_mention("ev1")]);
    assert_eq!(
        post(&r, &body, Some(&base64_of(&[1u8; 32]))).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&r, &body, Some(&sign(SECRET, &body))).await,
        StatusCode::OK
    );
    assert_eq!(ids(&drain(&mut rx).await), vec!["ev1"]);
}

#[test]
fn verify_signature_cases() {
    let body = webhook_body(&[group_mention("ev1")]);
    let sig = sign(SECRET, &body);
    assert!(verify_signature(SECRET, &body, &sig));

    // Tampered body (one byte changed).
    let mut tampered = body.clone();
    let pos = tampered.iter().position(|b| *b == b'h').unwrap();
    tampered[pos] = b'H';
    assert!(!verify_signature(SECRET, &tampered, &sig));

    // Other secret.
    assert!(!verify_signature(b"other", &body, &sig));

    // Truncated signature (both as text and as decoded bytes).
    assert!(!verify_signature(SECRET, &body, &sig[..sig.len() - 4]));
    let raw = decode_b64(&sig);
    assert!(!verify_signature(SECRET, &body, &base64_of(&raw[..16])));

    // Not base64 / empty / garbage.
    assert!(!verify_signature(SECRET, &body, ""));
    assert!(!verify_signature(SECRET, &body, "not base64 !!!"));
    assert!(!verify_signature(SECRET, &body, "%%%%%%%%"));

    // The right signature with trailing junk.
    assert!(!verify_signature(SECRET, &body, &format!("{sig}AAAA")));
}

// ---------------------------------------------------------------------------
// Event parsing
// ---------------------------------------------------------------------------

fn parse_one(event: Value) -> LineEvent {
    let mut events = parse_events(&webhook_body(&[event])).expect("parse");
    assert_eq!(events.len(), 1, "{events:?}");
    events.remove(0)
}

fn text_content(ev: &LineEvent) -> (String, String, bool) {
    match &ev.kind {
        EventKind::Message {
            content:
                MessageContent::Text {
                    text,
                    text_without_self_mention,
                    mentions_self,
                },
            ..
        } => (
            text.clone(),
            text_without_self_mention.clone(),
            *mentions_self,
        ),
        other => panic!("not a text message: {other:?}"),
    }
}

#[test]
fn group_text_mentioning_the_oa() {
    let ev = parse_one(json::text(
        "ev1",
        json::group_source("Cg", "Uu"),
        "m1",
        "rt1",
        "@OA what is up",
        Some((0, 3)),
    ));
    assert_eq!(ev.webhook_event_id, "ev1");
    assert_eq!(ev.timestamp_ms, 1_762_560_000_000);
    assert!(!ev.is_redelivery);
    assert_eq!(
        ev.source,
        Source::Group {
            group_id: "Cg".into(),
            user_id: Some("Uu".into())
        }
    );
    match &ev.kind {
        EventKind::Message {
            message_id,
            reply_token,
            quote_token,
            ..
        } => {
            assert_eq!(message_id, "m1");
            assert_eq!(reply_token.as_deref(), Some("rt1"));
            assert_eq!(quote_token.as_deref(), Some("q-m1"));
        }
        other => panic!("{other:?}"),
    }
    let (text, without, mentions) = text_content(&ev);
    assert_eq!(text, "@OA what is up");
    assert_eq!(without, "what is up");
    assert!(mentions);
}

#[test]
fn group_text_mentioning_someone_else_is_not_a_self_mention() {
    let event = j!({
        "type": "message",
        "webhookEventId": "ev1",
        "timestamp": 1_762_560_000_000_i64,
        "deliveryContext": { "isRedelivery": false },
        "mode": "active",
        "replyToken": "rt1",
        "source": { "type": "group", "groupId": "Cg", "userId": "Uu" },
        "message": {
            "type": "text", "id": "m1", "quoteToken": "q1",
            "text": "@Bob lunch?",
            "mention": { "mentionees": [
                { "index": 0, "length": 4, "type": "user", "userId": "Ubob", "isSelf": false }
            ]}
        }
    });
    let (text, without, mentions) = text_content(&parse_one(event));
    assert_eq!(text, "@Bob lunch?");
    assert!(!mentions);
    assert_eq!(
        without, "@Bob lunch?",
        "other mentions must stay in the text"
    );
}

#[test]
fn group_text_without_any_mention() {
    let (_, without, mentions) = text_content(&parse_one(json::text(
        "ev1",
        json::group_source("Cg", "Uu"),
        "m1",
        "rt1",
        "  just chatting  ",
        None,
    )));
    assert!(!mentions);
    assert_eq!(without, "just chatting");
}

#[test]
fn self_mention_after_emoji_and_cjk_uses_utf16_indices() {
    // "😀" is 2 UTF-16 units, "你好" 2, the space 1: "@OA" starts at 5.
    let text = "😀你好 @OA";
    let (_, without, mentions) = text_content(&parse_one(json::text(
        "ev1",
        json::group_source("Cg", "Uu"),
        "m1",
        "rt1",
        text,
        Some((5, 3)),
    )));
    assert!(mentions);
    assert_eq!(without, "😀你好");
}

#[test]
fn self_mention_in_the_middle_with_emoji_before() {
    // "請看😀 " = 2 + 2 + 1 = 5 UTF-16 units before "@OA".
    let text = "請看😀 @OA 這個表格";
    let (_, without, mentions) = text_content(&parse_one(json::text(
        "ev1",
        json::group_source("Cg", "Uu"),
        "m1",
        "rt1",
        text,
        Some((5, 3)),
    )));
    assert!(mentions);
    assert!(!without.contains("@OA"), "{without:?}");
    assert!(without.starts_with("請看😀"), "{without:?}");
    assert!(without.ends_with("這個表格"), "{without:?}");
}

#[test]
fn self_mention_with_command_after_it() {
    let (_, without, _) = text_content(&parse_one(json::text(
        "ev1",
        json::group_source("Cg", "Uu"),
        "m1",
        "rt1",
        "@oh my agent /new",
        Some((0, 12)),
    )));
    assert_eq!(without, "/new");
}

#[test]
fn image_in_group_and_file_in_one_to_one() {
    let img = parse_one(json::image(
        "ev1",
        json::group_source("Cg", "Uu"),
        "m-img",
        "rt1",
    ));
    assert!(matches!(img.source, Source::Group { .. }));
    match &img.kind {
        EventKind::Message {
            message_id,
            quote_token,
            content,
            ..
        } => {
            assert_eq!(message_id, "m-img");
            assert_eq!(quote_token.as_deref(), Some("q-m-img"));
            assert_eq!(
                content,
                &MessageContent::Attachment {
                    kind: AttachmentKind::Image,
                    file_name: None,
                    file_size: None
                }
            );
        }
        other => panic!("{other:?}"),
    }

    let file = parse_one(json::file(
        "ev2",
        json::user_source("Uowner"),
        "m-file",
        "rt2",
        "報告.pdf",
        12_345,
    ));
    assert_eq!(
        file.source,
        Source::User {
            user_id: "Uowner".into()
        }
    );
    match &file.kind {
        EventKind::Message {
            message_id,
            reply_token,
            content,
            ..
        } => {
            assert_eq!(message_id, "m-file");
            assert_eq!(reply_token.as_deref(), Some("rt2"));
            assert_eq!(
                content,
                &MessageContent::Attachment {
                    kind: AttachmentKind::File,
                    file_name: Some("報告.pdf".into()),
                    file_size: Some(12_345)
                }
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn image_in_one_to_one_and_file_in_group() {
    let img = parse_one(json::image("ev1", json::user_source("Uowner"), "m1", "rt1"));
    assert!(matches!(img.source, Source::User { .. }));
    assert!(matches!(
        img.kind,
        EventKind::Message {
            content: MessageContent::Attachment {
                kind: AttachmentKind::Image,
                ..
            },
            ..
        }
    ));
    let file = parse_one(json::file(
        "ev2",
        json::group_source("Cg", "Uu"),
        "m2",
        "rt2",
        "a.xlsx",
        9,
    ));
    assert!(matches!(file.source, Source::Group { .. }));
    assert!(matches!(
        file.kind,
        EventKind::Message {
            content: MessageContent::Attachment {
                kind: AttachmentKind::File,
                ..
            },
            ..
        }
    ));
}

#[test]
fn join_leave_follow_unfollow() {
    let join = parse_one(json::join("ev1", "Cg", "rt-join"));
    assert_eq!(
        join.source,
        Source::Group {
            group_id: "Cg".into(),
            user_id: None
        }
    );
    assert_eq!(
        join.kind,
        EventKind::Join {
            reply_token: Some("rt-join".into())
        }
    );

    let leave = parse_one(json::leave("ev2", "Cg"));
    assert_eq!(leave.kind, EventKind::Leave);
    assert!(matches!(leave.source, Source::Group { .. }));

    let follow = parse_one(json::follow("ev3", "Uowner", "rt-f"));
    assert_eq!(
        follow.kind,
        EventKind::Follow {
            reply_token: Some("rt-f".into())
        }
    );
    assert_eq!(
        follow.source,
        Source::User {
            user_id: "Uowner".into()
        }
    );

    let unfollow = parse_one(j!({
        "type": "unfollow",
        "webhookEventId": "ev4",
        "timestamp": 1_762_560_000_000_i64,
        "deliveryContext": { "isRedelivery": true },
        "mode": "active",
        "source": { "type": "user", "userId": "Uowner" }
    }));
    assert_eq!(unfollow.kind, EventKind::Unfollow);
    assert!(unfollow.is_redelivery);
}

#[test]
fn room_source() {
    let ev = parse_one(j!({
        "type": "message",
        "webhookEventId": "ev1",
        "timestamp": 1_762_560_000_000_i64,
        "deliveryContext": { "isRedelivery": false },
        "mode": "active",
        "replyToken": "rt1",
        "source": { "type": "room", "roomId": "Rroom", "userId": "Uu" },
        "message": { "type": "text", "id": "m1", "quoteToken": "q1", "text": "hi" }
    }));
    assert_eq!(ev.source, Source::Room);
}

#[test]
fn unknown_event_and_message_types_do_not_break_the_body() {
    let postback = j!({
        "type": "postback",
        "webhookEventId": "ev-pb",
        "timestamp": 1_762_560_000_000_i64,
        "deliveryContext": { "isRedelivery": false },
        "mode": "active",
        "replyToken": "rt-pb",
        "source": { "type": "user", "userId": "Uu" },
        "postback": { "data": "x=1" }
    });
    let brand_new = j!({
        "type": "somethingLineInventsNext",
        "webhookEventId": "ev-new",
        "timestamp": 1_762_560_000_000_i64,
        "deliveryContext": { "isRedelivery": false },
        "mode": "active",
        "source": { "type": "user", "userId": "Uu" },
        "payload": { "nested": [1, 2, 3] }
    });
    let sticker = j!({
        "type": "message",
        "webhookEventId": "ev-st",
        "timestamp": 1_762_560_000_000_i64,
        "deliveryContext": { "isRedelivery": false },
        "mode": "active",
        "replyToken": "rt-st",
        "source": { "type": "group", "groupId": "Cg", "userId": "Uu" },
        "message": { "type": "sticker", "id": "m-st", "packageId": "1", "stickerId": "2" }
    });
    let body = webhook_body(&[
        group_mention("ev1"),
        postback,
        brand_new,
        sticker,
        json::leave("ev2", "Cg"),
    ]);
    let events = parse_events(&body).expect("body must parse");
    let by_id: HashMap<_, _> = events
        .iter()
        .map(|e| (e.webhook_event_id.as_str(), e))
        .collect();
    assert!(by_id.contains_key("ev1"), "{events:?}");
    assert!(by_id.contains_key("ev2"), "{events:?}");
    // Per the module doc: unknown types become `Other`.
    assert_eq!(by_id.get("ev-pb").map(|e| &e.kind), Some(&EventKind::Other));
    assert_eq!(
        by_id.get("ev-new").map(|e| &e.kind),
        Some(&EventKind::Other)
    );
    match by_id.get("ev-st").map(|e| &e.kind) {
        Some(EventKind::Message { content, .. }) => assert_eq!(content, &MessageContent::Other),
        other => panic!("sticker: {other:?}"),
    }
    // Order is preserved.
    assert_eq!(ids(&events), vec!["ev1", "ev-pb", "ev-new", "ev-st", "ev2"]);
}

#[test]
fn malformed_event_is_skipped_not_fatal() {
    let broken = j!({ "type": "message", "timestamp": 1 }); // no id, no source
    let body = webhook_body(&[broken, group_mention("ev1")]);
    let events = parse_events(&body).expect("body must parse");
    assert_eq!(ids(&events), vec!["ev1"]);
}

#[test]
fn non_json_body_is_an_error() {
    assert!(parse_events(b"not json").is_err());
}

// ---------------------------------------------------------------------------
// Format
// ---------------------------------------------------------------------------

#[test]
fn markdown_table_becomes_rows_without_pipes_or_rules() {
    let md =
        "Here are the results:\n\n| Name | Age |\n|---|:---:|\n| Amy | 30 |\n| Bob | 25 |\n\nDone.";
    let out = to_plain_text(md);
    assert!(!out.contains('|'), "{out}");
    assert!(!out.contains("---"), "{out}");
    for word in [
        "Here are the results:",
        "Name",
        "Age",
        "Amy",
        "30",
        "Bob",
        "25",
        "Done.",
    ] {
        assert!(out.contains(word), "missing {word:?} in {out}");
    }
    // One line per row: Amy and Bob are on different lines, each with its value.
    let amy = out.lines().find(|l| l.contains("Amy")).unwrap();
    let bob = out.lines().find(|l| l.contains("Bob")).unwrap();
    assert_ne!(amy, bob);
    assert!(amy.contains("30") && !amy.contains("25"), "{amy}");
    assert!(bob.contains("25") && !bob.contains("30"), "{bob}");
}

#[test]
fn cjk_table_becomes_rows() {
    let md = "| 項目 | 金額 |\n| --- | --- |\n| 午餐 | 120 |\n| 咖啡 | 80 |";
    let out = to_plain_text(md);
    assert!(!out.contains('|') && !out.contains("---"), "{out}");
    let lunch = out.lines().find(|l| l.contains("午餐")).unwrap();
    assert!(lunch.contains("120"), "{lunch}");
}

#[test]
fn links_become_text_and_url() {
    let out = to_plain_text("See [the docs](https://example.com/a?b=1) for more.");
    assert_eq!(out, "See the docs (https://example.com/a?b=1) for more.");
}

#[test]
fn emphasis_headings_and_fences_are_stripped() {
    let out = to_plain_text(
        "# Title\n\n**bold** and __strong__\n\n```rust\nlet x = 1;\n```\n\nuse `cargo`",
    );
    assert!(
        !out.contains("**") && !out.contains("__") && !out.contains("```"),
        "{out}"
    );
    assert!(!out.contains("# "), "{out}");
    for w in ["Title", "bold", "strong", "let x = 1;", "cargo"] {
        assert!(out.contains(w), "missing {w:?} in {out}");
    }
    assert!(!out.contains('`'), "{out}");
}

#[test]
fn plain_text_is_unchanged() {
    let text = "Hello, 你好！\n\n・item one\n・item two\nsnake_case_name stays";
    assert_eq!(to_plain_text(text), text);
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

fn non_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Every chunk appears in order in `text`, separated only by whitespace,
/// covering the text from start to end.
fn assert_lossless(text: &str, chunks: &[String]) {
    let mut pos = 0;
    for (i, c) in chunks.iter().enumerate() {
        let rest = &text[pos..];
        let at = rest
            .find(c.as_str())
            .unwrap_or_else(|| panic!("chunk {i} not found in order"));
        assert!(
            rest[..at].chars().all(char::is_whitespace),
            "non-whitespace dropped before chunk {i}: {:?}",
            &rest[..at.min(80)]
        );
        pos += at + c.len();
    }
    assert!(
        text[pos..].chars().all(char::is_whitespace),
        "text lost at the end"
    );
    assert_eq!(
        non_ws(&chunks.concat()),
        non_ws(text),
        "content lost or duplicated"
    );
}

#[test]
fn reply_six_times_the_limit_splits_losslessly() {
    let mut text = String::new();
    let mut n = 0;
    while chars(&text) <= LINE_TEXT_LIMIT * 6 + 100 {
        n += 1;
        text.push_str(&format!(
            "Paragraph {n}: 這是第 {n} 段，內容包含中文與 English words to make it long. "
        ));
        if n % 7 == 0 {
            text.push_str("\n\n");
        } else if n % 3 == 0 {
            text.push('\n');
        }
    }
    assert!(chars(&text) > LINE_TEXT_LIMIT * 6);
    let chunks = split_for_line(&text, LINE_TEXT_LIMIT);
    assert!(chunks.len() >= 7, "{} chunks", chunks.len());
    for (i, c) in chunks.iter().enumerate() {
        assert!(!c.is_empty(), "chunk {i} empty");
        assert!(chars(c) <= LINE_TEXT_LIMIT, "chunk {i}: {} chars", chars(c));
    }
    assert_lossless(&text, &chunks);
}

#[test]
fn split_prefers_paragraph_breaks() {
    let para = "a".repeat(60);
    let text = format!("{para}\n\n{para}\n\n{para}");
    let chunks = split_for_line(&text, 130);
    // Two paragraphs fit (60 + 2 + 60 = 122); the split is at a paragraph break.
    assert_eq!(chunks.len(), 2, "{chunks:?}");
    for c in &chunks {
        assert!(chars(c) <= 130);
    }
    assert_lossless(&text, &chunks);
    assert!(chunks[0].trim_end().ends_with(&para));
    assert_eq!(chunks[1].trim(), para);
}

#[test]
fn single_overlong_cjk_word_is_cut_hard_without_loss() {
    let text = "字".repeat(LINE_TEXT_LIMIT * 3 + 7);
    let chunks = split_for_line(&text, LINE_TEXT_LIMIT);
    assert_eq!(chunks.len(), 4);
    for c in &chunks {
        assert!(chars(c) <= LINE_TEXT_LIMIT);
    }
    assert_eq!(chunks.concat(), text);
}

#[test]
fn cjk_is_counted_in_characters_not_bytes() {
    let exact = "測".repeat(LINE_TEXT_LIMIT);
    assert!(exact.len() > LINE_TEXT_LIMIT); // 3 bytes per char
    assert_eq!(split_for_line(&exact, LINE_TEXT_LIMIT), vec![exact.clone()]);

    let over = "測".repeat(LINE_TEXT_LIMIT + 1);
    let chunks = split_for_line(&over, LINE_TEXT_LIMIT);
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks.concat(), over);

    let emoji = "😀".repeat(LINE_TEXT_LIMIT);
    assert_eq!(split_for_line(&emoji, LINE_TEXT_LIMIT).len(), 1);
}

#[test]
fn short_text_is_one_chunk() {
    assert_eq!(
        split_for_line("hello", LINE_TEXT_LIMIT),
        vec!["hello".to_owned()]
    );
}

// ---------------------------------------------------------------------------
// HttpLineApi against a local server
// ---------------------------------------------------------------------------

const TOKEN: &str = "SECRET-ACCESS-TOKEN-do-not-leak-1234567890";

#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    authorization: Option<String>,
    content_type: Option<String>,
    body: Vec<u8>,
}

impl Recorded {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("json body")
    }
}

#[derive(Clone)]
struct Canned {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

#[derive(Clone, Default)]
struct Server {
    requests: Arc<Mutex<Vec<Recorded>>>,
    responses: Arc<Mutex<HashMap<String, Canned>>>,
}

impl Server {
    fn respond(
        &self,
        path: &str,
        status: u16,
        content_type: &'static str,
        body: impl Into<Vec<u8>>,
    ) {
        self.responses.lock().unwrap().insert(
            path.to_owned(),
            Canned {
                status,
                content_type,
                body: body.into(),
            },
        );
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }
}

async fn start_server() -> (Server, String) {
    let server = Server::default();
    let s = server.clone();
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let s = s.clone();
        async move {
            let (parts, body) = req.into_parts();
            let body = axum::body::to_bytes(body, usize::MAX)
                .await
                .unwrap()
                .to_vec();
            let header = |name: &str| {
                parts
                    .headers
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            let path = parts.uri.path().to_owned();
            s.requests.lock().unwrap().push(Recorded {
                method: parts.method.to_string(),
                path: path.clone(),
                authorization: header("authorization"),
                content_type: header("content-type"),
                body,
            });
            let canned = s
                .responses
                .lock()
                .unwrap()
                .get(&path)
                .cloned()
                .unwrap_or(Canned {
                    status: 200,
                    content_type: "application/json",
                    body: b"{}".to_vec(),
                });
            axum::response::Response::builder()
                .status(canned.status)
                .header("content-type", canned.content_type)
                .body(Body::from(canned.body))
                .unwrap()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (server, format!("http://{addr}"))
}

async fn api() -> (Server, HttpLineApi, String) {
    let (server, base) = start_server().await;
    // API and data bases point at the same server, under different prefixes
    // so the test can tell them apart.
    let api = HttpLineApi::with_bases(
        reqwest::Client::new(),
        TOKEN,
        &format!("{base}/api/"),
        &format!("{base}/data"),
    );
    (server, api, base)
}

fn assert_no_token(e: &LineApiError) {
    assert!(!format!("{e}").contains(TOKEN), "token in Display: {e}");
    assert!(!format!("{e:?}").contains(TOKEN), "token in Debug: {e:?}");
}

#[tokio::test]
async fn reply_request_shape_with_quote_token() {
    let (server, api, _) = api().await;
    api.reply(
        "rt-1",
        &[
            LineMessage::Text {
                text: "first 你好".into(),
                quote_token: Some("q-123".into()),
            },
            LineMessage::text("second"),
        ],
    )
    .await
    .expect("reply");
    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.path, "/api/v2/bot/message/reply");
    assert_eq!(
        r.authorization.as_deref(),
        Some(&*format!("Bearer {TOKEN}"))
    );
    assert!(
        r.content_type
            .as_deref()
            .unwrap_or("")
            .starts_with("application/json"),
        "{:?}",
        r.content_type
    );
    let v = r.json();
    assert_eq!(v["replyToken"], "rt-1");
    let msgs = v["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0]["type"], "text");
    assert_eq!(msgs[0]["text"], "first 你好");
    assert_eq!(msgs[0]["quoteToken"], "q-123");
    assert_eq!(msgs[1]["type"], "text");
    assert_eq!(msgs[1]["text"], "second");
    assert!(
        msgs[1].get("quoteToken").is_none_or(Value::is_null),
        "unexpected quoteToken: {}",
        msgs[1]
    );
}

#[tokio::test]
async fn push_request_shape() {
    let (server, api, _) = api().await;
    api.push("Cgroup1", &[LineMessage::text("hello group")])
        .await
        .expect("push");
    let r = &server.requests()[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.path, "/api/v2/bot/message/push");
    assert_eq!(
        r.authorization.as_deref(),
        Some(&*format!("Bearer {TOKEN}"))
    );
    let v = r.json();
    assert_eq!(v["to"], "Cgroup1");
    assert_eq!(
        v["messages"],
        j!([{ "type": "text", "text": "hello group" }])
    );
}

#[tokio::test]
async fn bearer_and_debug() {
    let (_, api, _) = api().await;
    assert_eq!(api.bearer(), format!("Bearer {TOKEN}"));
    assert!(
        !format!("{api:?}").contains(TOKEN),
        "token in Debug of HttpLineApi"
    );
}

#[tokio::test]
async fn reply_400_is_invalid_reply_token() {
    let (server, api, _) = api().await;
    server.respond(
        "/api/v2/bot/message/reply",
        400,
        "application/json",
        r#"{"message":"Invalid reply token"}"#,
    );
    let err = api
        .reply("rt-old", &[LineMessage::text("x")])
        .await
        .unwrap_err();
    assert_eq!(err, LineApiError::InvalidReplyToken);
    assert_no_token(&err);
}

#[tokio::test]
async fn push_400_is_not_invalid_reply_token() {
    let (server, api, _) = api().await;
    server.respond(
        "/api/v2/bot/message/push",
        400,
        "application/json",
        r#"{"message":"The request body has 1 error(s)"}"#,
    );
    let err = api.push("Cg", &[LineMessage::text("x")]).await.unwrap_err();
    assert_ne!(err, LineApiError::InvalidReplyToken);
    assert_no_token(&err);
}

#[tokio::test]
async fn http_401_is_invalid_token() {
    let (server, api, _) = api().await;
    let unauthorized =
        r#"{"message":"Authentication failed due to the following reason: invalid token"}"#;
    server.respond(
        "/api/v2/bot/message/reply",
        401,
        "application/json",
        unauthorized,
    );
    server.respond(
        "/api/v2/bot/message/push",
        401,
        "application/json",
        unauthorized,
    );
    server.respond("/api/v2/bot/info", 401, "application/json", unauthorized);
    let e1 = api
        .reply("rt", &[LineMessage::text("x")])
        .await
        .unwrap_err();
    let e2 = api.push("Cg", &[LineMessage::text("x")]).await.unwrap_err();
    let e3 = api.bot_info().await.unwrap_err();
    for e in [&e1, &e2, &e3] {
        assert_eq!(e, &LineApiError::InvalidToken);
        assert_no_token(e);
    }
}

#[tokio::test]
async fn other_errors_map_and_never_carry_the_token() {
    let (server, api, _) = api().await;
    // A server that echoes the token back in its error body.
    server.respond(
        "/api/v2/bot/message/push",
        500,
        "application/json",
        format!(r#"{{"message":"internal error for Bearer {TOKEN}"}}"#),
    );
    let e = api.push("Cg", &[LineMessage::text("x")]).await.unwrap_err();
    assert!(matches!(e, LineApiError::Other(_)), "{e:?}");
    assert_no_token(&e);

    server.respond("/api/v2/bot/message/reply", 429, "application/json", "{}");
    let e = api
        .reply("rt", &[LineMessage::text("x")])
        .await
        .unwrap_err();
    assert_eq!(e, LineApiError::RateLimited);

    server.respond(
        "/api/v2/bot/group/Cgone/summary",
        404,
        "application/json",
        "{}",
    );
    let e = api.group_name("Cgone").await.unwrap_err();
    assert_eq!(e, LineApiError::NotFound);
}

#[tokio::test]
async fn network_error_never_carries_the_token() {
    // A port nobody listens on.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let api = HttpLineApi::with_bases(
        reqwest::Client::new(),
        TOKEN,
        &format!("http://{addr}"),
        &format!("http://{addr}"),
    );
    let e = api.push("Cg", &[LineMessage::text("x")]).await.unwrap_err();
    assert!(matches!(e, LineApiError::Other(_)), "{e:?}");
    assert_no_token(&e);
    let e = match api.content("m1").await {
        Ok(c) => {
            // Errors may surface while streaming instead.
            let mut body = c.body;
            match body.next().await {
                Some(Err(e)) => e,
                other => panic!("expected an error, got {other:?}"),
            }
        }
        Err(e) => e,
    };
    assert_no_token(&e);
}

#[tokio::test]
async fn bot_info_parses() {
    let (server, api, _) = api().await;
    server.respond(
        "/api/v2/bot/info",
        200,
        "application/json",
        r#"{"userId":"Ubot123","basicId":"@abc1234d","displayName":"oh my agent","chatMode":"bot"}"#,
    );
    let info = api.bot_info().await.expect("bot info");
    assert_eq!(info.user_id, "Ubot123");
    assert_eq!(info.basic_id, "@abc1234d");
    assert_eq!(info.display_name, "oh my agent");
    assert_eq!(info.add_friend_url(), "https://line.me/R/ti/p/%40abc1234d");
    let r = &server.requests()[0];
    assert_eq!(r.method, "GET");
    assert_eq!(
        r.authorization.as_deref(),
        Some(&*format!("Bearer {TOKEN}"))
    );
}

#[tokio::test]
async fn content_streams_the_bytes_from_the_data_base() {
    let (server, api, base) = api().await;
    let bytes: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    server.respond(
        "/data/v2/bot/message/m-img/content",
        200,
        "image/jpeg",
        bytes.clone(),
    );
    assert_eq!(
        api.content_url("m-img"),
        format!("{base}/data/v2/bot/message/m-img/content")
    );
    let content = api.content("m-img").await.expect("content");
    assert_eq!(content.content_length, Some(bytes.len() as u64));
    assert_eq!(content.content_type.as_deref(), Some("image/jpeg"));
    assert!(!format!("{content:?}").contains(TOKEN));
    let mut got = Vec::new();
    let mut body = content.body;
    while let Some(chunk) = body.next().await {
        got.extend_from_slice(&chunk.expect("chunk"));
    }
    assert_eq!(got, bytes);
    let r = &server.requests()[0];
    assert_eq!(r.method, "GET");
    assert_eq!(r.path, "/data/v2/bot/message/m-img/content");
    assert_eq!(
        r.authorization.as_deref(),
        Some(&*format!("Bearer {TOKEN}"))
    );
}

#[tokio::test]
async fn content_404_is_not_found() {
    let (server, api, _) = api().await;
    server.respond(
        "/data/v2/bot/message/gone/content",
        404,
        "application/json",
        "{}",
    );
    let e = api.content("gone").await.map(|_| ()).unwrap_err();
    assert_eq!(e, LineApiError::NotFound);
}

#[tokio::test]
async fn path_segments_are_escaped() {
    let (server, api, _) = api().await;
    server.respond(
        "/api/v2/bot/group/x/summary",
        200,
        "application/json",
        r#"{"groupName":"evil"}"#,
    );
    let _ = api.group_name("../x/summary?").await;
    let r = &server.requests()[0];
    assert!(
        r.path.starts_with("/api/v2/bot/group/") && r.path.ends_with("/summary"),
        "{}",
        r.path
    );
    assert_ne!(r.path, "/api/v2/bot/group/x/summary");
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn base64_of(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn decode_b64(s: &str) -> Vec<u8> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).unwrap()
}
