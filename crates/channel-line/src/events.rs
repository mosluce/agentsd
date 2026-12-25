//! Webhook events, reduced to what the platform acts on.
//!
//! [`parse_events`] turns a (verified) webhook body into [`LineEvent`]s.
//! Unknown event or message types become [`EventKind::Other`] instead of
//! failing the whole body.

use serde_json::Value;

/// Where an event happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A 1:1 chat with a user who added the OA.
    User { user_id: String },
    /// A group. `user_id` is absent for users who did not consent to share
    /// it.
    Group {
        group_id: String,
        user_id: Option<String>,
    },
    /// A multi-person chat (room): not supported, ignored.
    Room,
}

/// Content of a message event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageContent {
    Text {
        /// The full text as sent.
        text: String,
        /// The text with every mention of the OA (`mentionees[].isSelf`)
        /// cut out and surrounding whitespace trimmed.
        text_without_self_mention: String,
        /// Whether the OA itself is mentioned.
        mentions_self: bool,
    },
    /// Image, video, audio or file (content via the content endpoint).
    Attachment {
        kind: AttachmentKind,
        /// The file name LINE reports (files only).
        file_name: Option<String>,
        /// Size in bytes LINE reports (files only).
        file_size: Option<u64>,
    },
    /// Stickers, locations and anything else: ignored.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachmentKind {
    Image,
    Video,
    Audio,
    File,
}

impl AttachmentKind {
    /// File extension used when LINE gives no file name.
    pub fn default_extension(self) -> &'static str {
        match self {
            Self::Image => "jpg",
            Self::Video => "mp4",
            Self::Audio => "m4a",
            Self::File => "bin",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    Message {
        message_id: String,
        reply_token: Option<String>,
        quote_token: Option<String>,
        content: MessageContent,
    },
    /// The OA joined a group.
    Join { reply_token: Option<String> },
    /// The OA was removed from a group.
    Leave,
    /// A user added (or unblocked) the OA.
    Follow { reply_token: Option<String> },
    /// A user blocked the OA.
    Unfollow,
    /// Anything else (postback, member joined/left, ...): ignored.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineEvent {
    /// `webhookEventId` (de-duplication key).
    pub webhook_event_id: String,
    /// `timestamp` in milliseconds since the epoch.
    pub timestamp_ms: i64,
    /// `deliveryContext.isRedelivery`.
    pub is_redelivery: bool,
    pub source: Source,
    pub kind: EventKind,
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("invalid webhook body: {0}")]
    Invalid(String),
}

/// Parses a webhook body (`{"destination": ..., "events": [...]}`).
/// Events that lack required fields are skipped (logged), not fatal.
pub fn parse_events(body: &[u8]) -> Result<Vec<LineEvent>, ParseError> {
    Ok(parse_events_with_raw(body)?
        .into_iter()
        .map(|(event, _)| event)
        .collect())
}

/// Like [`parse_events`], with each event's own JSON (what the webhook
/// saves; [`parse_stored_event`] parses it again).
pub fn parse_events_with_raw(body: &[u8]) -> Result<Vec<(LineEvent, String)>, ParseError> {
    let root: Value =
        serde_json::from_slice(body).map_err(|e| ParseError::Invalid(e.to_string()))?;
    let events = root
        .get("events")
        .and_then(Value::as_array)
        .ok_or_else(|| ParseError::Invalid("missing \"events\" array".to_owned()))?;
    let mut out = Vec::with_capacity(events.len());
    for (i, raw) in events.iter().enumerate() {
        match parse_event(raw) {
            Ok(ev) => out.push((ev, raw.to_string())),
            Err(reason) => {
                tracing::warn!(index = i, reason, "skipping malformed LINE webhook event");
            }
        }
    }
    Ok(out)
}

/// Parses one saved event (the JSON from [`parse_events_with_raw`]). The
/// error is a fixed reason, never content.
pub fn parse_stored_event(payload: &str) -> Result<LineEvent, &'static str> {
    let raw: Value = serde_json::from_str(payload).map_err(|_| "invalid JSON")?;
    parse_event(&raw)
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn parse_event(raw: &Value) -> Result<LineEvent, &'static str> {
    if !raw.is_object() {
        return Err("event is not an object");
    }
    let webhook_event_id = str_field(raw, "webhookEventId")
        .filter(|s| !s.is_empty())
        .ok_or("missing webhookEventId")?;
    let timestamp_ms = raw
        .get("timestamp")
        .and_then(Value::as_i64)
        .ok_or("missing timestamp")?;
    let is_redelivery = raw
        .get("deliveryContext")
        .and_then(|d| d.get("isRedelivery"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let source = parse_source(raw.get("source").ok_or("missing source")?)?;
    let event_type = raw
        .get("type")
        .and_then(Value::as_str)
        .ok_or("missing type")?;
    let reply_token = str_field(raw, "replyToken");
    let kind = match event_type {
        "message" => {
            let message = raw.get("message").ok_or("missing message")?;
            let message_id = str_field(message, "id").ok_or("missing message id")?;
            let quote_token = str_field(message, "quoteToken");
            let content = parse_message_content(message)?;
            EventKind::Message {
                message_id,
                reply_token,
                quote_token,
                content,
            }
        }
        "join" => EventKind::Join { reply_token },
        "leave" => EventKind::Leave,
        "follow" => EventKind::Follow { reply_token },
        "unfollow" => EventKind::Unfollow,
        _ => EventKind::Other,
    };
    Ok(LineEvent {
        webhook_event_id,
        timestamp_ms,
        is_redelivery,
        source,
        kind,
    })
}

fn parse_source(v: &Value) -> Result<Source, &'static str> {
    match v.get("type").and_then(Value::as_str) {
        Some("user") => Ok(Source::User {
            user_id: str_field(v, "userId").ok_or("user source without userId")?,
        }),
        Some("group") => Ok(Source::Group {
            group_id: str_field(v, "groupId").ok_or("group source without groupId")?,
            user_id: str_field(v, "userId"),
        }),
        Some("room") => Ok(Source::Room),
        _ => Err("unknown source type"),
    }
}

fn parse_message_content(message: &Value) -> Result<MessageContent, &'static str> {
    let kind = match message.get("type").and_then(Value::as_str) {
        Some("text") => {
            let text = str_field(message, "text").ok_or("text message without text")?;
            let spans: Vec<(usize, usize)> = message
                .get("mention")
                .and_then(|m| m.get("mentionees"))
                .and_then(Value::as_array)
                .map(|ms| {
                    ms.iter()
                        .filter(|m| m.get("isSelf").and_then(Value::as_bool) == Some(true))
                        .filter_map(|m| {
                            let index = usize::try_from(m.get("index")?.as_u64()?).ok()?;
                            let length = usize::try_from(m.get("length")?.as_u64()?).ok()?;
                            Some((index, length))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mentions_self = !spans.is_empty();
            let text_without_self_mention = cut_utf16_spans(&text, &spans);
            return Ok(MessageContent::Text {
                text,
                text_without_self_mention,
                mentions_self,
            });
        }
        Some("image") => AttachmentKind::Image,
        Some("video") => AttachmentKind::Video,
        Some("audio") => AttachmentKind::Audio,
        Some("file") => AttachmentKind::File,
        _ => return Ok(MessageContent::Other),
    };
    let (file_name, file_size) = if kind == AttachmentKind::File {
        (
            str_field(message, "fileName"),
            message.get("fileSize").and_then(Value::as_u64),
        )
    } else {
        (None, None)
    };
    Ok(MessageContent::Attachment {
        kind,
        file_name,
        file_size,
    })
}

/// Removes the `(index, length)` spans (UTF-16 code units, LINE's
/// convention) from `text` and trims the result. Out-of-range spans are
/// clamped; overlapping spans are fine.
fn cut_utf16_spans(text: &str, spans: &[(usize, usize)]) -> String {
    if spans.is_empty() {
        return text.trim().to_owned();
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut drop = vec![false; units.len()];
    for &(index, length) in spans {
        let start = index.min(units.len());
        let end = index.saturating_add(length).min(units.len());
        drop[start..end].iter_mut().for_each(|d| *d = true);
    }
    let kept: Vec<u16> = units
        .iter()
        .zip(&drop)
        .filter(|(_, d)| !**d)
        .map(|(u, _)| *u)
        .collect();
    String::from_utf16_lossy(&kept).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(events: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({ "destination": "Ubot", "events": events })).unwrap()
    }

    fn base(id: &str, source: Value, extra: Value) -> Value {
        let mut v = json!({
            "webhookEventId": id,
            "timestamp": 1_762_560_000_000_i64,
            "deliveryContext": { "isRedelivery": true },
            "mode": "active",
            "source": source,
        });
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v
    }

    fn group() -> Value {
        json!({ "type": "group", "groupId": "Cg", "userId": "Uu" })
    }

    fn text_event(text: &str, mentionees: Value) -> Value {
        base(
            "E1",
            group(),
            json!({
                "type": "message", "replyToken": "r1",
                "message": { "type": "text", "id": "m1", "quoteToken": "q1", "text": text,
                             "mention": { "mentionees": mentionees } }
            }),
        )
    }

    fn only(events: Value) -> LineEvent {
        let mut v = parse_events(&body(events)).unwrap();
        assert_eq!(v.len(), 1);
        v.remove(0)
    }

    #[test]
    fn raw_event_json_parses_back_to_the_same_event() {
        let events = json!([
            text_event("@OA hi", json!([{ "index": 0, "length": 3, "isSelf": true }])),
            { "type": "follow" },
            base("E2", group(), json!({ "type": "leave" })),
        ]);
        let parsed = parse_events_with_raw(&body(events)).unwrap();
        // The malformed middle event is skipped.
        assert_eq!(parsed.len(), 2);
        for (event, raw) in parsed {
            assert_eq!(parse_stored_event(&raw).unwrap(), event);
        }
        assert_eq!(parse_stored_event("not json"), Err("invalid JSON"));
        assert_eq!(parse_stored_event("{}"), Err("missing webhookEventId"));
    }

    fn text_parts(ev: LineEvent) -> (String, bool) {
        match ev.kind {
            EventKind::Message {
                content:
                    MessageContent::Text {
                        text_without_self_mention,
                        mentions_self,
                        ..
                    },
                ..
            } => (text_without_self_mention, mentions_self),
            other => panic!("not a text message: {other:?}"),
        }
    }

    #[test]
    fn text_with_self_mention() {
        let ev = only(json!([text_event(
            "@OA hello there",
            json!([{ "index": 0, "length": 3, "type": "user", "userId": "Ubot", "isSelf": true }])
        )]));
        assert_eq!(ev.webhook_event_id, "E1");
        assert_eq!(ev.timestamp_ms, 1_762_560_000_000);
        assert!(ev.is_redelivery);
        assert_eq!(
            ev.source,
            Source::Group {
                group_id: "Cg".into(),
                user_id: Some("Uu".into())
            }
        );
        assert_eq!(
            ev.kind,
            EventKind::Message {
                message_id: "m1".into(),
                reply_token: Some("r1".into()),
                quote_token: Some("q1".into()),
                content: MessageContent::Text {
                    text: "@OA hello there".into(),
                    text_without_self_mention: "hello there".into(),
                    mentions_self: true,
                },
            }
        );
    }

    #[test]
    fn mention_offsets_are_utf16_units() {
        // "😀" is two UTF-16 units, "你" and "好" one each: "@OA" starts at 5
        // (but at char index 4 and byte index 11).
        let text = "😀你好 @OA 請幫忙";
        let index = "😀你好 ".encode_utf16().count();
        assert_eq!(index, 5);
        let ev = only(json!([text_event(
            text,
            json!([{ "index": index, "length": 3, "type": "user", "isSelf": true }])
        )]));
        assert_eq!(text_parts(ev), ("😀你好  請幫忙".to_owned(), true));
    }

    #[test]
    fn mention_at_end_after_emoji() {
        let ev = only(json!([text_event(
            "👍👍 code ABC123 @OA",
            json!([{ "index": 17, "length": 3, "type": "user", "isSelf": true }])
        )]));
        assert_eq!(text_parts(ev), ("👍👍 code ABC123".to_owned(), true));
    }

    #[test]
    fn other_mentions_are_kept() {
        let ev = only(json!([text_event(
            "@Bob @OA hi",
            json!([
                { "index": 0, "length": 4, "type": "user", "userId": "Ub" },
                { "index": 5, "length": 3, "type": "user", "isSelf": true }
            ])
        )]));
        assert_eq!(text_parts(ev), ("@Bob  hi".to_owned(), true));
    }

    #[test]
    fn only_other_mentions_do_not_mention_self() {
        let ev = only(json!([text_event(
            "@Bob hi",
            json!([{ "index": 0, "length": 4, "type": "user", "userId": "Ub", "isSelf": false }])
        )]));
        assert_eq!(text_parts(ev), ("@Bob hi".to_owned(), false));
    }

    #[test]
    fn text_without_mention() {
        let ev = only(json!([base(
            "E2",
            json!({ "type": "user", "userId": "Uu" }),
            json!({ "type": "message", "replyToken": "r",
                    "message": { "type": "text", "id": "m", "text": "  hi  " } })
        )]));
        assert_eq!(
            ev.source,
            Source::User {
                user_id: "Uu".into()
            }
        );
        let EventKind::Message {
            content,
            quote_token,
            ..
        } = ev.kind
        else {
            panic!("not a message");
        };
        assert_eq!(quote_token, None);
        assert_eq!(
            content,
            MessageContent::Text {
                text: "  hi  ".into(),
                text_without_self_mention: "hi".into(),
                mentions_self: false,
            }
        );
    }

    #[test]
    fn out_of_range_mention_is_clamped() {
        assert_eq!(cut_utf16_spans("ab @OA", &[(3, 100)]), "ab");
        assert_eq!(cut_utf16_spans("ab", &[(10, 2)]), "ab");
        assert_eq!(cut_utf16_spans("ab", &[(usize::MAX, usize::MAX)]), "ab");
    }

    #[test]
    fn attachments_and_other_messages() {
        let src = json!({ "type": "user", "userId": "Uu" });
        let msg = |id: &str, m: Value| {
            base(
                id,
                src.clone(),
                json!({ "type": "message", "replyToken": "r", "message": m }),
            )
        };
        let events = parse_events(&body(json!([
            msg("1", json!({ "type": "image", "id": "a" })),
            msg("2", json!({ "type": "video", "id": "b" })),
            msg("3", json!({ "type": "audio", "id": "c" })),
            msg(
                "4",
                json!({ "type": "file", "id": "d", "fileName": "x.pdf", "fileSize": 1234 })
            ),
            msg(
                "5",
                json!({ "type": "sticker", "id": "e", "packageId": "1" })
            ),
            msg("6", json!({ "type": "location", "id": "f" })),
        ])))
        .unwrap();
        let contents: Vec<MessageContent> = events
            .into_iter()
            .map(|e| match e.kind {
                EventKind::Message { content, .. } => content,
                other => panic!("{other:?}"),
            })
            .collect();
        let att = |kind, n: Option<&str>, s| MessageContent::Attachment {
            kind,
            file_name: n.map(str::to_owned),
            file_size: s,
        };
        assert_eq!(
            contents,
            vec![
                att(AttachmentKind::Image, None, None),
                att(AttachmentKind::Video, None, None),
                att(AttachmentKind::Audio, None, None),
                att(AttachmentKind::File, Some("x.pdf"), Some(1234)),
                MessageContent::Other,
                MessageContent::Other,
            ]
        );
    }

    #[test]
    fn lifecycle_events() {
        let g = json!({ "type": "group", "groupId": "Cg" });
        let u = json!({ "type": "user", "userId": "Uu" });
        let events = parse_events(&body(json!([
            base(
                "1",
                g.clone(),
                json!({ "type": "join", "replyToken": "rj" })
            ),
            base("2", g.clone(), json!({ "type": "leave" })),
            base(
                "3",
                u.clone(),
                json!({ "type": "follow", "replyToken": "rf" })
            ),
            base("4", u.clone(), json!({ "type": "unfollow" })),
            base(
                "5",
                g.clone(),
                json!({ "type": "memberJoined", "replyToken": "x" })
            ),
            base(
                "6",
                json!({ "type": "room", "roomId": "R" }),
                json!({ "type": "postback" })
            ),
        ])))
        .unwrap();
        let kinds: Vec<EventKind> = events.iter().map(|e| e.kind.clone()).collect();
        assert_eq!(
            kinds,
            vec![
                EventKind::Join {
                    reply_token: Some("rj".into())
                },
                EventKind::Leave,
                EventKind::Follow {
                    reply_token: Some("rf".into())
                },
                EventKind::Unfollow,
                EventKind::Other,
                EventKind::Other,
            ]
        );
        assert_eq!(
            events[0].source,
            Source::Group {
                group_id: "Cg".into(),
                user_id: None
            }
        );
        assert_eq!(events[5].source, Source::Room);
    }

    #[test]
    fn malformed_events_are_skipped() {
        let u = json!({ "type": "user", "userId": "Uu" });
        let events = parse_events(&body(json!([
            json!("not an object"),
            json!({ "type": "follow", "timestamp": 1, "source": u }),
            base(
                "noUserId",
                json!({ "type": "user" }),
                json!({ "type": "follow" })
            ),
            base(
                "noMsgId",
                u.clone(),
                json!({ "type": "message", "message": { "type": "text", "text": "x" } })
            ),
            base(
                "unknownSrc",
                json!({ "type": "alien" }),
                json!({ "type": "follow" })
            ),
            base("ok", u.clone(), json!({ "type": "unfollow" })),
        ])))
        .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].webhook_event_id, "ok");
    }

    #[test]
    fn invalid_bodies() {
        assert!(parse_events(b"not json").is_err());
        assert!(parse_events(b"{}").is_err());
        assert!(parse_events(br#"{"events": {}}"#).is_err());
        assert!(
            parse_events(br#"{"destination":"U","events":[]}"#)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn testing_builders_parse() {
        use crate::testing::json as j;
        let events = parse_events(&crate::testing::webhook_body(&[
            j::text(
                "e1",
                j::group_source("C1", "U1"),
                "m1",
                "r1",
                "@OA hi",
                Some((0, 3)),
            ),
            j::image("e2", j::user_source("U1"), "m2", "r2"),
            j::file("e3", j::user_source("U1"), "m3", "r3", "a.txt", 3),
            j::join("e4", "C1", "r4"),
            j::leave("e5", "C1"),
            j::follow("e6", "U1", "r6"),
        ]))
        .unwrap();
        assert_eq!(events.len(), 6);
        assert_eq!(text_parts(events[0].clone()), ("hi".to_owned(), true));
    }
}
