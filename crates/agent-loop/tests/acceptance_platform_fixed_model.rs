//! Blind acceptance tests (platform-fixed-model) at the loop level: which
//! model, effort and credentials a run uses, and what the usage record says.
//!
//! Derived from the delta specs model-provider (平台指定模型與 effort, 平台層
//! provider 設定, Agent 指定模型與參數), tenant-model-credentials (執行時的憑證
//! 選擇, 更換與移除租戶 Key) and usage-metering (每次模型呼叫都計量, 依價格表
//! 計算成本).
//!
//! The real `AnthropicProvider` / `OpenAiProvider` talk to a local axum fake
//! that records each request's credential and body. All keys are fake.

// The fake API (shared shape with acceptance_byok_loop) has unused helpers.
#![allow(dead_code)]

mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response};
use agents_agent_loop::{
    AgentLoop, ConversationTarget, MessageContext, Pricing, ProviderResolver, RunInput, RunOutcome,
    RunResult, TenantKeyResolver,
};
use agents_core::PlatformModel;
use agents_core::agent::Effort;
use agents_core::config::{PricingEntry, ProviderKind as PriceKind};
use agents_core::sandbox::ToolSandbox;
use agents_core::testing::agent_spec;
use agents_core::tool::{Tool, ToolOutput};
use agents_core::{AgentSpec, RunId, TenantId};
use agents_model::{
    AnthropicProvider, ModelProvider, OpenAiProvider, ProviderKind, ProviderSet, RetryPolicy,
};
use agents_store::{CredentialSource, KeyProvider, MasterKey, NewModelKey, SecretString, Store};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use axum::routing::post;
use serde_json::{Value, json};

use common::{CallLog, Harness, RecordingTool};

const PLATFORM_ANTHROPIC: &str = "sk-ant-test-FAKE-platform-0123456789abcdef";
const PLATFORM_OPENAI: &str = "sk-test-FAKE-platform-openai-0123456789abcdef";
const TENANT_A_ANTHROPIC: &str = "sk-ant-test-FAKE-tenantA-0123456789abcdef";
const TENANT_A_OPENAI: &str = "sk-test-FAKE-tenantA-openai-0123456789abcdef";

fn label(key: &str) -> &'static str {
    match key {
        PLATFORM_ANTHROPIC => "platform-anthropic",
        PLATFORM_OPENAI => "platform-openai",
        TENANT_A_ANTHROPIC => "tenantA-anthropic",
        TENANT_A_OPENAI => "tenantA-openai",
        _ => "unknown",
    }
}

/// What agents save in these tests (never the platform model).
const CLAUDE: &str = "claude-opus-5-5";
const GPT: &str = "gpt-6.1-sol";
/// The platform model.
const PLATFORM: &str = "claude-sonnet-5";
const HAIKU: &str = "claude-haiku-5-5";

const MASTER: &str = "KioqKioqKioqKioqKioqKioqKioqKioqKioqKioqKio=";

fn master() -> MasterKey {
    MasterKey::from_base64(MASTER).unwrap()
}

fn platform_model(model: &str, effort: Effort) -> PlatformModel {
    PlatformModel {
        model: model.into(),
        effort,
    }
}

/// The platform price table: only the platform model ($4 / $20 per Mtok).
fn platform_pricing(kind: PriceKind, model: &str) -> Pricing {
    Pricing::new(vec![PricingEntry {
        provider: kind,
        model: model.into(),
        input_per_mtok_micros: 4_000_000,
        output_per_mtok_micros: 20_000_000,
        cache_write_per_mtok_micros: 0,
        cache_read_per_mtok_micros: 0,
    }])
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

    fn tenant(&self) -> TenantId {
        self.h.agent.tenant_id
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

    fn resolver(&self, platform: ProviderSet) -> Arc<dyn ProviderResolver> {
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

    /// The production shape: platform provider = Anthropic API (Claude
    /// only), platform model `claude-sonnet-5` / effort medium, the price
    /// table holds only the platform model.
    fn platform_loop(&self) -> AgentLoop {
        AgentLoop::with_resolver(
            self.resolver(ProviderSet::single(self.platform_anthropic())),
            self.store().clone(),
            platform_pricing(PriceKind::Anthropic, PLATFORM),
            self.h.limits,
        )
        .with_platform_model(platform_model(PLATFORM, Effort::Medium))
    }

    async fn set_key(&self, provider: KeyProvider, key: &str) {
        self.store()
            .tenant(self.tenant())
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

    async fn remove_key(&self, provider: KeyProvider) {
        assert!(
            self.store()
                .tenant(self.tenant())
                .remove_model_key(provider)
                .await
                .unwrap()
        );
    }

    async fn agent(&self, slug: &str, model: &str, effort: Effort) -> AgentSpec {
        let mut a = agent_spec(slug);
        a.model = model.into();
        a.effort = effort;
        self.h.register(&a).await;
        a
    }

    /// The model and effort saved for `agent` in the store.
    async fn saved(&self, agent: &AgentSpec) -> (String, Effort) {
        let r = self
            .store()
            .tenant(self.tenant())
            .agent_record(agent.key)
            .await
            .unwrap()
            .expect("agent saved");
        (r.definition.model, r.definition.effort)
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
            "SELECT run_id, provider, model, credential_source, input_tokens,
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
    run_id: String,
    provider: String,
    model: String,
    credential_source: String,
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

fn probe_tool(log: &CallLog) -> Arc<dyn Tool> {
    RecordingTool::new("probe", log, |_| {
        ToolOutput::ok("probe result: nothing found")
    })
    .arc()
}

/// `output_config.effort` of an Anthropic request body.
fn anthropic_effort(body: &Value) -> Option<&str> {
    body["output_config"]["effort"].as_str()
}

/// `reasoning.effort` of an OpenAI Responses request body.
fn openai_effort(body: &Value) -> Option<&str> {
    body["reasoning"]["effort"].as_str()
}

// ----- 平台指定模型與 effort / Agent 設定被忽略 ---------------------------------

/// model-provider "Agent 設定被忽略" + usage-metering "紀錄實際使用的模型" /
/// "計算成本" / "多輪工具呼叫": without an Anthropic key an agent saved with
/// `claude-opus-5-5` / `max` runs every call on `claude-sonnet-5` / `medium`
/// with platform credentials; every call has a usage row naming the
/// platform model, priced with the platform model's price.
#[tokio::test]
async fn without_key_every_call_uses_platform_model_and_effort() {
    let w = World::new().await;
    let lp = w.platform_loop();
    let agent = w.agent("alpha", CLAUDE, Effort::Max).await;
    w.api.script(
        PLATFORM_ANTHROPIC,
        Reply::ToolCall {
            id: "toolu_1".into(),
            name: "probe".into(),
        },
    );
    let log = CallLog::default();

    let out = w
        .run_with(&lp, &agent, "look it up", vec![probe_tool(&log)])
        .await;

    assert_eq!(reply_text(&out), "ok:platform-anthropic");
    assert_eq!(out.credential_source, Some(CredentialSource::Platform));
    let reqs = w.api.requests();
    assert_eq!(reqs.len(), 2, "tool call + final answer");
    for r in &reqs {
        assert_eq!(r.path, "/v1/messages");
        assert_eq!(r.credential.as_deref(), Some(PLATFORM_ANTHROPIC));
        assert_eq!(r.body["model"], PLATFORM, "platform model, not the agent's");
        assert_eq!(anthropic_effort(&r.body), Some("medium"), "platform effort");
    }
    let rows = w.rows().await;
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_eq!(row.model, PLATFORM, "usage names the model actually used");
        assert_eq!(row.credential_source, "platform");
        assert_eq!(row.provider, "anthropic");
        // 1000 input * $4/M + 500 output * $20/M = 0.014 USD
        assert_eq!(row.cost_micros, 14_000);
    }
    assert_eq!(rows[0].run_id, rows[1].run_id, "same run");
    // The agent's saved choice is untouched.
    assert_eq!(w.saved(&agent).await, (CLAUDE.to_owned(), Effort::Max));
}

/// model-provider "設定平台模型" (Bedrock): platform runs go to Bedrock with
/// the platform model and effort.
#[tokio::test]
async fn bedrock_platform_receives_platform_model_and_effort() {
    let w = World::new().await;
    let bedrock = FakeProvider::with_kind(ProviderKind::Bedrock);
    bedrock.push_response(text_response("from bedrock"));
    let lp = AgentLoop::with_resolver(
        w.resolver(ProviderSet::single(Arc::new(bedrock.clone()))),
        w.store().clone(),
        platform_pricing(PriceKind::Bedrock, PLATFORM),
        w.h.limits,
    )
    .with_platform_model(platform_model(PLATFORM, Effort::Medium));
    let agent = w.agent("alpha", CLAUDE, Effort::High).await;

    let out = w.run(&lp, &agent, "hello").await;

    assert_eq!(reply_text(&out), "from bedrock");
    let reqs = bedrock.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].model, PLATFORM);
    assert_eq!(reqs[0].effort.as_deref(), Some("medium"));
    let rows = w.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].provider, "bedrock");
    assert_eq!(rows[0].model, PLATFORM);
    assert!(w.api.requests().is_empty(), "no Anthropic API call");
}

/// model-provider "營運者移除了某模型的價格": the operator switches the
/// platform model to `claude-haiku-5-5`; platform runs use it without any
/// agent change.
#[tokio::test]
async fn operator_switching_platform_model_applies_to_all_platform_runs() {
    let w = World::new().await;
    let lp = AgentLoop::with_resolver(
        w.resolver(ProviderSet::single(w.platform_anthropic())),
        w.store().clone(),
        platform_pricing(PriceKind::Anthropic, HAIKU),
        w.h.limits,
    )
    .with_platform_model(platform_model(HAIKU, Effort::Low));
    let agent = w.agent("alpha", PLATFORM, Effort::Medium).await;

    let out = w.run(&lp, &agent, "hello").await;

    assert_eq!(reply_text(&out), "ok:platform-anthropic");
    let reqs = w.api.requests();
    assert_eq!(reqs[0].body["model"], HAIKU);
    assert_eq!(anthropic_effort(&reqs[0].body), Some("low"));
    let rows = w.rows().await;
    assert_eq!(rows[0].model, HAIKU);
    assert_eq!(rows[0].cost_micros, 14_000);
}

// ----- 執行時的憑證選擇 --------------------------------------------------------

/// tenant-model-credentials "租戶有 Anthropic Key" + usage-metering: with a
/// tenant Anthropic key the agent's own model and effort are used and the
/// usage row costs 0 (no price for `claude-opus-5-5` is needed).
#[tokio::test]
async fn tenant_anthropic_key_uses_agent_model_effort_and_costs_zero() {
    let w = World::new().await;
    w.set_key(KeyProvider::Anthropic, TENANT_A_ANTHROPIC).await;
    let lp = w.platform_loop();
    let agent = w.agent("alpha", CLAUDE, Effort::High).await;

    let out = w.run(&lp, &agent, "hello").await;

    assert_eq!(reply_text(&out), "ok:tenantA-anthropic");
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));
    let reqs = w.api.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].credential.as_deref(), Some(TENANT_A_ANTHROPIC));
    assert_eq!(reqs[0].body["model"], CLAUDE);
    assert_eq!(anthropic_effort(&reqs[0].body), Some("high"));
    let rows = w.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].model, CLAUDE);
    assert_eq!(rows[0].credential_source, "tenant");
    assert_eq!(rows[0].cost_micros, 0);
}

/// tenant-model-credentials "只有另一個家族的 Key": only an OpenAI key, agent
/// saved with a Claude model → platform credentials, platform model and
/// effort; the tenant's OpenAI key is not used.
#[tokio::test]
async fn only_other_family_key_runs_on_platform_credentials() {
    let w = World::new().await;
    w.set_key(KeyProvider::OpenAi, TENANT_A_OPENAI).await;
    let lp = w.platform_loop();
    let agent = w.agent("alpha", CLAUDE, Effort::Xhigh).await;

    let out = w.run(&lp, &agent, "hello").await;

    assert_eq!(reply_text(&out), "ok:platform-anthropic");
    assert_eq!(out.credential_source, Some(CredentialSource::Platform));
    assert_eq!(w.api.count_with(TENANT_A_OPENAI), 0);
    let reqs = w.api.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, "/v1/messages");
    assert_eq!(reqs[0].body["model"], PLATFORM);
    assert_eq!(anthropic_effort(&reqs[0].body), Some("medium"));
    let rows = w.rows().await;
    assert_eq!(rows[0].model, PLATFORM);
    assert_eq!(rows[0].credential_source, "platform");
}

/// tenant-model-credentials "兩邊都沒有 OpenAI 憑證" + usage-metering "價格表
/// 缺少模型": an agent saved with an OpenAI model and no OpenAI key runs on
/// the platform model, it is not "model unavailable".
#[tokio::test]
async fn openai_agent_without_openai_key_runs_on_platform_model() {
    let w = World::new().await;
    let lp = w.platform_loop();
    let agent = w.agent("alpha", GPT, Effort::High).await;

    let out = w.run(&lp, &agent, "hello").await;

    assert_eq!(reply_text(&out), "ok:platform-anthropic");
    assert_eq!(out.credential_source, Some(CredentialSource::Platform));
    let reqs = w.api.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, "/v1/messages");
    assert_eq!(reqs[0].body["model"], PLATFORM);
    assert_eq!(anthropic_effort(&reqs[0].body), Some("medium"));
    let rows = w.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].model, PLATFORM);
    assert_eq!(rows[0].cost_micros, 14_000);
}

/// model-provider "同時設定 OpenAI": even if the platform had OpenAI
/// credentials, an OpenAI agent of a tenant without an OpenAI key runs on
/// the platform model; OpenAI is not called with the platform's key.
#[tokio::test]
async fn platform_openai_credentials_are_never_used() {
    let w = World::new().await;
    let lp = AgentLoop::with_resolver(
        w.resolver(
            ProviderSet::new()
                .with(w.platform_anthropic())
                .with(w.platform_openai()),
        ),
        w.store().clone(),
        platform_pricing(PriceKind::Anthropic, PLATFORM),
        w.h.limits,
    )
    .with_platform_model(platform_model(PLATFORM, Effort::Medium));
    let agent = w.agent("alpha", GPT, Effort::High).await;

    let out = w.run(&lp, &agent, "hello").await;

    assert_eq!(reply_text(&out), "ok:platform-anthropic");
    assert_eq!(
        w.api.count_with(PLATFORM_OPENAI),
        0,
        "no platform OpenAI call"
    );
    assert_eq!(w.api.requests()[0].body["model"], PLATFORM);
}

/// tenant-model-credentials 執行時的憑證選擇 "（包含 Agent 存的模型已不在目錄
/// 中）": a saved model the catalog no longer knows runs on the platform
/// model.
#[tokio::test]
async fn retired_saved_model_runs_on_platform_model() {
    let w = World::new().await;
    let lp = w.platform_loop();
    let agent = w.agent("alpha", "claude-retired-4", Effort::Max).await;

    let out = w.run(&lp, &agent, "hello").await;

    assert_eq!(reply_text(&out), "ok:platform-anthropic");
    let reqs = w.api.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].body["model"], PLATFORM);
    assert_eq!(anthropic_effort(&reqs[0].body), Some("medium"));
}

/// model-provider "OpenAI 模型的 effort" + usage-metering "租戶 Key 的呼叫" /
/// "OpenAI 的 cache 用量" / "租戶 Key 使用未定價的模型".
#[tokio::test]
async fn tenant_openai_key_uses_agent_model_effort_cost_zero() {
    let w = World::new().await;
    w.set_key(KeyProvider::OpenAi, TENANT_A_OPENAI).await;
    let lp = w.platform_loop();
    let agent = w.agent("alpha", GPT, Effort::High).await;

    let out = w.run(&lp, &agent, "hello").await;

    assert_eq!(reply_text(&out), "ok:tenantA-openai");
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));
    let reqs = w.api.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, "/v1/responses");
    assert_eq!(reqs[0].credential.as_deref(), Some(TENANT_A_OPENAI));
    assert_eq!(reqs[0].body["model"], GPT);
    assert_eq!(openai_effort(&reqs[0].body), Some("high"));
    let rows = w.rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].provider, "openai");
    assert_eq!(rows[0].model, GPT);
    assert_eq!(rows[0].credential_source, "tenant");
    assert_eq!(rows[0].input_tokens, 200);
    assert_eq!(rows[0].cache_read_tokens, 800);
    assert_eq!(rows[0].output_tokens, 50);
    assert_eq!(rows[0].cost_micros, 0);
}

// ----- 更換與移除租戶 Key ------------------------------------------------------

/// tenant-model-credentials "移除 OpenAI Key" + "重新登記 Key 後恢復 Agent 的
/// 模型": a conversation answered by `gpt-6.1-sol` on the tenant key (with a
/// tool call) continues on the platform Claude model once the key is
/// removed — the earlier question, tool result and answer are in the next
/// request — and registering a key again restores the agent's model and
/// effort.
#[tokio::test]
async fn openai_conversation_continues_on_platform_model_after_key_removal() {
    let w = World::new().await;
    w.set_key(KeyProvider::OpenAi, TENANT_A_OPENAI).await;
    let lp = w.platform_loop();
    let agent = w.agent("alpha", GPT, Effort::High).await;
    w.api.script(
        TENANT_A_OPENAI,
        Reply::ToolCall {
            id: "call_1".into(),
            name: "probe".into(),
        },
    );
    let log = CallLog::default();

    let first = w
        .run_with(&lp, &agent, "first question zebra", vec![probe_tool(&log)])
        .await;
    assert_eq!(reply_text(&first), "ok:tenantA-openai");
    assert_eq!(w.api.requests().len(), 2);

    // Key removed: the next run of the same conversation.
    w.remove_key(KeyProvider::OpenAi).await;
    let second = w
        .run_with(&lp, &agent, "second question yak", vec![probe_tool(&log)])
        .await;
    assert_eq!(reply_text(&second), "ok:platform-anthropic");
    assert_eq!(second.credential_source, Some(CredentialSource::Platform));
    assert_eq!(
        second.conversation_id, first.conversation_id,
        "same conversation"
    );
    let reqs = w.api.requests();
    assert_eq!(reqs.len(), 3);
    let r = &reqs[2];
    assert_eq!(r.path, "/v1/messages");
    assert_eq!(r.credential.as_deref(), Some(PLATFORM_ANTHROPIC));
    assert_eq!(r.body["model"], PLATFORM);
    assert_eq!(anthropic_effort(&r.body), Some("medium"));
    let msgs = r.body["messages"].to_string();
    assert!(
        msgs.contains("first question zebra"),
        "earlier question: {msgs}"
    );
    assert!(
        msgs.contains("probe result: nothing found"),
        "earlier tool result: {msgs}"
    );
    assert!(msgs.contains("ok:tenantA-openai"), "earlier answer: {msgs}");
    assert!(msgs.contains("second question yak"));

    // The agent keeps its saved model.
    assert_eq!(w.saved(&agent).await, (GPT.to_owned(), Effort::High));

    // Registered again: back to the agent's own model and effort.
    w.set_key(KeyProvider::OpenAi, TENANT_A_OPENAI).await;
    let third = w.run(&lp, &agent, "third question").await;
    assert_eq!(reply_text(&third), "ok:tenantA-openai");
    let reqs = w.api.requests();
    let r = reqs.last().unwrap();
    assert_eq!(r.path, "/v1/responses");
    assert_eq!(r.body["model"], GPT);
    assert_eq!(openai_effort(&r.body), Some("high"));
    let input = r.body["input"].to_string();
    assert!(
        input.contains("ok:platform-anthropic"),
        "Claude answer kept: {input}"
    );

    let rows = w.rows().await;
    let models: Vec<(&str, &str, i64)> = rows
        .iter()
        .map(|r| {
            (
                r.model.as_str(),
                r.credential_source.as_str(),
                r.cost_micros,
            )
        })
        .collect();
    assert_eq!(
        models,
        vec![
            (GPT, "tenant", 0),
            (GPT, "tenant", 0),
            (PLATFORM, "platform", 14_000),
            (GPT, "tenant", 0),
        ]
    );
}

/// tenant-model-credentials "移除 Anthropic Key 後回到平台憑證" + "重新登記 Key
/// 後恢復 Agent 的模型".
#[tokio::test]
async fn anthropic_key_removal_and_reregistration() {
    let w = World::new().await;
    w.set_key(KeyProvider::Anthropic, TENANT_A_ANTHROPIC).await;
    let lp = w.platform_loop();
    let agent = w.agent("alpha", CLAUDE, Effort::High).await;

    let out = w.run(&lp, &agent, "one").await;
    assert_eq!(reply_text(&out), "ok:tenantA-anthropic");

    w.remove_key(KeyProvider::Anthropic).await;
    let out = w.run(&lp, &agent, "two").await;
    assert_eq!(reply_text(&out), "ok:platform-anthropic");
    let r = w.api.requests().last().cloned().unwrap();
    assert_eq!(r.credential.as_deref(), Some(PLATFORM_ANTHROPIC));
    assert_eq!(r.body["model"], PLATFORM);
    assert_eq!(anthropic_effort(&r.body), Some("medium"));

    w.set_key(KeyProvider::Anthropic, TENANT_A_ANTHROPIC).await;
    let out = w.run(&lp, &agent, "three").await;
    assert_eq!(reply_text(&out), "ok:tenantA-anthropic");
    let r = w.api.requests().last().cloned().unwrap();
    assert_eq!(r.credential.as_deref(), Some(TENANT_A_ANTHROPIC));
    assert_eq!(r.body["model"], CLAUDE);
    assert_eq!(anthropic_effort(&r.body), Some("high"));

    let rows = w.rows().await;
    let costs: Vec<i64> = rows.iter().map(|r| r.cost_micros).collect();
    assert_eq!(costs, vec![0, 14_000, 0]);
}
