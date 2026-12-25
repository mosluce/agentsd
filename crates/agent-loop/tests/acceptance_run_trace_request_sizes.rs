//! Blind acceptance test of 模型呼叫的追蹤內容 / 各段大小: a model call sent
//! with a long history and one image records the history message count,
//! the image count and the segment sizes, and never the image data.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;

use agents_agent_loop::testing::text_response;
use agents_agent_loop::{InputImage, MessageContext, RunInput, RunTrace};
use agents_core::RunId;
use agents_core::sandbox::ToolSandbox;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::*;
use serde_json::Value;

fn png() -> InputImage {
    let mut data = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    data.extend_from_slice(b"TRACE-IMAGE-PAYLOAD-");
    data.extend((0..600u32).map(|i| (i.wrapping_mul(37) % 251) as u8));
    InputImage {
        media_type: "image/png".into(),
        data,
        sha256: "ab".repeat(32),
        width: 640,
        height: 480,
        name: "photo.png".into(),
        path: "/workspace/inbox/m-1/photo.png".into(),
    }
}

#[tokio::test]
async fn history_count_images_and_sizes_are_traced_without_image_data() {
    let h = Harness::new().await;
    let lp = h.agent_loop();
    // Six earlier exchanges in the same conversation.
    for i in 0..6 {
        h.provider
            .push_response(text_response(&format!("answer {i}")));
        let out = lp
            .run(h.input("k-sizes", &format!("question {i}"), vec![]))
            .await;
        assert!(out.result.is_success(), "{:?}", out.result);
    }

    let image = png();
    let encoded = STANDARD.encode(&image.data);
    let path = h.dir.path().join("runs/t/a/2026-11-19/sizes.jsonl");
    h.provider.push_response(text_response("I see it"));
    let input = RunInput {
        agent: &h.agent,
        run_id: RunId::new(),
        conversation: thread("k-sizes"),
        user_text: "what is in this picture?".into(),
        context: MessageContext {
            user_name: Some("tester".into()),
            images: vec![image],
            ..Default::default()
        },
        tools: vec![],
        observer: None,
        skills: Vec::new(),
        trace: Some(Arc::new(RunTrace::new(&path))),
        sandbox: Arc::new(h.sandbox.clone()) as Arc<dyn ToolSandbox>,
    };
    let out = lp.run(input).await;
    assert!(out.result.is_success(), "{:?}", out.result);

    let sent = h.provider.requests().last().unwrap().clone();
    let sent_json = serde_json::to_string(&sent.messages).unwrap();
    assert!(sent_json.contains(&encoded), "the image was sent");

    let text = std::fs::read_to_string(&path).unwrap();
    let call: Value = text
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["ev"] == "model_call")
        .expect("a model_call event");
    let req = &call["request"];
    assert_eq!(
        req["history_messages"].as_u64().unwrap(),
        sent.messages.len() as u64
    );
    assert!(req["history_messages"].as_u64().unwrap() >= 13, "{req}");
    assert_eq!(req["images"], 1, "{req}");
    assert!(req["system_bytes"].as_u64().unwrap() > 0);
    assert!(req["tools_bytes"].is_u64());
    assert_eq!(req["summary_bytes"], 0);
    assert!(
        req["history_bytes"].as_u64().unwrap() >= encoded.len() as u64,
        "history size includes the image: {req}"
    );

    // No image data, no prompt or reply text.
    assert!(!text.contains(&encoded[..40]), "{text}");
    assert!(!text.contains("TRACE-IMAGE-PAYLOAD"));
    for needle in [
        "what is in this picture",
        "I see it",
        "question 3",
        "answer 3",
    ] {
        assert!(!text.contains(needle), "{needle} leaked: {text}");
    }
}
