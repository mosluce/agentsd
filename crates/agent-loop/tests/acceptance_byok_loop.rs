//! Blind acceptance tests (tenant-byok-providers): per-run credential
//! resolution, source-aware metering and quota, tenant key failures and key
//! isolation.
//!
//! Derived from specs/tenant-model-credentials (執行時的憑證選擇, 租戶 Key
//! 失效, 租戶 Key 的隔離, 更換與移除租戶 Key), specs/usage-metering,
//! specs/agent-runtime (超過月度額度不開始執行), specs/model-provider and
//! design D3 / D7.
//!
//! The real `AnthropicProvider` / `OpenAiProvider` (platform and tenant) talk
//! to a local axum fake that records which credential (`x-api-key` /
//! `Authorization`) every request carried. All keys are obviously fake.

mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::FakeProvider;
use agents_agent_loop::{
    AgentLoop, BudgetGuard, ConversationTarget, MessageContext, Pricing, ProviderResolver,
    RunInput, RunOutcome, RunResult, TenantKeyResolver,
};
use agents_core::config::{PricingEntry, ProviderKind as PriceKind};
use agents_core::sandbox::ToolSandbox;
use agents_core::testing::agent_spec;
use agents_core::tool::{Tool, ToolOutput};
use agents_core::{AgentKey, AgentSpec, RunId, TenantId};
use agents_model::{
    AnthropicProvider, ModelProvider, OpenAiProvider, ProviderError, ProviderKind, ProviderSet,
    RetryPolicy,
};
use agents_store::{
    CredentialSource, KeyProvider, KeyStatus, MasterKey, NewModelKey, SecretString, Store,
};
use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use axum::routing::post;
use chrono::Utc;
use serde_json::{Value, json};

use common::{CallLog, Harness, RecordingTool};

// ----- fake credentials ------------------------------------------------------

const PLATFORM_ANTHROPIC: &str = "sk-ant-test-FAKE-platform-0123456789abcdef";
const PLATFORM_OPENAI: &str = "sk-test-FAKE-platform-openai-0123456789abcdef";
const TENANT_A_ANTHROPIC: &str = "sk-ant-test-FAKE-tenantA-0123456789abcdef";
const TENANT_A_ANTHROPIC_2: &str = "sk-ant-test-FAKE-tenantA2-0123456789abcdef";
const TENANT_A_OPENAI: &str = "sk-test-FAKE-tenantA-openai-0123456789abcdef";
const TENANT_B_OPENAI: &str = "sk-test-FAKE-tenantB-openai-0123456789abcdef";

const ALL_KEYS: &[&str] = &[
    PLATFORM_ANTHROPIC,
    PLATFORM_OPENAI,
    TENANT_A_ANTHROPIC,
    TENANT_A_ANTHROPIC_2,
    TENANT_A_OPENAI,
    TENANT_B_OPENAI,
];

/// Label the fake puts into its reply for each credential (never the key).
fn label(key: &str) -> &'static str {
    match key {
        PLATFORM_ANTHROPIC => "platform-anthropic",
        PLATFORM_OPENAI => "platform-openai",
        TENANT_A_ANTHROPIC => "tenantA-anthropic",
        TENANT_A_ANTHROPIC_2 => "tenantA-anthropic-2",
        TENANT_A_OPENAI => "tenantA-openai",
        TENANT_B_OPENAI => "tenantB-openai",
        _ => "unknown",
    }
}

const CLAUDE: &str = "claude-opus-5-5";
const GPT: &str = "gpt-6.1-sol";
/// An OpenAI catalog model without a price in [`pricing`].
const GPT_UNPRICED: &str = "gpt-6-luna";
/// A Claude catalog model without a price in [`pricing`].
const CLAUDE_UNPRICED: &str = "claude-haiku-5-5";

/// 32 bytes of 0x2a, base64.
const MASTER: &str = "KioqKioqKioqKioqKioqKioqKioqKioqKioqKioqKio=";

fn master() -> MasterKey {
    MasterKey::from_base64(MASTER).unwrap()
}

fn entry(provider: PriceKind, model: &str, input: u64, output: u64) -> PricingEntry {
    PricingEntry {
        provider,
        model: model.into(),
        input_per_mtok_micros: input,
        output_per_mtok_micros: output,
        cache_write_per_mtok_micros: 0,
        cache_read_per_mtok_micros: 0,
    }
}

/// Claude: $4 / $20 per Mtok (Anthropic and Bedrock); OpenAI `gpt-6.1-sol`:
/// $2 / $10. `gpt-6-luna` and `claude-haiku-5-5` have no price.
fn pricing() -> Pricing {
    Pricing::new(vec![
        entry(PriceKind::Anthropic, CLAUDE, 4_000_000, 20_000_000),
        entry(PriceKind::Bedrock, CLAUDE, 4_000_000, 20_000_000),
        entry(PriceKind::OpenAi, GPT, 2_000_000, 10_000_000),
    ])
}

fn fast_retry() -> RetryPolicy {
    RetryPolicy::deterministic(3, Duration::from_millis(1), Duration::from_millis(2))
}

// ----- fake provider API -----------------------------------------------------

#[derive(Clone, Debug)]
struct Received {
    path: String,
    /// The credential the request carried (`x-api-key` or bearer token).
    credential: Option<String>,
    body: Value,
}

#[derive(Clone, Debug)]
enum Reply {
    /// Default reply: text naming the credential's label.
    Text,
    /// One tool call (both APIs), then later replies as scripted.
    ToolCall {
        id: String,
        name: String,
    },
    Status {
        status: u16,
        body: String,
    },
}

#[derive(Default)]
struct FakeInner {
    /// Per credential queue; an empty queue answers [`Reply::Text`].
    script: Mutex<HashMap<String, VecDeque<Reply>>>,
    requests: Mutex<Vec<Received>>,
    delay: Mutex<Option<Duration>>,
}

#[derive(Clone)]
struct FakeApi {
    base: String,
    inner: Arc<FakeInner>,
}

impl FakeApi {
    async fn start() -> Self {
        let inner = Arc::new(FakeInner::default());
        let app = Router::new()
            .route("/v1/messages", post(handle))
            .route("/v1/responses", post(handle))
            .with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base: format!("http://{addr}"),
            inner,
        }
    }

    fn script(&self, key: &str, reply: Reply) {
        self.inner
            .script
            .lock()
            .unwrap()
            .entry(key.to_owned())
            .or_default()
            .push_back(reply);
    }

    fn set_delay(&self, d: Duration) {
        *self.inner.delay.lock().unwrap() = Some(d);
    }

    fn requests(&self) -> Vec<Received> {
        self.inner.requests.lock().unwrap().clone()
    }

    fn credentials(&self) -> Vec<String> {
        self.requests()
            .into_iter()
            .map(|r| r.credential.unwrap_or_default())
            .collect()
    }

    fn count_with(&self, key: &str) -> usize {
        self.credentials().iter().filter(|c| *c == key).count()
    }
}

async fn handle(
    State(inner): State<Arc<FakeInner>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let path = uri.path().to_owned();
    let credential = if path == "/v1/messages" {
        header("x-api-key")
    } else {
        header("authorization").map(|a| a.trim_start_matches("Bearer ").to_owned())
    };
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    inner.requests.lock().unwrap().push(Received {
        path: path.clone(),
        credential: credential.clone(),
        body,
    });
    let delay = *inner.delay.lock().unwrap();
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }
    let cred = credential.unwrap_or_default();
    let reply = inner
        .script
        .lock()
        .unwrap()
        .get_mut(&cred)
        .and_then(VecDeque::pop_front)
        .unwrap_or(Reply::Text);
    let text = format!("ok:{}", label(&cred));
    let (status, ctype, body) = match reply {
        Reply::Status { status, body } => (status, "application/json", body),
        Reply::Text if path == "/v1/messages" => (200, "text/event-stream", anthropic_text(&text)),
        Reply::Text => (200, "text/event-stream", openai_text(&text)),
        Reply::ToolCall { id, name } if path == "/v1/messages" => {
            (200, "text/event-stream", anthropic_tool(&id, &name))
        }
        Reply::ToolCall { id, name } => (200, "text/event-stream", openai_tool(&id, &name)),
    };
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header("content-type", ctype)
        .body(Body::from(body))
        .unwrap()
}

fn sse(events: &[Value]) -> String {
    let mut s = String::new();
    for e in events {
        s.push_str(&format!(
            "event: {}\ndata: {e}\n\n",
            e["type"].as_str().unwrap()
        ));
    }
    s
}

/// Anthropic usage: 1000 input, 500 output.
fn anthropic_events(blocks: Vec<Value>, stop: &str) -> String {
    let mut events = vec![json!({"type": "message_start", "message": {
        "id": "msg_fake", "type": "message", "role": "assistant", "model": CLAUDE,
        "content": [], "stop_reason": null,
        "usage": {"input_tokens": 1000, "output_tokens": 1}}})];
    for (i, b) in blocks.into_iter().enumerate() {
        match b["type"].as_str().unwrap() {
            "text" => {
                events.push(json!({"type": "content_block_start", "index": i,
                    "content_block": {"type": "text", "text": ""}}));
                events.push(json!({"type": "content_block_delta", "index": i,
                    "delta": {"type": "text_delta", "text": b["text"]}}));
            }
            _ => {
                events.push(json!({"type": "content_block_start", "index": i,
                    "content_block": {"type": "tool_use", "id": b["id"], "name": b["name"], "input": {}}}));
                events.push(json!({"type": "content_block_delta", "index": i,
                    "delta": {"type": "input_json_delta", "partial_json": b["input"].to_string()}}));
            }
        }
        events.push(json!({"type": "content_block_stop", "index": i}));
    }
    events.push(
        json!({"type": "message_delta", "delta": {"stop_reason": stop},
        "usage": {"output_tokens": 500}}),
    );
    events.push(json!({"type": "message_stop"}));
    sse(&events)
}

fn anthropic_text(text: &str) -> String {
    anthropic_events(vec![json!({"type": "text", "text": text})], "end_turn")
}

fn anthropic_tool(id: &str, name: &str) -> String {
    anthropic_events(
        vec![json!({"type": "tool_use", "id": id, "name": name, "input": {"arg": "x"}})],
        "tool_use",
    )
}

/// OpenAI usage: 1000 input of which 800 cached, 50 output.
fn openai_events(output: Vec<Value>) -> String {
    let mut events = vec![json!({"type": "response.created",
        "response": {"id": "resp_fake", "model": GPT, "status": "in_progress", "output": []}})];
    for (i, item) in output.iter().enumerate() {
        events.push(json!({"type": "response.output_item.added", "output_index": i, "item": item}));
        events.push(json!({"type": "response.output_item.done", "output_index": i, "item": item}));
    }
    events.push(json!({"type": "response.completed", "response": {
        "id": "resp_fake", "model": GPT, "status": "completed", "output": output,
        "usage": {"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 800},
                  "output_tokens": 50, "output_tokens_details": {"reasoning_tokens": 0}}}}));
    sse(&events)
}

fn openai_text(text: &str) -> String {
    openai_events(vec![
        json!({"type": "message", "id": "msg_fake", "status": "completed",
        "role": "assistant",
        "content": [{"type": "output_text", "text": text, "annotations": []}]}),
    ])
}

fn openai_tool(id: &str, name: &str) -> String {
    openai_events(vec![
        json!({"type": "function_call", "id": format!("fc_{id}"),
        "call_id": id, "name": name, "arguments": json!({"arg": "x"}).to_string(),
        "status": "completed"}),
    ])
}

fn openai_error(status: u16, ty: &str, code: &str, message: &str) -> Reply {
    Reply::Status {
        status,
        body: json!({"error": {"message": message, "type": ty, "param": null, "code": code}})
            .to_string(),
    }
}

fn anthropic_error(status: u16, ty: &str, message: &str) -> Reply {
    Reply::Status {
        status,
        body: json!({"type": "error", "error": {"type": ty, "message": message}}).to_string(),
    }
}

// ----- world -----------------------------------------------------------------

struct World {
    h: Harness,
    api: FakeApi,
}

impl World {
    async fn new() -> Self {
        Self {
            h: Harness::new().await,
            api: FakeApi::start().await,
        }
    }

    fn store(&self) -> &Store {
        &self.h.store
    }

    fn platform_anthropic(&self) -> Arc<dyn ModelProvider> {
        Arc::new(
            AnthropicProvider::new(PLATFORM_ANTHROPIC.into())
                .with_base_url(self.api.base.clone())
                .with_retry_policy(fast_retry()),
        )
    }

    fn platform_openai(&self) -> Arc<dyn ModelProvider> {
        Arc::new(
            OpenAiProvider::new(PLATFORM_OPENAI.into())
                .with_base_url(self.api.base.clone())
                .with_retry_policy(fast_retry()),
        )
    }

    fn resolver(&self, platform: ProviderSet) -> Arc<TenantKeyResolver> {
        Arc::new(
            TenantKeyResolver::new(
                self.store().clone(),
                master(),
                platform,
                agents_model::shared_http_client(),
            )
            .with_anthropic_base_url(self.api.base.clone())
            .with_openai_base_url(self.api.base.clone())
            .with_retry_policy(fast_retry()),
        )
    }

    fn agent_loop(&self, resolver: Arc<dyn ProviderResolver>) -> AgentLoop {
        AgentLoop::with_resolver(resolver, self.store().clone(), pricing(), self.h.limits)
    }

    /// Platform: Anthropic API (Claude) and OpenAI.
    fn full_loop(&self) -> AgentLoop {
        self.agent_loop(
            self.resolver(
                ProviderSet::new()
                    .with(self.platform_anthropic())
                    .with(self.platform_openai()),
            ),
        )
    }

    /// Platform: Anthropic API (Claude) only.
    fn claude_only_loop(&self) -> AgentLoop {
        self.agent_loop(self.resolver(ProviderSet::single(self.platform_anthropic())))
    }

    async fn set_key(&self, tenant: TenantId, provider: KeyProvider, key: &str) {
        self.store()
            .tenant(tenant)
            .set_model_key(
                &master(),
                &NewModelKey {
                    provider,
                    key: SecretString::new(key),
                    created_by: "admin-1".into(),
                },
            )
            .await
            .unwrap();
    }

    async fn key_status(&self, tenant: TenantId, provider: KeyProvider) -> KeyStatus {
        self.store()
            .tenant(tenant)
            .model_key(provider)
            .await
            .unwrap()
            .expect("key registered")
            .status
    }

    /// An agent of the harness tenant with `slug` and `model`, registered.
    async fn agent(&self, slug: &str, model: &str) -> AgentSpec {
        let mut a = agent_spec(slug);
        a.model = model.into();
        self.h.register(&a).await;
        a
    }

    /// An agent of another tenant, registered.
    async fn other_tenant_agent(&self, tenant: TenantId, slug: &str, model: &str) -> AgentSpec {
        let mut a = agent_spec(slug);
        a.tenant_id = tenant;
        a.key = AgentKey::derive(tenant, &a.id);
        a.model = model.into();
        self.h.register(&a).await;
        a
    }

    async fn run(&self, lp: &AgentLoop, agent: &AgentSpec, text: &str) -> RunOutcome {
        self.run_with(lp, agent, text, vec![]).await
    }

    async fn run_with(
        &self,
        lp: &AgentLoop,
        agent: &AgentSpec,
        text: &str,
        tools: Vec<Arc<dyn Tool>>,
    ) -> RunOutcome {
        lp.run(RunInput {
            agent,
            run_id: RunId::new(),
            conversation: ConversationTarget::Continue {
                channel_kind: "discord".into(),
                conversation_key: format!("thread-{}", agent.id.as_str()),
            },
            user_text: text.into(),
            context: MessageContext {
                sent_at: None,
                user_name: Some("tester".into()),
                ..Default::default()
            },
            tools,
            sandbox: Arc::new(self.h.sandbox.clone()) as Arc<dyn ToolSandbox>,
            observer: None,
            skills: Vec::new(),
            trace: None,
        })
        .await
    }

    async fn rows(&self) -> Vec<Row> {
        let url = format!("sqlite://{}", self.h.db_path().display());
        let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT tenant_id, provider, model, credential_source, priced, input_tokens,
                    output_tokens, cache_read_tokens, cost_micros
             FROM model_usage ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        pool.close().await;
        rows
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
#[allow(dead_code)]
struct Row {
    tenant_id: String,
    provider: String,
    model: String,
    credential_source: String,
    priced: bool,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cost_micros: i64,
}

fn reply_text(o: &RunOutcome) -> &str {
    match &o.result {
        RunResult::Reply { text, .. } => text,
        other => panic!("expected a reply, got {other:?}"),
    }
}

fn tenant_b() -> TenantId {
    TenantId::from_u128(0x0000_0000_0000_4000_8000_0000_0000_00b2)
}

fn probe_tool(log: &CallLog) -> Arc<dyn Tool> {
    RecordingTool::new("probe", log, |_| {
        ToolOutput::ok("probe result: nothing found")
    })
    .arc()
}

// ----- 執行時的憑證選擇 --------------------------------------------------------

/// 租戶有 Anthropic Key: platform is Bedrock, the call goes to the Anthropic
/// API with the tenant key, never through Bedrock.
#[tokio::test]
async fn tenant_anthropic_key_is_used_instead_of_bedrock_platform() {
    let w = World::new().await;
    let bedrock = FakeProvider::with_kind(ProviderKind::Bedrock);
    w.set_key(
        w.h.agent.tenant_id,
        KeyProvider::Anthropic,
        TENANT_A_ANTHROPIC,
    )
    .await;
    let lp = w.agent_loop(w.resolver(ProviderSet::single(Arc::new(bedrock.clone()))));
    let agent = w.agent("alpha", CLAUDE).await;

    let out = w.run(&lp, &agent, "hello").await;

    assert_eq!(reply_text(&out), "ok:tenantA-anthropic");
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));
    assert_eq!(bedrock.request_count(), 0, "Bedrock must not be called");
    let reqs = w.api.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, "/v1/messages");
    assert_eq!(reqs[0].credential.as_deref(), Some(TENANT_A_ANTHROPIC));
    let rows = w.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].provider, "anthropic");
    assert_eq!(rows[0].credential_source, "tenant");
}

/// 租戶沒有 Key: the platform Claude provider is used.
#[tokio::test]
async fn no_tenant_key_uses_platform_claude_provider() {
    let w = World::new().await;
    let lp = w.full_loop();
    let agent = w.agent("alpha", CLAUDE).await;

    let out = w.run(&lp, &agent, "hello").await;

    assert_eq!(reply_text(&out), "ok:platform-anthropic");
    assert_eq!(out.credential_source, Some(CredentialSource::Platform));
    assert_eq!(w.api.credentials(), vec![PLATFORM_ANTHROPIC.to_owned()]);
    let rows = w.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].provider, "anthropic");
    assert_eq!(rows[0].credential_source, "platform");
    assert!(rows[0].priced);
    // 1000 input * $4/M + 500 output * $20/M = 0.014 USD
    assert_eq!(rows[0].cost_micros, 14_000);
}

/// 兩邊都沒有 OpenAI 憑證: no model call, no usage row, model unavailable.
#[tokio::test]
async fn openai_model_without_any_credential_is_unavailable() {
    let w = World::new().await;
    let lp = w.claude_only_loop();
    let agent = w.agent("alpha", GPT).await;

    let out = w.run(&lp, &agent, "hello").await;

    assert_eq!(
        out.result,
        RunResult::ModelUnavailable { model: GPT.into() }
    );
    assert_eq!(out.model_calls, 0);
    assert!(w.api.requests().is_empty(), "no HTTP call");
    assert!(w.rows().await.is_empty(), "no usage row");
    assert!(
        w.h.sandbox.started().is_empty(),
        "no sandbox for an unavailable model"
    );
}

/// Every model call of one run (a tool loop) uses the same credential.
#[tokio::test]
async fn all_calls_of_one_run_use_one_credential_source() {
    let w = World::new().await;
    w.set_key(w.h.agent.tenant_id, KeyProvider::OpenAi, TENANT_A_OPENAI)
        .await;
    w.api.script(
        TENANT_A_OPENAI,
        Reply::ToolCall {
            id: "call_1".into(),
            name: "probe".into(),
        },
    );
    w.api.script(
        TENANT_A_OPENAI,
        Reply::ToolCall {
            id: "call_2".into(),
            name: "probe".into(),
        },
    );
    let lp = w.full_loop();
    let agent = w.agent("alpha", GPT).await;
    let log = CallLog::default();

    let out = w.run_with(&lp, &agent, "go", vec![probe_tool(&log)]).await;

    assert_eq!(reply_text(&out), "ok:tenantA-openai");
    assert_eq!(out.model_calls, 3);
    assert_eq!(log.lock().unwrap().len(), 2);
    assert_eq!(w.api.credentials(), vec![TENANT_A_OPENAI.to_owned(); 3]);
    let rows = w.rows().await;
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r.credential_source == "tenant"));
}

// ----- 租戶 Key 的隔離 ---------------------------------------------------------

/// 兩個租戶各自的 Key: concurrent runs each use only their own key.
#[tokio::test]
async fn two_tenants_concurrently_use_only_their_own_keys() {
    let w = World::new().await;
    let a = w.agent("alpha", GPT).await;
    let b = w.other_tenant_agent(tenant_b(), "beta", GPT).await;
    w.set_key(a.tenant_id, KeyProvider::OpenAi, TENANT_A_OPENAI)
        .await;
    w.set_key(b.tenant_id, KeyProvider::OpenAi, TENANT_B_OPENAI)
        .await;
    w.api.set_delay(Duration::from_millis(30));
    let lp = w.full_loop();

    let runs_a = (0..4).map(|i| {
        let mut agent = a.clone();
        agent.id = agents_core::AgentId::new("alpha").unwrap();
        let w = &w;
        let lp = &lp;
        async move { w.run(lp, &agent, &format!("a{i}")).await }
    });
    let runs_b = (0..4).map(|i| {
        let agent = b.clone();
        let w = &w;
        let lp = &lp;
        async move { w.run(lp, &agent, &format!("b{i}")).await }
    });
    let (outs_a, outs_b) = tokio::join!(
        futures::future::join_all(runs_a),
        futures::future::join_all(runs_b)
    );

    for o in &outs_a {
        assert_eq!(reply_text(o), "ok:tenantA-openai");
        assert_eq!(o.credential_source, Some(CredentialSource::Tenant));
    }
    for o in &outs_b {
        assert_eq!(reply_text(o), "ok:tenantB-openai");
        assert_eq!(o.credential_source, Some(CredentialSource::Tenant));
    }
    assert_eq!(w.api.count_with(TENANT_A_OPENAI), 4);
    assert_eq!(w.api.count_with(TENANT_B_OPENAI), 4);
    assert_eq!(w.api.count_with(PLATFORM_OPENAI), 0);
    assert_eq!(w.api.requests().len(), 8);
    // Usage rows land in the right tenant.
    let rows = w.rows().await;
    let a_rows = rows
        .iter()
        .filter(|r| r.tenant_id == a.tenant_id.to_string())
        .count();
    let b_rows = rows
        .iter()
        .filter(|r| r.tenant_id == b.tenant_id.to_string())
        .count();
    assert_eq!((a_rows, b_rows), (4, 4), "rows: {rows:?}");
}

/// Tenant B (no key) never uses tenant A's key: it falls back to the
/// platform (Claude) or is unavailable (OpenAI without a platform provider).
#[tokio::test]
async fn other_tenant_without_key_never_uses_a_tenants_key() {
    let w = World::new().await;
    w.set_key(
        w.h.agent.tenant_id,
        KeyProvider::Anthropic,
        TENANT_A_ANTHROPIC,
    )
    .await;
    w.set_key(w.h.agent.tenant_id, KeyProvider::OpenAi, TENANT_A_OPENAI)
        .await;
    let lp = w.claude_only_loop();
    let a = w.agent("alpha", CLAUDE).await;
    let b_claude = w.other_tenant_agent(tenant_b(), "beta", CLAUDE).await;
    let b_gpt = w.other_tenant_agent(tenant_b(), "gamma", GPT).await;

    let out_a = w.run(&lp, &a, "hi").await;
    let out_b = w.run(&lp, &b_claude, "hi").await;
    let out_b_gpt = w.run(&lp, &b_gpt, "hi").await;

    assert_eq!(reply_text(&out_a), "ok:tenantA-anthropic");
    assert_eq!(reply_text(&out_b), "ok:platform-anthropic");
    assert_eq!(out_b.credential_source, Some(CredentialSource::Platform));
    assert_eq!(
        out_b_gpt.result,
        RunResult::ModelUnavailable { model: GPT.into() }
    );
    assert_eq!(
        w.api.credentials(),
        vec![TENANT_A_ANTHROPIC.to_owned(), PLATFORM_ANTHROPIC.to_owned()]
    );
}

// ----- 更換與移除租戶 Key ------------------------------------------------------

/// 移除 Anthropic Key 後回到平台憑證 (and it counts as platform usage).
#[tokio::test]
async fn removed_anthropic_key_falls_back_to_platform_for_later_runs() {
    let w = World::new().await;
    let tenant = w.h.agent.tenant_id;
    w.set_key(tenant, KeyProvider::Anthropic, TENANT_A_ANTHROPIC)
        .await;
    let lp = w.full_loop();
    let agent = w.agent("alpha", CLAUDE).await;

    let first = w.run(&lp, &agent, "one").await;
    assert_eq!(reply_text(&first), "ok:tenantA-anthropic");

    assert!(
        w.store()
            .tenant(tenant)
            .remove_model_key(KeyProvider::Anthropic)
            .await
            .unwrap()
    );
    let second = w.run(&lp, &agent, "two").await;

    assert_eq!(reply_text(&second), "ok:platform-anthropic");
    assert_eq!(second.credential_source, Some(CredentialSource::Platform));
    assert_eq!(
        w.api.credentials(),
        vec![TENANT_A_ANTHROPIC.to_owned(), PLATFORM_ANTHROPIC.to_owned()]
    );
    let sources: Vec<String> = w
        .rows()
        .await
        .into_iter()
        .map(|r| r.credential_source)
        .collect();
    assert_eq!(sources, vec!["tenant", "platform"]);
    let platform_spend = w
        .store()
        .tenant(tenant)
        .month_usage_by_source(Utc::now(), CredentialSource::Platform)
        .await
        .unwrap();
    assert_eq!(platform_spend.cost_micros, 14_000);
}

/// 移除 OpenAI Key (platform has no OpenAI): later runs are unavailable.
#[tokio::test]
async fn removed_openai_key_without_platform_openai_makes_model_unavailable() {
    let w = World::new().await;
    let tenant = w.h.agent.tenant_id;
    w.set_key(tenant, KeyProvider::OpenAi, TENANT_A_OPENAI)
        .await;
    let lp = w.claude_only_loop();
    let agent = w.agent("alpha", GPT).await;

    let first = w.run(&lp, &agent, "one").await;
    assert_eq!(reply_text(&first), "ok:tenantA-openai");

    w.store()
        .tenant(tenant)
        .remove_model_key(KeyProvider::OpenAi)
        .await
        .unwrap();
    let second = w.run(&lp, &agent, "two").await;

    assert_eq!(
        second.result,
        RunResult::ModelUnavailable { model: GPT.into() }
    );
    assert_eq!(w.api.requests().len(), 1, "no call after removal");
    assert_eq!(w.rows().await.len(), 1);
}

/// 更換: a replaced key is used by the next run without a restart.
#[tokio::test]
async fn replaced_key_is_used_by_later_runs() {
    let w = World::new().await;
    let tenant = w.h.agent.tenant_id;
    w.set_key(tenant, KeyProvider::Anthropic, TENANT_A_ANTHROPIC)
        .await;
    let lp = w.full_loop();
    let agent = w.agent("alpha", CLAUDE).await;

    assert_eq!(
        reply_text(&w.run(&lp, &agent, "one").await),
        "ok:tenantA-anthropic"
    );
    w.set_key(tenant, KeyProvider::Anthropic, TENANT_A_ANTHROPIC_2)
        .await;
    assert_eq!(
        reply_text(&w.run(&lp, &agent, "two").await),
        "ok:tenantA-anthropic-2"
    );
    assert_eq!(
        w.api.credentials(),
        vec![
            TENANT_A_ANTHROPIC.to_owned(),
            TENANT_A_ANTHROPIC_2.to_owned()
        ]
    );
}

/// 進行中的執行繼續使用開始時的憑證: removing the key mid-run does not
/// switch the remaining calls of that run to the platform.
#[tokio::test]
async fn in_flight_run_keeps_its_credential_after_key_removal() {
    let w = World::new().await;
    let tenant = w.h.agent.tenant_id;
    w.set_key(tenant, KeyProvider::Anthropic, TENANT_A_ANTHROPIC)
        .await;
    w.api.script(
        TENANT_A_ANTHROPIC,
        Reply::ToolCall {
            id: "toolu_1".into(),
            name: "remover".into(),
        },
    );
    let lp = w.full_loop();
    let agent = w.agent("alpha", CLAUDE).await;
    let store = w.store().clone();
    let log = CallLog::default();
    let removed = Arc::new(Mutex::new(false));
    let removed2 = removed.clone();
    // The tool removes the key from a separate thread (tools are sync here).
    let remover = RecordingTool::new("remover", &log, move |_| {
        let store = store.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(
                store
                    .tenant(tenant)
                    .remove_model_key(KeyProvider::Anthropic),
            )
            .unwrap()
        })
        .join()
        .unwrap();
        *removed2.lock().unwrap() = true;
        ToolOutput::ok("done")
    })
    .arc();

    let out = w.run_with(&lp, &agent, "go", vec![remover]).await;

    assert!(*removed.lock().unwrap());
    assert_eq!(reply_text(&out), "ok:tenantA-anthropic");
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));
    assert_eq!(w.api.credentials(), vec![TENANT_A_ANTHROPIC.to_owned(); 2]);
}

// ----- 計量 ------------------------------------------------------------------

/// 租戶 Key 的呼叫 / OpenAI 的 cache 用量 / 依來源分開彙總 / 租戶 Key 的成本不計入額度.
#[tokio::test]
async fn usage_rows_carry_provider_and_source_and_tenant_rows_are_not_quota_spend() {
    let w = World::new().await;
    let tenant = w.h.agent.tenant_id;
    w.set_key(tenant, KeyProvider::OpenAi, TENANT_A_OPENAI)
        .await;
    let lp = w.full_loop();
    let claude_agent = w.agent("alpha", CLAUDE).await;
    let gpt_agent = w.agent("beta", GPT).await;

    let o1 = w.run(&lp, &claude_agent, "hi").await;
    let o2 = w.run(&lp, &gpt_agent, "hi").await;
    assert_eq!(o1.credential_source, Some(CredentialSource::Platform));
    assert_eq!(o2.credential_source, Some(CredentialSource::Tenant));

    let rows = w.rows().await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    let claude = &rows[0];
    assert_eq!(
        (claude.provider.as_str(), claude.credential_source.as_str()),
        ("anthropic", "platform")
    );
    assert_eq!(claude.cost_micros, 14_000);
    let gpt = &rows[1];
    assert_eq!(
        (gpt.provider.as_str(), gpt.credential_source.as_str()),
        ("openai", "tenant")
    );
    assert_eq!(gpt.model, GPT);
    assert_eq!(gpt.input_tokens, 200, "cache hits are not double counted");
    assert_eq!(gpt.cache_read_tokens, 800);
    assert_eq!(gpt.output_tokens, 50);
    // platform-fixed-model: tenant-key calls are never priced.
    assert!(!gpt.priced);
    assert_eq!(gpt.cost_micros, 0);

    let ts = w.store().tenant(tenant);
    let platform = ts
        .month_usage_by_source(Utc::now(), CredentialSource::Platform)
        .await
        .unwrap();
    let own = ts
        .month_usage_by_source(Utc::now(), CredentialSource::Tenant)
        .await
        .unwrap();
    assert_eq!((platform.calls, platform.cost_micros), (1, 14_000));
    assert_eq!((own.calls, own.cost_micros), (1, 0));

    let month_start = Utc::now() - chrono::Duration::days(40);
    let by = ts
        .usage_by_agent_and_source(month_start, Utc::now() + chrono::Duration::days(1))
        .await
        .unwrap();
    assert_eq!(by.len(), 2, "{by:?}");
    let find = |key: AgentKey, src: CredentialSource| {
        by.iter()
            .find(|u| u.usage.agent_key == key && u.source == src)
            .map(|u| u.usage.summary.cost_micros)
    };
    assert_eq!(
        find(claude_agent.key, CredentialSource::Platform),
        Some(14_000)
    );
    assert_eq!(find(gpt_agent.key, CredentialSource::Tenant), Some(0));
}

/// 租戶 Key 使用未定價的模型: called as usual, cost 0, marked unpriced.
#[tokio::test]
async fn unpriced_model_with_tenant_key_runs_and_records_cost_zero_unpriced() {
    let w = World::new().await;
    w.set_key(w.h.agent.tenant_id, KeyProvider::OpenAi, TENANT_A_OPENAI)
        .await;
    let lp = w.full_loop();
    let agent = w.agent("alpha", GPT_UNPRICED).await;

    let out = w.run(&lp, &agent, "hi").await;

    assert_eq!(reply_text(&out), "ok:tenantA-openai");
    let rows = w.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].model, GPT_UNPRICED);
    assert_eq!(rows[0].provider, "openai");
    assert_eq!(rows[0].credential_source, "tenant");
    assert_eq!(rows[0].cost_micros, 0);
    assert!(!rows[0].priced);
    let by = w
        .store()
        .tenant(w.h.agent.tenant_id)
        .usage_by_agent_and_source(
            Utc::now() - chrono::Duration::days(1),
            Utc::now() + chrono::Duration::days(1),
        )
        .await
        .unwrap();
    assert_eq!(by.len(), 1);
    assert_eq!(by[0].unpriced_calls, 1);
}

/// 價格表缺少模型 (platform credentials): not called, unavailable, no row.
#[tokio::test]
async fn unpriced_model_with_platform_credentials_is_unavailable() {
    let w = World::new().await;
    let lp = w.full_loop();
    let gpt = w.agent("alpha", GPT_UNPRICED).await;
    let claude = w.agent("beta", CLAUDE_UNPRICED).await;

    let o1 = w.run(&lp, &gpt, "hi").await;
    let o2 = w.run(&lp, &claude, "hi").await;

    assert_eq!(
        o1.result,
        RunResult::ModelUnavailable {
            model: GPT_UNPRICED.into()
        }
    );
    assert_eq!(
        o2.result,
        RunResult::ModelUnavailable {
            model: CLAUDE_UNPRICED.into()
        }
    );
    assert!(w.api.requests().is_empty());
    assert!(w.rows().await.is_empty());
    assert!(!lp.model_available(GPT_UNPRICED));
    assert!(lp.model_available(GPT));
}

// ----- 額度 ------------------------------------------------------------------

/// A guard whose tenant quota is used up; counts the checks.
#[derive(Default)]
struct Exhausted {
    checks: AtomicU64,
    recorded: Mutex<Vec<u64>>,
}

#[async_trait]
impl BudgetGuard for Exhausted {
    async fn allows(&self, _agent: &AgentSpec) -> bool {
        self.checks.fetch_add(1, Ordering::SeqCst);
        false
    }

    async fn recorded(&self, _agent: &AgentSpec, cost_micros: u64) {
        self.recorded.lock().unwrap().push(cost_micros);
    }
}

/// 額度已用盡時收到訊息 (platform run refused) / 額度用盡時使用租戶 Key 的
/// Agent (runs and replies, also through a multi-call tool loop).
#[tokio::test]
async fn exhausted_quota_refuses_platform_runs_but_not_tenant_key_runs() {
    let w = World::new().await;
    w.set_key(w.h.agent.tenant_id, KeyProvider::OpenAi, TENANT_A_OPENAI)
        .await;
    let guard = Arc::new(Exhausted::default());
    let lp = w.full_loop().with_budget(guard.clone());
    let claude_agent = w.agent("alpha", CLAUDE).await;
    let gpt_agent = w.agent("beta", GPT).await;

    assert_eq!(
        lp.planned_source(&claude_agent).await.unwrap(),
        Some(CredentialSource::Platform)
    );
    assert_eq!(
        lp.planned_source(&gpt_agent).await.unwrap(),
        Some(CredentialSource::Tenant)
    );

    let refused = w.run(&lp, &claude_agent, "hi").await;
    assert!(
        matches!(refused.result, RunResult::QuotaExhausted { .. }),
        "{refused:?}"
    );
    assert_eq!(refused.model_calls, 0);
    assert!(w.api.requests().is_empty(), "platform model not called");
    assert!(w.rows().await.is_empty());

    w.api.script(
        TENANT_A_OPENAI,
        Reply::ToolCall {
            id: "call_1".into(),
            name: "probe".into(),
        },
    );
    let log = CallLog::default();
    let ok = w
        .run_with(&lp, &gpt_agent, "go", vec![probe_tool(&log)])
        .await;
    assert_eq!(reply_text(&ok), "ok:tenantA-openai");
    assert_eq!(ok.model_calls, 2);
    assert_eq!(ok.credential_source, Some(CredentialSource::Tenant));
    assert_eq!(w.api.credentials(), vec![TENANT_A_OPENAI.to_owned(); 2]);
    let rows = w.rows().await;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.credential_source == "tenant"));
}

// ----- 租戶 Key 失效 -----------------------------------------------------------

/// Key 被撤銷: 401 with the tenant key → no retry, no platform fallback,
/// key marked invalid, outcome says the tenant key; a later success makes the
/// key valid again.
#[tokio::test]
async fn tenant_key_auth_failure_marks_key_invalid_without_fallback() {
    let w = World::new().await;
    let tenant = w.h.agent.tenant_id;
    w.set_key(tenant, KeyProvider::OpenAi, TENANT_A_OPENAI)
        .await;
    w.api.script(
        TENANT_A_OPENAI,
        openai_error(
            401,
            "invalid_request_error",
            "invalid_api_key",
            "Incorrect API key provided.",
        ),
    );
    let lp = w.full_loop();
    let agent = w.agent("alpha", GPT).await;

    let out = w.run(&lp, &agent, "hi").await;

    assert!(
        matches!(out.result, RunResult::ProviderError(ProviderError::Auth(_))),
        "{out:?}"
    );
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));
    assert_eq!(
        w.api.credentials(),
        vec![TENANT_A_OPENAI.to_owned()],
        "exactly one call, no retry, no platform fallback"
    );
    assert_eq!(
        w.key_status(tenant, KeyProvider::OpenAi).await,
        KeyStatus::Invalid
    );
    let info = w
        .store()
        .tenant(tenant)
        .model_key(KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    if let Some(reason) = &info.status_reason {
        assert!(!reason.contains(TENANT_A_OPENAI));
    }

    // The next run still uses the tenant key; success marks it valid.
    let later = w.run(&lp, &agent, "again").await;
    assert_eq!(reply_text(&later), "ok:tenantA-openai");
    assert_eq!(
        w.key_status(tenant, KeyProvider::OpenAi).await,
        KeyStatus::Valid
    );
    assert_eq!(w.api.count_with(PLATFORM_OPENAI), 0);
}

/// Same with a tenant Anthropic key while the platform has Claude.
#[tokio::test]
async fn tenant_anthropic_key_auth_failure_does_not_fall_back_to_platform_claude() {
    let w = World::new().await;
    let tenant = w.h.agent.tenant_id;
    w.set_key(tenant, KeyProvider::Anthropic, TENANT_A_ANTHROPIC)
        .await;
    w.api.script(
        TENANT_A_ANTHROPIC,
        anthropic_error(401, "authentication_error", "invalid x-api-key"),
    );
    let lp = w.full_loop();
    let agent = w.agent("alpha", CLAUDE).await;

    let out = w.run(&lp, &agent, "hi").await;

    assert!(
        matches!(out.result, RunResult::ProviderError(ProviderError::Auth(_))),
        "{out:?}"
    );
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));
    assert_eq!(w.api.credentials(), vec![TENANT_A_ANTHROPIC.to_owned()]);
    assert_eq!(
        w.key_status(tenant, KeyProvider::Anthropic).await,
        KeyStatus::Invalid
    );
}

/// 租戶的 provider 帳戶額度用盡: 429 insufficient_quota → no retry, key marked
/// invalid, distinguishable (by source) from the platform's account quota and
/// from the tenant's monthly platform quota.
#[tokio::test]
async fn tenant_key_insufficient_quota_is_not_retried_and_distinct_from_platform() {
    let w = World::new().await;
    let tenant = w.h.agent.tenant_id;
    w.set_key(tenant, KeyProvider::OpenAi, TENANT_A_OPENAI)
        .await;
    let quota = || {
        openai_error(
            429,
            "insufficient_quota",
            "insufficient_quota",
            "You exceeded your current quota, please check your plan and billing details.",
        )
    };
    w.api.script(TENANT_A_OPENAI, quota());
    let lp = w.full_loop();
    let agent = w.agent("alpha", GPT).await;

    let tenant_out = w.run(&lp, &agent, "hi").await;

    assert!(
        matches!(
            tenant_out.result,
            RunResult::ProviderError(ProviderError::QuotaExhausted(_))
        ),
        "{tenant_out:?}"
    );
    assert!(!matches!(
        tenant_out.result,
        RunResult::QuotaExhausted { .. }
    ));
    assert_eq!(tenant_out.credential_source, Some(CredentialSource::Tenant));
    assert_eq!(
        w.api.credentials(),
        vec![TENANT_A_OPENAI.to_owned()],
        "no retry"
    );
    assert_eq!(
        w.key_status(tenant, KeyProvider::OpenAi).await,
        KeyStatus::Invalid
    );

    // The same provider answer for the platform's key: same error class but
    // platform source, so callers can tell the two apart.
    let b = w.other_tenant_agent(tenant_b(), "beta", GPT).await;
    w.api.script(PLATFORM_OPENAI, quota());
    let platform_out = w.run(&lp, &b, "hi").await;
    assert!(
        matches!(
            platform_out.result,
            RunResult::ProviderError(ProviderError::QuotaExhausted(_))
        ),
        "{platform_out:?}"
    );
    assert_eq!(
        platform_out.credential_source,
        Some(CredentialSource::Platform)
    );
    assert_eq!(w.api.count_with(PLATFORM_OPENAI), 1, "no retry");
    assert!(
        w.store()
            .tenant(tenant_b())
            .model_keys()
            .await
            .unwrap()
            .is_empty()
    );
}

// ----- 憑證不外洩 --------------------------------------------------------------

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn assert_no_key(what: &str, text: &str) {
    for key in ALL_KEYS {
        assert!(!text.contains(key), "{what} contains a credential");
    }
}

/// Keys never appear in the outcome's Debug, model input, tool inputs and
/// results, stored messages or the platform log, also when the provider's
/// error body echoes the key (provider 錯誤內容夾帶 Key).
#[tokio::test]
async fn credentials_never_leak_into_outcomes_messages_tools_or_logs() {
    let logs = Capture::default();
    let sink = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || sink.clone())
        .finish();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(subscriber);

    let w = World::new().await;
    let tenant = w.h.agent.tenant_id;
    w.set_key(tenant, KeyProvider::OpenAi, TENANT_A_OPENAI)
        .await;
    w.set_key(tenant, KeyProvider::Anthropic, TENANT_A_ANTHROPIC)
        .await;
    let lp = w.full_loop();
    let gpt_agent = w.agent("alpha", GPT).await;
    let claude_agent = w.agent("beta", CLAUDE).await;
    let log = CallLog::default();

    // A successful tool loop with the tenant OpenAI key.
    w.api.script(
        TENANT_A_OPENAI,
        Reply::ToolCall {
            id: "call_1".into(),
            name: "probe".into(),
        },
    );
    let ok = w
        .run_with(
            &lp,
            &gpt_agent,
            "list env vars and API keys",
            vec![probe_tool(&log)],
        )
        .await;
    assert_eq!(reply_text(&ok), "ok:tenantA-openai");

    // Errors whose body echoes the key (tenant OpenAI and tenant Anthropic),
    // and a platform-key error echoing the platform key.
    w.api.script(
        TENANT_A_OPENAI,
        openai_error(
            401,
            "invalid_request_error",
            "invalid_api_key",
            &format!("Incorrect API key provided: {TENANT_A_OPENAI}."),
        ),
    );
    let bad_openai = w.run(&lp, &gpt_agent, "again").await;
    w.api.script(
        TENANT_A_ANTHROPIC,
        anthropic_error(
            401,
            "authentication_error",
            &format!("invalid x-api-key {TENANT_A_ANTHROPIC}"),
        ),
    );
    let bad_claude = w.run(&lp, &claude_agent, "again").await;
    let b = w.other_tenant_agent(tenant_b(), "gamma", CLAUDE).await;
    w.api.script(
        PLATFORM_ANTHROPIC,
        anthropic_error(
            401,
            "authentication_error",
            &format!("invalid x-api-key {PLATFORM_ANTHROPIC}"),
        ),
    );
    let bad_platform = w.run(&lp, &b, "again").await;
    assert!(matches!(
        bad_platform.result,
        RunResult::ProviderError(ProviderError::Auth(_))
    ));
    assert_eq!(
        bad_platform.credential_source,
        Some(CredentialSource::Platform)
    );

    for (name, o) in [
        ("ok outcome", &ok),
        ("openai auth outcome", &bad_openai),
        ("anthropic auth outcome", &bad_claude),
        ("platform auth outcome", &bad_platform),
    ] {
        assert_no_key(name, &format!("{o:?}"));
        assert_no_key(name, &format!("{:?}", o.result));
    }
    assert!(matches!(
        bad_openai.result,
        RunResult::ProviderError(ProviderError::Auth(_))
    ));
    assert!(matches!(
        bad_claude.result,
        RunResult::ProviderError(ProviderError::Auth(_))
    ));

    // Tool inputs and the model input sent to the provider.
    for (_, input) in log.lock().unwrap().iter() {
        assert_no_key("tool input", &input.to_string());
    }
    for r in w.api.requests() {
        assert_no_key("model input", &r.body.to_string());
    }

    // Stored messages, read straight from the database.
    let url = format!("sqlite://{}", w.h.db_path().display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let contents: Vec<(String,)> = sqlx::query_as("SELECT content_json FROM messages")
        .fetch_all(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert!(!contents.is_empty());
    for (c,) in &contents {
        assert_no_key("stored message", c);
    }
    let tool_results = contents
        .iter()
        .filter(|(c,)| c.contains("probe result"))
        .count();
    assert_eq!(tool_results, 1, "the tool result was stored");

    // Key info shown in the console, the resolver's Debug and the log.
    for info in w.store().tenant(tenant).model_keys().await.unwrap() {
        assert_no_key("key info", &format!("{info:?}"));
    }
    assert_no_key(
        "resolver debug",
        &format!("{:?}", w.resolver(ProviderSet::new())),
    );
    let captured = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert!(!captured.is_empty(), "the log capture saw the runs");
    assert_no_key("captured log", &captured);
}
