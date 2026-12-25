//! Images of a user message as model input (agent-image-input D4, D5, D7).
//!
//! The channel side (agentsd) validates and normalizes attachments into
//! [`InputImage`]s. The loop stores their bytes in the agent's
//! `message_images` table and puts a [`agents_model::PLATFORM_IMAGE_BLOCK`]
//! reference block into the stored user message. Before every model call,
//! [`hydrate_images`] turns the references of the request messages back
//! into `image` blocks (newest first, at most `max_images`) or text
//! placeholders.

use std::collections::HashMap;

use agents_model::PLATFORM_IMAGE_BLOCK;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

/// One validated, normalized image of a user message, ready to be sent.
#[derive(Clone, PartialEq, Eq)]
pub struct InputImage {
    /// `image/jpeg`, `image/png`, `image/gif` or `image/webp`.
    pub media_type: String,
    /// The bytes sent to the model (already downscaled / re-encoded).
    pub data: Vec<u8>,
    /// Lowercase hex SHA-256 of `data`.
    pub sha256: String,
    pub width: u32,
    pub height: u32,
    /// The attachment's original file name (for notes and placeholders).
    pub name: String,
    /// Where the original file is, as seen by the agent
    /// (`/workspace/inbox/<message>/<file>`).
    pub path: String,
}

impl std::fmt::Debug for InputImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputImage")
            .field("media_type", &self.media_type)
            .field("bytes", &self.data.len())
            .field("sha256", &self.sha256)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("name", &self.name)
            .field("path", &self.path)
            .finish()
    }
}

/// Default number of images expanded per request (`[limits]
/// image_history_max`).
pub const DEFAULT_IMAGE_HISTORY_MAX: usize = 10;

/// The stored reference block for `image` (design D4):
/// `{"type": "platform_image", "sha256", "media_type", "name", "path"}`.
pub fn reference_block(image: &InputImage) -> Value {
    json!({
        "type": PLATFORM_IMAGE_BLOCK,
        "sha256": image.sha256,
        "media_type": image.media_type,
        "name": image.name,
        "path": image.path,
    })
}

/// Note appended to the user text for an image that could not be stored
/// (design D7, "not shown").
pub fn not_processed_note(name: &str) -> String {
    format!("[Not shown to you: {name} — could not be processed. Tell the user if it matters.]")
}

/// Text replacing a reference when the model cannot see images (design D7).
pub fn cannot_see_note(name: &str, path: &str) -> String {
    format!(
        "[The user attached an image you cannot see: {name} ({path}). The current model does \
not support image input. Do not try to view it with tools; tell the user you cannot see images \
with the current model.]"
    )
}

/// Text replacing a reference that is not expanded (over the limit or not
/// stored) for a model that can see images (design D5).
pub fn omitted_note(name: &str, path: &str) -> String {
    format!("[image omitted: {name} — saved at {path}]")
}

fn is_reference(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some(PLATFORM_IMAGE_BLOCK)
}

fn str_field<'a>(block: &'a Value, key: &str) -> &'a str {
    block.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The content blocks of every request message, in conversation order.
/// Messages are `{"role", "content"}` objects; a string content has no
/// blocks.
fn blocks(messages: &[Value]) -> impl Iterator<Item = &Value> {
    messages
        .iter()
        .filter_map(|m| m.get("content").and_then(Value::as_array))
        .flatten()
}

/// Number of reference blocks in `messages`.
fn reference_count(messages: &[Value]) -> usize {
    blocks(messages).filter(|b| is_reference(b)).count()
}

/// The `sha256` of every reference block in `messages` that
/// [`hydrate_images`] would expand (the newest `max_images` ones), when the
/// model supports images; empty otherwise. The caller loads exactly these
/// from the store. In conversation order, without duplicates.
pub fn wanted_images(messages: &[Value], vision: bool, max_images: usize) -> Vec<String> {
    if !vision || max_images == 0 {
        return Vec::new();
    }
    let skip = reference_count(messages).saturating_sub(max_images);
    let mut out: Vec<String> = Vec::new();
    for block in blocks(messages).filter(|b| is_reference(b)).skip(skip) {
        let sha = str_field(block, "sha256");
        if !sha.is_empty() && !out.iter().any(|s| s == sha) {
            out.push(sha.to_owned());
        }
    }
    out
}

/// Replaces every reference block in the request `messages` (design D5):
///
/// - the newest `max_images` references (counted from the end of the
///   conversation, in block order) whose bytes are in `loaded` (sha256 →
///   (media_type, bytes)) become `{"type": "image", "source": {"type":
///   "base64", "media_type", "data"}}` when `vision` is true;
/// - every other reference becomes a text block: when `vision` is false the
///   "cannot see images" note of design D7, otherwise an
///   "[image omitted: <name> — saved at <path>]" placeholder.
///
/// Deterministic: the same inputs give the same output.
pub fn hydrate_images(
    messages: &mut [Value],
    loaded: &HashMap<String, (String, Vec<u8>)>,
    vision: bool,
    max_images: usize,
) {
    let skip = reference_count(messages).saturating_sub(max_images);
    let mut index = 0usize;
    for message in messages.iter_mut() {
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for block in content.iter_mut().filter(|b| is_reference(b)) {
            let expand = vision && index >= skip;
            index += 1;
            let name = str_field(block, "name");
            let path = str_field(block, "path");
            let replacement = if !vision {
                text_block(cannot_see_note(name, path))
            } else if let Some((media_type, data)) =
                loaded.get(str_field(block, "sha256")).filter(|_| expand)
            {
                json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": media_type,
                        "data": STANDARD.encode(data),
                    },
                })
            } else {
                text_block(omitted_note(name, path))
            };
            *block = replacement;
        }
    }
}

fn text_block(text: String) -> Value {
    json!({"type": "text", "text": text})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(sha: &str) -> InputImage {
        InputImage {
            media_type: "image/png".into(),
            data: sha.as_bytes().to_vec(),
            sha256: sha.into(),
            width: 1,
            height: 1,
            name: format!("{sha}.png"),
            path: format!("/workspace/inbox/m/{sha}.png"),
        }
    }

    fn loaded(shas: &[&str]) -> HashMap<String, (String, Vec<u8>)> {
        shas.iter()
            .map(|s| {
                (
                    (*s).to_owned(),
                    ("image/png".to_owned(), s.as_bytes().to_vec()),
                )
            })
            .collect()
    }

    fn user(blocks: Vec<Value>) -> Value {
        json!({"role": "user", "content": blocks})
    }

    fn text(t: &str) -> Value {
        json!({"type": "text", "text": t})
    }

    fn image_block(sha: &str) -> Value {
        json!({
            "type": "image",
            "source": {"type": "base64", "media_type": "image/png", "data": STANDARD.encode(sha)},
        })
    }

    /// One user message per image (`i0` .. `i{n-1}`), each followed by an
    /// assistant reply.
    fn conversation(n: usize) -> Vec<Value> {
        (0..n)
            .flat_map(|i| {
                [
                    user(vec![
                        text("[context]"),
                        reference_block(&img(&format!("i{i}"))),
                        text("q"),
                    ]),
                    json!({"role": "assistant", "content": [text("a")]}),
                ]
            })
            .collect()
    }

    #[test]
    fn reference_block_has_the_documented_shape() {
        assert_eq!(
            reference_block(&img("abc")),
            json!({
                "type": "platform_image",
                "sha256": "abc",
                "media_type": "image/png",
                "name": "abc.png",
                "path": "/workspace/inbox/m/abc.png",
            })
        );
    }

    #[test]
    fn newest_ten_of_twelve_are_expanded() {
        let mut msgs = conversation(12);
        let ids: Vec<String> = (2..12).map(|i| format!("i{i}")).collect();
        assert_eq!(wanted_images(&msgs, true, 10), ids);
        let all: Vec<String> = (0..12).map(|i| format!("i{i}")).collect();
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        hydrate_images(&mut msgs, &loaded(&all), true, 10);
        for i in 0..12 {
            let block = &msgs[i * 2]["content"][1];
            let sha = format!("i{i}");
            if i < 2 {
                assert_eq!(
                    *block,
                    text(&format!(
                        "[image omitted: {sha}.png — saved at /workspace/inbox/m/{sha}.png]"
                    ))
                );
            } else {
                assert_eq!(*block, image_block(&sha));
            }
        }
        let s = serde_json::to_string(&msgs).unwrap();
        assert!(!s.contains(PLATFORM_IMAGE_BLOCK), "{s}");
    }

    #[test]
    fn without_vision_every_reference_is_a_note() {
        let mut msgs = conversation(3);
        assert!(wanted_images(&msgs, false, 10).is_empty());
        hydrate_images(&mut msgs, &loaded(&["i0", "i1", "i2"]), false, 10);
        for i in 0..3 {
            assert_eq!(
                msgs[i * 2]["content"][1],
                text(&format!(
                    "[The user attached an image you cannot see: i{i}.png \
(/workspace/inbox/m/i{i}.png). The current model does not support image input. Do not try to \
view it with tools; tell the user you cannot see images with the current model.]"
                ))
            );
        }
        let s = serde_json::to_string(&msgs).unwrap();
        assert!(!s.contains("\"image\""), "{s}");
    }

    #[test]
    fn missing_in_db_becomes_a_placeholder() {
        let mut msgs = conversation(2);
        hydrate_images(&mut msgs, &loaded(&["i1"]), true, 10);
        assert_eq!(
            msgs[0]["content"][1],
            text("[image omitted: i0.png — saved at /workspace/inbox/m/i0.png]")
        );
        assert_eq!(msgs[2]["content"][1], image_block("i1"));
    }

    #[test]
    fn zero_limit_expands_nothing() {
        let mut msgs = conversation(2);
        assert!(wanted_images(&msgs, true, 0).is_empty());
        hydrate_images(&mut msgs, &loaded(&["i0", "i1"]), true, 0);
        assert_eq!(msgs[0]["content"][1]["type"], "text");
        assert_eq!(msgs[2]["content"][1]["type"], "text");
    }

    #[test]
    fn references_inside_merged_user_turns_are_found() {
        // Two user messages merged into one turn by `request_messages`.
        let mut msgs = vec![user(vec![
            text("[context]"),
            reference_block(&img("a")),
            text("first"),
            text("[context]"),
            reference_block(&img("b")),
            reference_block(&img("c")),
            text("second"),
        ])];
        assert_eq!(wanted_images(&msgs, true, 2), vec!["b", "c"]);
        hydrate_images(&mut msgs, &loaded(&["a", "b", "c"]), true, 2);
        let c = &msgs[0]["content"];
        assert_eq!(c[1]["type"], "text");
        assert_eq!(c[4], image_block("b"));
        assert_eq!(c[5], image_block("c"));
        assert_eq!(c[6], text("second"));
    }

    #[test]
    fn duplicate_references_are_wanted_once_and_both_expanded() {
        let mut msgs = vec![user(vec![
            reference_block(&img("a")),
            reference_block(&img("a")),
        ])];
        assert_eq!(wanted_images(&msgs, true, 10), vec!["a"]);
        hydrate_images(&mut msgs, &loaded(&["a"]), true, 10);
        assert_eq!(msgs[0]["content"][0], image_block("a"));
        assert_eq!(msgs[0]["content"][1], image_block("a"));
    }

    #[test]
    fn hydration_is_deterministic() {
        let l = loaded(&["i0", "i1", "i2", "i3"]);
        let run = || {
            let mut m = conversation(4);
            hydrate_images(&mut m, &l, true, 3);
            serde_json::to_vec(&m).unwrap()
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn messages_without_references_are_untouched() {
        let original = vec![
            user(vec![text("hi")]),
            json!({"role": "assistant", "content": "plain string"}),
        ];
        let mut msgs = original.clone();
        assert!(wanted_images(&msgs, true, 10).is_empty());
        hydrate_images(&mut msgs, &HashMap::new(), true, 10);
        assert_eq!(msgs, original);
    }

    #[test]
    fn debug_hides_bytes() {
        let s = format!("{:?}", img("secretbytes"));
        assert!(s.contains("bytes: 11"), "{s}");
        assert!(!s.contains("data"), "{s}");
    }
}
