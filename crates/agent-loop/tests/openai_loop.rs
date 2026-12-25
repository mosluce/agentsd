//! tenant-byok-providers 3.5: an OpenAI model drives the complete tool loop
//! through the real `OpenAiProvider` against a local fake Responses API
//! server (model-provider "OpenAI provider": bash, file editing, schedule and
//! connector tools are called and answered; several calls in one response
//! are answered together), and a conversation started on Claude continues
//! on OpenAI ("更換模型家族後延續對話"). The sandbox is the fake tool
//! sandbox; `openai_loop_docker.rs` runs bash and the editor in a container.

mod common;

use std::sync::{Arc, Mutex};

use agents_agent_loop::testing::{FakeProvider, response, text_response};
use agents_agent_loop::tools::sandbox_tools;
use agents_agent_loop::{AgentLoop, PlatformResolver, Pricing, RunResult};
use agents_core::config::{PricingEntry, ProviderKind as ConfigKind};
use agents_core::tool::{Tool, ToolOutput};
use agents_model::{OpenAiProvider, ProviderSet, StopReason};
use agents_store::CredentialSource;
use common::openai::{
    FakeOpenAi, PLATFORM_OPENAI_KEY, call_outputs, function_call, input_items, message, reasoning,
};
use common::*;
use serde_json::{Value, json};

fn price(provider: ConfigKind, model: &str) -> PricingEntry {
    PricingEntry {
        provider,
        model: model.into(),
        input_per_mtok_micros: 1_000_000,
        output_per_mtok_micros: 5_000_000,
        cache_write_per_mtok_micros: 1_250_000,
        cache_read_per_mtok_micros: 100_000,
    }
}

fn openai(api: &FakeOpenAi) -> Arc<OpenAiProvider> {
    Arc::new(OpenAiProvider::new(PLATFORM_OPENAI_KEY.into()).with_base_url(api.base.clone()))
}

/// A stand-in for the schedule tool (`create_schedule`, same input shape as
/// the platform's schedule tooling).
fn schedule_tool(log: &CallLog) -> Arc<dyn Tool> {
    Arc::new(SchemaTool {
        name: "create_schedule",
        schema: json!({
            "type": "object",
            "properties": {
                "cron": {"type": "string"},
                "prompt": {"type": "string"},
                "timezone": {"type": "string"}
            },
            "required": ["cron", "prompt"]
        }),
        log: log.clone(),
        reply: "schedule proposed: every weekday at 09:00",
    })
}

/// A stand-in for a Drive connector tool (a platform tool, no sandbox).
fn drive_tool(log: &CallLog) -> Arc<dyn Tool> {
    Arc::new(SchemaTool {
        name: "drive_read_file",
        schema: json!({
            "type": "object",
            "properties": {"file_id": {"type": "string"}},
            "required": ["file_id"]
        }),
        log: log.clone(),
        reply: "Q3 plan: ship BYOK",
    })
}

struct SchemaTool {
    name: &'static str,
    schema: Value,
    log: CallLog,
    reply: &'static str,
}

#[async_trait::async_trait]
impl Tool for SchemaTool {
    fn name(&self) -> &str {
        self.name
    }

    fn definition(&self) -> Value {
        json!({"name": self.name, "description": format!("{} (test)", self.name),
            "input_schema": self.schema})
    }

    async fn call(
        &self,
        _ctx: &agents_core::tool::ToolContext<'_>,
        input: Value,
    ) -> Result<ToolOutput, agents_core::tool::ToolFatal> {
        self.log.lock().unwrap().push((self.name.to_owned(), input));
        Ok(ToolOutput::ok(self.reply))
    }
}

#[tokio::test]
async fn openai_model_runs_every_kind_of_tool() {
    let mut h = Harness::new().await;
    h.agent.model = "gpt-6.1-sol".into();
    let api = FakeOpenAi::start().await;
    let resolver = Arc::new(PlatformResolver::new(ProviderSet::single(openai(&api))));
    let lp = AgentLoop::with_resolver(
        resolver,
        h.store.clone(),
        Pricing::new(vec![price(ConfigKind::OpenAi, "gpt-6.1-sol")]),
        h.limits,
    );

    // Round 1: bash and the file editor in one response (with reasoning).
    api.push_output(vec![
        reasoning("gAAAA-encrypted-1"),
        function_call("c1", "bash", json!({"command": "ls /workspace"})),
        function_call(
            "c2",
            "str_replace_based_edit_tool",
            json!({"command": "view", "path": "/workspace/notes.md"}),
        ),
    ]);
    h.sandbox.push_output(0, "notes.md\n");
    h.sandbox.push_output(0, "file\nhello notes\n");
    // Round 2: the schedule tool and the Drive tool.
    api.push_output(vec![
        function_call(
            "c3",
            "create_schedule",
            json!({"cron": "0 9 * * 1-5", "prompt": "summarise notes"}),
        ),
        function_call("c4", "drive_read_file", json!({"file_id": "f-123"})),
    ]);
    api.push_output(vec![message("Summary: hello notes; Q3 plan: ship BYOK.")]);

    let log: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut tools = sandbox_tools();
    tools.push(schedule_tool(&log));
    tools.push(drive_tool(&log));
    let out = lp
        .run(h.input("o1", "read my notes and summarise", tools))
        .await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "Summary: hello notes; Q3 plan: ship BYOK.".into(),
            incomplete: false
        }
    );
    assert_eq!(out.model_calls, 3);
    assert_eq!(out.credential_source, Some(CredentialSource::Platform));

    let reqs = api.requests();
    assert_eq!(reqs.len(), 3);
    // Every tool is offered as a function tool with its own name.
    let names: Vec<&str> = reqs[0].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            assert_eq!(t["type"], "function", "{t}");
            t["name"].as_str().unwrap()
        })
        .collect();
    // (The registry offers tools sorted by name.)
    assert_eq!(
        names,
        [
            "bash",
            "create_schedule",
            "drive_read_file",
            "str_replace_based_edit_tool"
        ]
    );
    assert_eq!(reqs[0].body["store"], false);
    assert!(reqs[0].body.get("previous_response_id").is_none());

    // Both results of round 1 go back together in the next call, with the
    // reasoning item restored as is.
    let outputs = call_outputs(&reqs[1]);
    assert_eq!(outputs.len(), 2, "{outputs:?}");
    assert_eq!(outputs[0].0, "c1");
    assert!(outputs[0].1.contains("notes.md"), "{}", outputs[0].1);
    assert_eq!(outputs[1].0, "c2");
    assert!(outputs[1].1.contains("1\thello notes"), "{}", outputs[1].1);
    let items = input_items(&reqs[1]);
    assert!(
        items
            .iter()
            .any(|i| i["type"] == "reasoning" && i["encrypted_content"] == "gAAAA-encrypted-1"),
        "{items:?}"
    );
    // The full conversation is sent each time (no provider-side state).
    assert!(items.iter().any(|i| {
        i["role"] == "user"
            && i["content"]
                .to_string()
                .contains("read my notes and summarise")
    }));

    let outputs = call_outputs(&reqs[2]);
    // Round 1's results are resent with the full conversation.
    assert_eq!(outputs.len(), 4);
    assert_eq!(
        outputs[2..],
        [
            (
                "c3".to_owned(),
                "schedule proposed: every weekday at 09:00".to_owned()
            ),
            ("c4".to_owned(), "Q3 plan: ship BYOK".to_owned()),
        ]
    );
    // The platform tools got the model's arguments unchanged.
    let calls = log.lock().unwrap().clone();
    assert_eq!(
        calls,
        [
            (
                "create_schedule".to_owned(),
                json!({"cron": "0 9 * * 1-5", "prompt": "summarise notes"})
            ),
            ("drive_read_file".to_owned(), json!({"file_id": "f-123"})),
        ]
    );
    // bash and the editor ran in the run's sandbox.
    let execs = h.sandbox.execs();
    assert_eq!(execs.len(), 2);
    assert!(execs[0].request.argv.join(" ").contains("ls /workspace"));
    assert!(
        execs[1]
            .request
            .argv
            .iter()
            .any(|a| a == "/workspace/notes.md")
    );

    // History is stored Anthropic-shaped and stays valid.
    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);
    let rows = h.usage_rows().await;
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r.provider == "openai"));
    // 1000 input of which 800 cached: 200 input tokens per call.
    assert!(rows.iter().all(|r| r.input_tokens == 200));
}

#[tokio::test]
async fn conversation_started_on_claude_continues_on_openai() {
    let mut h = Harness::new().await;
    h.agent.model = "claude-sonnet-5-5".into();
    let api = FakeOpenAi::start().await;
    let claude = FakeProvider::new();
    let set = ProviderSet::single(Arc::new(claude.clone())).with(openai(&api));
    let lp = AgentLoop::with_resolver(
        Arc::new(PlatformResolver::new(set)),
        h.store.clone(),
        Pricing::new(vec![
            price(ConfigKind::Anthropic, "claude-sonnet-5-5"),
            price(ConfigKind::OpenAi, "gpt-6.1-terra"),
        ]),
        h.limits,
    );
    let log: CallLog = Arc::new(Mutex::new(Vec::new()));
    let lookup = RecordingTool::new("lookup", &log, |_| ToolOutput::ok("the answer is 42")).arc();

    // Claude: thinking + a tool call, then the reply.
    claude.push_response(response(
        vec![
            json!({"type": "thinking", "thinking": "let me look", "signature": "sig-claude"}),
            json!({"type": "tool_use", "id": "toolu_1", "name": "lookup", "input": {"arg": "q"}}),
        ],
        StopReason::ToolUse,
    ));
    claude.push_response(text_response("It is 42."));
    let first = lp
        .run(h.input("x1", "what is the answer?", vec![lookup.clone()]))
        .await;
    assert!(first.result.is_success(), "{:?}", first.result);

    // The agent switches to an OpenAI model; the user follows up.
    h.agent.model = "gpt-6.1-terra".into();
    api.push_text("Yes, 42 — from the lookup earlier.");
    let second = lp.run(h.input("x1", "are you sure?", vec![lookup])).await;
    assert_eq!(
        second.result,
        RunResult::Reply {
            text: "Yes, 42 — from the lookup earlier.".into(),
            incomplete: false
        }
    );
    assert_eq!(second.conversation_id, first.conversation_id);
    assert!(!second.context_lost);

    let reqs = api.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].body["model"], "gpt-6.1-terra");
    let items = input_items(&reqs[0]);
    let text = serde_json::to_string(&items).unwrap();
    assert!(text.contains("what is the answer?"), "{text}");
    assert!(text.contains("It is 42."), "{text}");
    assert!(text.contains("are you sure?"), "{text}");
    assert!(
        items.iter().any(|i| i["type"] == "function_call"
            && i["call_id"] == "toolu_1"
            && i["name"] == "lookup"),
        "{text}"
    );
    assert_eq!(
        call_outputs(&reqs[0]),
        [("toolu_1".to_owned(), "the answer is 42".to_owned())]
    );
    // Claude's thinking (and its signature) is not sent to OpenAI.
    assert!(!text.contains("sig-claude"), "{text}");
    assert!(!text.contains("let me look"), "{text}");
    // And the stored history keeps everything.
    let history = h.history(second.conversation_id.unwrap()).await;
    assert_history_valid(&history);
    assert!(
        serde_json::to_string(&history.iter().map(|m| &m.content).collect::<Vec<_>>())
            .unwrap()
            .contains("sig-claude")
    );
}
