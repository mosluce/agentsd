//! Acceptance: agent-image-input, model-provider (image input conversion + catalog).

use agents_model::{
    MODELS, MessagesRequest, PLATFORM_IMAGE_BLOCK, ProviderKind, openai_wire_body,
    supports_image_input, wire_body,
};
use serde_json::{Value, json};

const B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn img() -> Value {
    json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":B64}})
}

fn req(model: &str, messages: Vec<Value>) -> MessagesRequest {
    MessagesRequest {
        model: model.into(),
        messages,
        ..Default::default()
    }
}

fn user_img_msgs() -> Vec<Value> {
    vec![json!({"role":"user","content":[
        {"type":"text","text":"before"}, img(), {"type":"text","text":"what is this?"}
    ]})]
}

fn find_all<'a>(v: &'a Value, pred: &dyn Fn(&Value) -> bool, out: &mut Vec<&'a Value>) {
    if pred(v) {
        out.push(v);
    }
    match v {
        Value::Array(a) => a.iter().for_each(|x| find_all(x, pred, out)),
        Value::Object(o) => o.values().for_each(|x| find_all(x, pred, out)),
        _ => {}
    }
}

fn collect<'a>(v: &'a Value, pred: &dyn Fn(&Value) -> bool) -> Vec<&'a Value> {
    let mut out = Vec::new();
    find_all(v, pred, &mut out);
    out
}

fn has_type(v: &Value, t: &str) -> bool {
    v.get("type").and_then(Value::as_str) == Some(t)
}

#[test]
fn anthropic_and_bedrock_carry_image_block_unchanged() {
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let model = "claude-sonnet-5";
        let body = wire_body(kind, &req(model, user_img_msgs())).unwrap();
        let content = &body["messages"][0]["content"];
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(content[0]["text"], "before");
        assert_eq!(content[1], img(), "{kind:?}");
        assert_eq!(content[2]["text"], "what is this?");
    }
}

#[test]
fn openai_body_has_input_image_data_url_in_order() {
    let body = openai_wire_body(&req("gpt-6.1-sol", user_img_msgs())).unwrap();
    let imgs = collect(&body, &|v| has_type(v, "input_image"));
    assert_eq!(imgs.len(), 1, "{body}");
    assert_eq!(imgs[0]["image_url"], format!("data:image/png;base64,{B64}"));
    // Same user message content array holds text and image in order.
    let parents = collect(&body, &|v| {
        v.as_array()
            .is_some_and(|a| a.iter().any(|b| has_type(b, "input_image")))
    });
    assert_eq!(parents.len(), 1);
    let types: Vec<&str> = parents[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, ["input_text", "input_image", "input_text"]);
    assert_eq!(parents[0][0]["text"], "before");
    assert_eq!(parents[0][2]["text"], "what is this?");
    // The container is a user message.
    let msgs = collect(&body, &|v| {
        v.get("role").and_then(Value::as_str) == Some("user") && v.get("content").is_some()
    });
    assert!(msgs.iter().any(|m| m["content"] == *parents[0]));
}

#[test]
fn openai_jpeg_data_url_uses_its_media_type() {
    let m = vec![json!({"role":"user","content":[
        {"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":"QUJD"}}
    ]})];
    let body = openai_wire_body(&req("gpt-6.1-sol", m)).unwrap();
    let imgs = collect(&body, &|v| has_type(v, "input_image"));
    assert_eq!(imgs[0]["image_url"], "data:image/jpeg;base64,QUJD");
}

#[test]
fn family_switch_history_with_thinking_keeps_image_for_openai() {
    let messages = vec![
        json!({"role":"user","content":[img(), {"type":"text","text":"look"}]}),
        json!({"role":"assistant","content":[
            {"type":"thinking","thinking":"hmm","signature":"sig"},
            {"type":"text","text":"a pixel"}
        ]}),
        json!({"role":"user","content":[{"type":"text","text":"and the image again?"}]}),
    ];
    let body = openai_wire_body(&req("gpt-6.1-terra", messages)).unwrap();
    let imgs = collect(&body, &|v| has_type(v, "input_image"));
    assert_eq!(imgs.len(), 1, "{body}");
    assert_eq!(imgs[0]["image_url"], format!("data:image/png;base64,{B64}"));
    assert!(collect(&body, &|v| has_type(v, "thinking")).is_empty());
    assert!(!body.to_string().contains("\"sig\""));
}

#[test]
fn catalog_flags() {
    assert!(!MODELS.is_empty());
    for m in MODELS {
        assert!(m.image_input, "{}", m.id);
        assert!(supports_image_input(m.id), "{}", m.id);
    }
    for id in [
        "claude-sonnet-5-5",
        "claude-sonnet-5",
        "gpt-6.1-sol",
        "gpt-6.1-terra",
    ] {
        assert!(supports_image_input(id));
    }
    for id in [
        "",
        "nope",
        "gpt-9",
        "Claude-Sonnet-5",
        "anthropic.claude-sonnet-5",
    ] {
        assert!(!supports_image_input(id), "{id}");
    }
}

fn stray() -> Value {
    json!({"type":PLATFORM_IMAGE_BLOCK,"sha256":"abc","media_type":"image/png",
           "name":"photo.jpg","path":"/workspace/inbox/photo.jpg"})
}

#[test]
fn stray_platform_image_becomes_text_on_all_providers() {
    let msgs = vec![
        json!({"role":"user","content":[stray(), {"type":"text","text":"q"}]}),
        json!({"role":"assistant","content":[{"type":"text","text":"a"}]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":[stray()]}]}),
    ];
    let check = |body: &Value, label: &str| {
        assert!(
            collect(body, &|v| has_type(v, PLATFORM_IMAGE_BLOCK)).is_empty(),
            "{label}: {body}"
        );
        assert!(!body.to_string().contains("sha256"), "{label}");
        assert!(body.to_string().contains("photo.jpg"), "{label}: name lost");
    };
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let b = wire_body(kind, &req("claude-sonnet-5", msgs.clone())).unwrap();
        check(&b, &format!("{kind:?}"));
        assert_eq!(b["messages"][0]["content"][0]["type"], "text");
    }
    let o = openai_wire_body(&req("gpt-6.1-sol", msgs)).unwrap();
    check(&o, "openai");
}

#[test]
fn serialization_with_images_is_byte_stable() {
    let r = req("claude-sonnet-5", user_img_msgs());
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let a = serde_json::to_vec(&wire_body(kind, &r).unwrap()).unwrap();
        let b = serde_json::to_vec(&wire_body(kind, &r.clone_for_test()).unwrap()).unwrap();
        assert_eq!(a, b);
    }
    let r = req("gpt-6.1-sol", user_img_msgs());
    let a = serde_json::to_vec(&openai_wire_body(&r).unwrap()).unwrap();
    let b = serde_json::to_vec(&openai_wire_body(&r.clone_for_test()).unwrap()).unwrap();
    assert_eq!(a, b);
}

trait CloneForTest {
    fn clone_for_test(&self) -> MessagesRequest;
}
impl CloneForTest for MessagesRequest {
    fn clone_for_test(&self) -> MessagesRequest {
        MessagesRequest {
            model: self.model.clone(),
            system: self.system.clone(),
            messages: self.messages.clone(),
            tools: self.tools.clone(),
            max_tokens: self.max_tokens,
            effort: self.effort.clone(),
            context_editing: self.context_editing,
            compaction: self.compaction.clone(),
            cache_prompt: self.cache_prompt,
        }
    }
}
