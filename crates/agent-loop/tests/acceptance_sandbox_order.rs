//! gdrive-binary-files D3: tools that use the sandbox run one after another
//! in the order the model called them, while platform tools of the same
//! response run concurrently. `gdrive_upload_file` and
//! `gdrive_download_file` use the sandbox (asserted in the connector's own
//! tests), so "bash writes a file, then upload it" in one response always
//! uploads the finished file.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_agent_loop::RunResult;
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_core::tool::{Tool, ToolContext, ToolFatal, ToolOutput};
use async_trait::async_trait;
use common::*;
use serde_json::{Value, json};

type Events = Arc<Mutex<Vec<(String, &'static str, Instant)>>>;

struct Timed {
    name: &'static str,
    sandbox: bool,
    delay: Duration,
    events: Events,
}

#[async_trait]
impl Tool for Timed {
    fn name(&self) -> &str {
        self.name
    }

    fn definition(&self) -> Value {
        json!({ "name": self.name, "description": "timed", "input_schema": { "type": "object" } })
    }

    fn uses_sandbox(&self) -> bool {
        self.sandbox
    }

    async fn call(&self, _ctx: &ToolContext<'_>, _input: Value) -> Result<ToolOutput, ToolFatal> {
        self.events
            .lock()
            .unwrap()
            .push((self.name.into(), "start", Instant::now()));
        tokio::time::sleep(self.delay).await;
        self.events
            .lock()
            .unwrap()
            .push((self.name.into(), "end", Instant::now()));
        Ok(ToolOutput::ok(self.name))
    }
}

fn at(events: &Events, name: &str, what: &str) -> Instant {
    events
        .lock()
        .unwrap()
        .iter()
        .find(|(n, w, _)| n == name && *w == what)
        .unwrap_or_else(|| panic!("no {what} of {name}"))
        .2
}

#[tokio::test]
async fn upload_after_bash_in_one_response_runs_after_bash_finished() {
    let h = Harness::new().await;
    let events: Events = Arc::default();
    let tool = |name, sandbox, ms| -> Arc<dyn Tool> {
        Arc::new(Timed {
            name,
            sandbox,
            delay: Duration::from_millis(ms),
            events: events.clone(),
        })
    };
    h.provider.push_response(tool_use_response(&[
        ("b", "bash_like", json!({})),
        (
            "u",
            "gdrive_upload_file",
            json!({ "path": "/workspace/o.xlsx" }),
        ),
        ("l", "gdrive_list_files", json!({})),
    ]));
    h.provider.push_response(text_response("done"));
    let out = h
        .run(
            "u",
            "make the order sheet and upload it",
            vec![
                tool("bash_like", true, 300),
                tool("gdrive_upload_file", true, 10),
                tool("gdrive_list_files", false, 10),
            ],
        )
        .await;
    assert!(
        matches!(out.result, RunResult::Reply { .. }),
        "{:?}",
        out.result
    );
    assert!(
        at(&events, "gdrive_upload_file", "start") >= at(&events, "bash_like", "end"),
        "the upload started before the command that writes the file finished"
    );
    assert!(
        at(&events, "gdrive_list_files", "start") < at(&events, "bash_like", "end"),
        "platform tools still run concurrently"
    );
    let results = last_tool_results(&h.provider.requests()[1]);
    let ids: Vec<_> = results.iter().map(|r| r["tool_use_id"].clone()).collect();
    assert_eq!(ids, ["b", "u", "l"], "results in call order");
}
