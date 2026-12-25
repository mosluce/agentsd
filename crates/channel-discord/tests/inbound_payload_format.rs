//! Locks the saved Discord payload formats (inbound-ingress-split D6, D7):
//! events saved by one release are read by the next one, so the JSON shape
//! of `payload_v` 1 must not change. A fixture failing to parse, or a value
//! serializing differently, means a breaking change that needs a new
//! `DISCORD_PAYLOAD_V`.

use std::collections::BTreeMap;

use agents_channel_discord::inbound::{
    AttachmentV1, DISCORD_PAYLOAD_V, DiscordInteractionV1, DiscordMessageV1, InteractionDataV1,
    KIND_COMMAND, KIND_COMPONENT, KIND_MESSAGE, PlacementV1, chat_key, snowflake_ms,
};
use agents_store::InboundSource;
use serde_json::Value;

const MESSAGE_FIXTURE: &str = include_str!("fixtures/discord_message_v1.json");
const INTERACTION_FIXTURE: &str = include_str!("fixtures/discord_interaction_v1.json");

fn fixture_message() -> DiscordMessageV1 {
    DiscordMessageV1 {
        guild_id: Some("1100000000000000001".into()),
        channel_id: "1200000000000000002".into(),
        message_id: "1300000000000000003".into(),
        author_id: "1400000000000000004".into(),
        author_display_name: "Alice".into(),
        author_is_bot: false,
        bot_user_id: "1500000000000000005".into(),
        mentions_bot: true,
        text: "summarize the thread".into(),
        attachments: vec![AttachmentV1 {
            filename: "report.pdf".into(),
            url: "https://cdn.discordapp.com/attachments/1/2/report.pdf".into(),
            size: 2048,
        }],
        placement: PlacementV1::Thread {
            parent_id: "1600000000000000006".into(),
            created_by_bot: true,
        },
    }
}

fn fixture_interactions() -> Vec<DiscordInteractionV1> {
    let options: BTreeMap<String, String> = [
        ("cron", "0 9 * * 1-5"),
        ("prompt", "daily report"),
        ("tz", "Asia/Taipei"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    vec![
        DiscordInteractionV1 {
            interaction_id: "1700000000000000007".into(),
            token: "fixture-interaction-token".into(),
            application_id: "1800000000000000008".into(),
            guild_id: Some("1100000000000000001".into()),
            channel_id: "1200000000000000002".into(),
            thread_parent_id: None,
            user_id: "1400000000000000004".into(),
            user_display_name: "Alice".into(),
            role_ids: vec!["1900000000000000009".into()],
            data: InteractionDataV1::Command {
                name: "schedule add".into(),
                options,
            },
        },
        DiscordInteractionV1 {
            interaction_id: "1700000000000000010".into(),
            token: "fixture-interaction-token".into(),
            application_id: "1800000000000000008".into(),
            guild_id: Some("1100000000000000001".into()),
            channel_id: "1200000000000000011".into(),
            thread_parent_id: Some("1200000000000000002".into()),
            user_id: "1400000000000000004".into(),
            user_display_name: "Alice".into(),
            role_ids: Vec::new(),
            data: InteractionDataV1::Component {
                message_id: "1300000000000000012".into(),
                custom_id: "proposal:approve:p1".into(),
            },
        },
    ]
}

#[test]
fn message_fixture_parses_into_the_expected_value() {
    let parsed: DiscordMessageV1 = serde_json::from_str(MESSAGE_FIXTURE).unwrap();
    assert_eq!(parsed, fixture_message());
}

#[test]
fn message_serializes_exactly_as_the_fixture() {
    let fixture: Value = serde_json::from_str(MESSAGE_FIXTURE).unwrap();
    assert_eq!(serde_json::to_value(fixture_message()).unwrap(), fixture);
}

#[test]
fn interaction_fixture_parses_into_the_expected_values() {
    let parsed: Vec<DiscordInteractionV1> = serde_json::from_str(INTERACTION_FIXTURE).unwrap();
    assert_eq!(parsed, fixture_interactions());
}

#[test]
fn interactions_serialize_exactly_as_the_fixture() {
    let fixture: Value = serde_json::from_str(INTERACTION_FIXTURE).unwrap();
    assert_eq!(
        serde_json::to_value(fixture_interactions()).unwrap(),
        fixture
    );
}

#[test]
fn every_placement_round_trips_with_its_tag() {
    let cases = [
        (PlacementV1::Main, serde_json::json!({"type": "main"})),
        (PlacementV1::Unknown, serde_json::json!({"type": "unknown"})),
        (
            PlacementV1::Thread {
                parent_id: "9".into(),
                created_by_bot: false,
            },
            serde_json::json!({"type": "thread", "parent_id": "9", "created_by_bot": false}),
        ),
    ];
    for (placement, json) in cases {
        assert_eq!(serde_json::to_value(&placement).unwrap(), json);
        let back: PlacementV1 = serde_json::from_value(json).unwrap();
        assert_eq!(back, placement);
    }
}

#[test]
fn direct_message_round_trips_with_null_guild() {
    let mut msg = fixture_message();
    msg.guild_id = None;
    msg.placement = PlacementV1::Main;
    msg.attachments.clear();
    let json = serde_json::to_value(&msg).unwrap();
    assert_eq!(json["guild_id"], Value::Null);
    assert_eq!(json["attachments"], serde_json::json!([]));
    let back: DiscordMessageV1 = serde_json::from_value(json).unwrap();
    assert_eq!(back, msg);
}

/// Adding an optional field later must not break reading v1 payloads: an
/// unknown field is ignored.
#[test]
fn unknown_fields_are_ignored() {
    let mut json: Value = serde_json::from_str(MESSAGE_FIXTURE).unwrap();
    json["future_field"] = serde_json::json!(42);
    let parsed: DiscordMessageV1 = serde_json::from_value(json).unwrap();
    assert_eq!(parsed, fixture_message());
}

#[test]
fn message_queue_row() {
    let msg = fixture_message();
    let row = msg.to_inbound("own:t1");
    assert_eq!(row.id, "discord:msg:1300000000000000003");
    assert_eq!(row.source, InboundSource::Discord);
    assert_eq!(row.kind, KIND_MESSAGE);
    assert_eq!(row.connection, "own:t1");
    assert_eq!(row.chat_key, "discord:ch:1200000000000000002");
    assert_eq!(row.event_ts_ms, snowflake_ms("1300000000000000003"));
    assert_eq!(row.payload_v, DISCORD_PAYLOAD_V);
    let back: DiscordMessageV1 = serde_json::from_str(&row.payload).unwrap();
    assert_eq!(back, msg);
}

#[test]
fn interaction_queue_rows() {
    let rows: Vec<_> = fixture_interactions()
        .iter()
        .map(|ix| ix.to_inbound("shared"))
        .collect();
    assert_eq!(rows[0].id, "discord:ix:1700000000000000007");
    assert_eq!(rows[0].kind, KIND_COMMAND);
    assert_eq!(rows[1].id, "discord:ix:1700000000000000010");
    assert_eq!(rows[1].kind, KIND_COMPONENT);
    for (row, ix) in rows.iter().zip(fixture_interactions()) {
        assert_eq!(row.connection, "shared");
        assert_eq!(row.payload_v, DISCORD_PAYLOAD_V);
        assert_eq!(
            row.chat_key,
            chat_key(ix.guild_id.as_deref(), &ix.channel_id)
        );
        let back: DiscordInteractionV1 = serde_json::from_str(&row.payload).unwrap();
        assert_eq!(back, ix);
    }
}

#[test]
fn chat_keys_and_snowflake_times() {
    assert_eq!(chat_key(Some("1"), "2"), "discord:ch:2");
    assert_eq!(chat_key(None, "3"), "discord:dm:3");
    // 175928847299117063 is Discord's documented example (2016-04-30
    // 11:18:25.796 UTC).
    assert_eq!(snowflake_ms("175928847299117063"), 1_462_015_105_796);
    assert_eq!(snowflake_ms("not a snowflake"), 0);
}

/// The Debug output never shows the message text or the interaction token.
#[test]
fn debug_redacts_content_and_token() {
    let msg = format!("{:?}", fixture_message());
    assert!(!msg.contains("summarize"), "{msg}");
    let ix = format!("{:?}", fixture_interactions()[0]);
    assert!(!ix.contains("fixture-interaction-token"), "{ix}");
}
