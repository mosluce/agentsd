//! Acceptance: model catalog and the request that goes on the wire
//! (tasks 3.1, 3.2, 3.4; spec model-provider "Agent 指定模型與參數").

mod acceptance_util;
mod common;

use std::sync::Arc;

use acceptance_util::{ok_text, request};
use agents_model::{
    AnthropicProvider, BedrockProvider, CreateOutcome, KNOWN_MODELS, MessagesRequest,
    ModelProvider, ProviderError, ProviderKind, catalog,
};
use common::{MockResponse, MockServer};
use serde_json::{Value, json};

const KEY: &str = "sk-ant-api03-ACCEPTANCE-wire-0123456789";

#[test]
fn known_models_are_exactly_the_contract_list() {
    assert_eq!(
        KNOWN_MODELS,
        &[
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-sonnet-5",
            // Summary-model option (compaction-platform-summary D3).
            "claude-haiku-4-5",
            // OpenAI family (tenant-byok-providers).
            "gpt-6-astra",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "gpt-6-luna"
        ]
    );
    assert_eq!(catalog::KNOWN_MODELS, KNOWN_MODELS);
}

#[test]
fn catalog_maps_every_model_for_both_providers() {
    for m in catalog::family_models(agents_model::ModelFamily::Claude) {
        assert_eq!(
            catalog::provider_model_id(ProviderKind::Anthropic, m),
            Some(m.to_string())
        );
        assert_eq!(
            catalog::provider_model_id(ProviderKind::Bedrock, m),
            Some(format!("anthropic.{m}"))
        );
    }
}

#[test]
fn catalog_is_strict_about_names() {
    for bad in [
        "Claude-Opus-5-5",
        " claude-opus-5-5",
        "claude-opus-5-5 ",
        "claude-opus-5",
        "claude-opus-5-5-20261001",
        "anthropic.claude-opus-5-5",
        "us.anthropic.claude-opus-5-5",
        "",
    ] {
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
            assert_eq!(
                catalog::provider_model_id(kind, bad),
                None,
                "{bad:?} accepted for {kind:?}"
            );
        }
    }
}

#[test]
fn request_defaults() {
    let d = MessagesRequest::default();
    assert_eq!(d.max_tokens, 64_000);
    assert!(d.effort.is_none());
    assert!(d.system.is_empty() && d.messages.is_empty() && d.tools.is_empty());
    let r = MessagesRequest {
        model: "claude-sonnet-5-5".into(),
        ..MessagesRequest::default()
    };
    assert_eq!(r.max_tokens, 64_000);
}

async fn capture(kind: ProviderKind, req: &MessagesRequest) -> (CreateOutcome, Value) {
    let server = MockServer::start(vec![MockResponse::sse(ok_text("ok", 1, 1))]).await;
    let out = match kind {
        ProviderKind::Anthropic => {
            AnthropicProvider::new(KEY.into())
                .with_base_url(&server.base)
                .create(req)
                .await
        }
        ProviderKind::Bedrock => {
            BedrockProvider::bearer("us-east-1", KEY.into())
                .with_base_url(&server.base)
                .create(req)
                .await
        }
        ProviderKind::OpenAi => unreachable!("Messages wire tests cover Claude providers only"),
    };
    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    (out, reqs[0].json())
}

#[tokio::test]
async fn every_model_is_mapped_on_the_wire_for_both_providers() {
    for m in catalog::family_models(agents_model::ModelFamily::Claude) {
        let req = MessagesRequest::new(m).messages(vec![json!({"role":"user","content":"x"})]);
        let (out, body) = capture(ProviderKind::Anthropic, &req).await;
        out.result.unwrap();
        assert_eq!(body["model"], json!(m));
        let (out, body) = capture(ProviderKind::Bedrock, &req).await;
        out.result.unwrap();
        assert_eq!(body["model"], json!(format!("anthropic.{m}")));
    }
}

#[tokio::test]
async fn mandatory_fields_and_no_sampling_params() {
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let req = request()
            .tools(vec![json!({"name":"t","input_schema":{"type":"object"}})])
            .effort("high")
            .max_tokens(1234);
        let (_, body) = capture(kind, &req).await;
        assert_eq!(body["stream"], json!(true), "{kind:?}");
        assert_eq!(body["thinking"], json!({"type":"adaptive"}), "{kind:?}");
        assert_eq!(
            body["cache_control"],
            json!({"type":"ephemeral"}),
            "{kind:?}"
        );
        assert_eq!(body["output_config"], json!({"effort":"high"}), "{kind:?}");
        assert_eq!(body["tool_choice"], json!({"type":"auto"}), "{kind:?}");
        assert_eq!(body["max_tokens"], json!(1234), "{kind:?}");
        for banned in ["temperature", "top_p", "top_k"] {
            assert!(body.get(banned).is_none(), "{banned} sent for {kind:?}");
        }
    }
}

#[tokio::test]
async fn optional_fields_absent_when_unset() {
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let (_, body) = capture(kind, &request()).await;
        assert!(body.get("tool_choice").is_none(), "{kind:?}: {body}");
        assert!(body.get("output_config").is_none(), "{kind:?}: {body}");
        // An empty tools list must not force a tool_choice either.
        if let Some(t) = body.get("tools") {
            assert_eq!(t, &json!([]));
        }
        assert_eq!(body["max_tokens"], json!(64000));
    }
}

/// History blocks the platform does not model (thinking with signature,
/// redacted_thinking, tool_use / tool_result, unknown future fields) must
/// reach the provider unchanged so they can be continued.
#[tokio::test]
async fn history_blocks_are_sent_unchanged() {
    let assistant = json!({
        "role": "assistant",
        "content": [
            {"type":"thinking","thinking":"hmm 🤔 \"quoted\"","signature":"EqQBCgIYAhIM1gbc+/9b=="},
            {"type":"redacted_thinking","data":"EmwKAhgBEgy3va3p=="},
            {"type":"text","text":"calling","citations":null,"future_field":{"nested":[1,2.5,"x"]}},
            {"type":"tool_use","id":"toolu_01","name":"bash","input":{"command":"ls -la","n":0}}
        ]
    });
    let user = json!({
        "role":"user",
        "content":[{"type":"tool_result","tool_use_id":"toolu_01","content":"a\nb","is_error":false}]
    });
    let system = vec![json!({"type":"text","text":"sys","cache_control":{"type":"ephemeral"}})];
    let tools = vec![
        json!({"name":"zeta","description":"z","input_schema":{"type":"object","properties":{"b":{"type":"string"},"a":{"type":"integer"}}}}),
        json!({"type":"bash_20250124","name":"bash"}),
    ];
    let req = MessagesRequest::new("claude-opus-5-5")
        .system(system.clone())
        .messages(vec![
            json!({"role":"user","content":"start"}),
            assistant.clone(),
            user.clone(),
        ])
        .tools(tools.clone());
    for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock] {
        let (_, body) = capture(kind, &req).await;
        assert_eq!(
            body["messages"],
            json!([{"role":"user","content":"start"}, assistant, user])
        );
        assert_eq!(body["system"], json!(system));
        // Tool order is the caller's (prompt caching depends on it).
        assert_eq!(body["tools"], json!(tools));
    }
}

#[tokio::test]
async fn identical_requests_produce_identical_bytes() {
    let req = request()
        .tools(vec![
            json!({"name":"t","input_schema":{"z":1,"a":{"y":2,"b":3}}}),
        ])
        .effort("medium");
    let server = MockServer::start(vec![
        MockResponse::sse(ok_text("a", 1, 1)),
        MockResponse::sse(ok_text("b", 1, 1)),
    ])
    .await;
    let p = AnthropicProvider::new(KEY.into()).with_base_url(&server.base);
    p.create(&req).await.result.unwrap();
    p.create(&req).await.result.unwrap();
    let r = server.requests();
    assert_eq!(r[0].raw_body, r[1].raw_body);
}

#[tokio::test]
async fn unknown_model_is_rejected_before_any_request_for_bedrock_too() {
    let server = MockServer::start(vec![]).await;
    let p = BedrockProvider::bearer("us-east-1", KEY.into()).with_base_url(&server.base);
    // Passing an already-mapped Bedrock id is a configuration error, not a
    // first-party id.
    let out = p
        .create(&MessagesRequest::new("anthropic.claude-opus-5-5"))
        .await;
    assert!(
        matches!(out.result, Err(ProviderError::InvalidRequest(_))),
        "{:?}",
        out.result
    );
    assert!(out.attempts.is_empty());
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn providers_are_usable_as_shared_trait_objects() {
    let server = MockServer::start(vec![
        MockResponse::sse(ok_text("one", 1, 1)),
        MockResponse::sse(ok_text("two", 1, 1)),
    ])
    .await;
    let p: Arc<dyn ModelProvider> =
        Arc::new(AnthropicProvider::new(KEY.into()).with_base_url(&server.base));
    assert_eq!(p.kind(), ProviderKind::Anthropic);
    let mut handles = Vec::new();
    for _ in 0..2 {
        let p = p.clone();
        handles.push(tokio::spawn(async move { p.create(&request()).await }));
    }
    let mut texts = Vec::new();
    for h in handles {
        texts.push(h.await.unwrap().result.unwrap().text());
    }
    texts.sort();
    assert_eq!(texts, vec!["one", "two"]);

    let b: Box<dyn ModelProvider> = Box::new(BedrockProvider::bearer("us-east-1", KEY.into()));
    assert_eq!(b.kind(), ProviderKind::Bedrock);
}
