//! The OpenAI function schemas the built-in sandbox tools are offered under
//! (tenant-byok-providers design D2) match what the tool implementations
//! accept: every input built only from the schema's properties passes the
//! tool's validation and reaches the sandbox, and every property the schema
//! marks as required is required by the tool.

use std::sync::Arc;

use agents_agent_loop::tools::{BashTool, TextEditorTool};
use agents_core::testing::agent_spec;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_core::{AgentSpec, RunId};
use agents_model::openai_tool_definition;
use serde_json::{Map, Value, json};

struct Fx {
    fake: FakeToolSandbox,
    agent: AgentSpec,
    run_id: RunId,
    lazy: LazySandbox,
}

impl Fx {
    fn new() -> Self {
        let fake = FakeToolSandbox::new();
        let agent = agent_spec("openai-schema");
        let run_id = RunId::new();
        let lazy = LazySandbox::new(
            Arc::new(fake.clone()),
            agent.clone(),
            run_id,
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        Self {
            fake,
            agent,
            run_id,
            lazy,
        }
    }

    async fn call(&self, tool: &dyn Tool, input: Value) -> ToolOutput {
        // Enough scripted outputs for a read-modify-write command.
        for _ in 0..3 {
            self.fake.push_output(0, "line one\nline two\n");
        }
        let ctx = ToolContext {
            agent: &self.agent,
            run_id: self.run_id,
            conversation_id: None,
            sandbox: &self.lazy,
            max_result_bytes: 100 * 1024,
        };
        tool.call(&ctx, input).await.expect("no fatal error")
    }
}

fn schema(tool: &dyn Tool) -> Value {
    let f = openai_tool_definition(&tool.definition()).expect("convertible");
    assert_eq!(f["type"], "function");
    assert_eq!(f["name"], tool.name());
    assert_eq!(f["strict"], false);
    f["parameters"].clone()
}

fn assert_within_schema(schema: &Value, input: &Value) {
    let props = schema["properties"].as_object().unwrap();
    for k in input.as_object().unwrap().keys() {
        assert!(props.contains_key(k), "`{k}` is not in the schema");
    }
    for r in schema["required"].as_array().into_iter().flatten() {
        assert!(input.get(r.as_str().unwrap()).is_some(), "missing {r}");
    }
}

fn without(input: &Value, key: &str) -> Value {
    let mut m: Map<String, Value> = input.as_object().unwrap().clone();
    m.remove(key);
    Value::Object(m)
}

#[tokio::test]
async fn text_editor_schema_matches_implementation() {
    let s = schema(&TextEditorTool);
    let commands: Vec<&str> = s["properties"]["command"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    assert_eq!(commands, ["view", "create", "str_replace", "insert"]);

    // (input, keys the implementation requires for that command)
    let cases = [
        (
            json!({"command": "view", "path": "/workspace/a.txt"}),
            vec!["command", "path"],
        ),
        (
            json!({"command": "view", "path": "/workspace/a.txt", "view_range": [1, -1]}),
            vec!["command", "path"],
        ),
        (
            json!({"command": "create", "path": "/workspace/a.txt", "file_text": "hi\n"}),
            vec!["command", "path", "file_text"],
        ),
        (
            json!({"command": "str_replace", "path": "/workspace/a.txt", "old_str": "line one", "new_str": "line 1"}),
            vec!["command", "path", "old_str"],
        ),
        (
            json!({"command": "insert", "path": "/workspace/a.txt", "insert_line": 1, "insert_text": "x\n"}),
            vec!["command", "path", "insert_line", "insert_text"],
        ),
    ];
    for (input, required) in cases {
        assert_within_schema(&s, &input);
        let f = Fx::new();
        let out = f.call(&TextEditorTool, input.clone()).await;
        assert!(
            !out.content.contains("invalid input"),
            "{input}: {}",
            out.content
        );
        assert!(
            !f.fake.execs().is_empty(),
            "{input} did not reach the sandbox"
        );
        for key in required {
            let f = Fx::new();
            let out = f.call(&TextEditorTool, without(&input, key)).await;
            assert!(out.is_error, "{input} without {key} was accepted");
            assert!(f.fake.execs().is_empty());
        }
    }

    // The tool's absolute-path rule is stated in the schema description.
    assert!(
        s["properties"]["path"]["description"]
            .as_str()
            .unwrap()
            .contains("/workspace")
    );
}

#[tokio::test]
async fn bash_schema_matches_implementation() {
    let s = schema(&BashTool);
    let run = json!({"command": "ls /workspace"});
    assert_within_schema(&s, &run);
    let f = Fx::new();
    let out = f.call(&BashTool, run).await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(f.fake.execs().len(), 1);

    let restart = json!({"restart": true});
    assert_within_schema(&s, &restart);
    let f = Fx::new();
    let out = f.call(&BashTool, restart).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(f.fake.execs().is_empty());

    assert_eq!(s["properties"]["command"]["type"], "string");
    assert_eq!(s["properties"]["restart"]["type"], "boolean");
}
