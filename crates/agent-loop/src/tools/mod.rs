//! Sandbox tools (agent-tool-loop design D4/D7): the Anthropic-defined client
//! tools `bash` and `str_replace_based_edit_tool`, implemented on the
//! platform side as `docker exec` calls into the run's tool container.
//!
//! Both tools validate their input before touching the sandbox, so a call
//! with invalid parameters never starts a container; the container is started
//! by [`agents_core::tool::LazySandbox`] on the first valid call.

mod bash;
mod text_editor;

use std::sync::Arc;
use std::time::Duration;

use agents_core::tool::Tool;

pub use bash::BashTool;
pub use text_editor::TextEditorTool;

/// Note appended to a tool result that was cut to the result size limit.
pub const TRUNCATION_NOTE: &str = "[output truncated]";

/// The sandbox tools every agent gets: `bash` and
/// `str_replace_based_edit_tool`.
pub fn sandbox_tools() -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(BashTool), Arc::new(TextEditorTool)]
}

/// Cut `content` to at most `max_bytes` bytes (on a UTF-8 boundary) and
/// append [`TRUNCATION_NOTE`] when anything was cut or `already_truncated`
/// is set. The result never exceeds `max_bytes` unless `max_bytes` is
/// smaller than the note itself.
pub(crate) fn cap_output(mut content: String, max_bytes: usize, already_truncated: bool) -> String {
    let suffix = format!("\n{TRUNCATION_NOTE}");
    if content.len() <= max_bytes && !already_truncated {
        return content;
    }
    if content.len() + suffix.len() > max_bytes {
        let keep = floor_char_boundary(&content, max_bytes.saturating_sub(suffix.len()));
        content.truncate(keep);
    }
    content.push_str(&suffix);
    content
}

/// Largest index `<= index` that is a char boundary of `s`.
fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Human-readable duration for timeout messages ("120s", "1.5s").
pub(crate) fn fmt_secs(d: Duration) -> String {
    if d.subsec_millis() == 0 {
        format!("{}s", d.as_secs())
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    use agents_core::testing::agent_spec;
    use agents_core::testing_tool_sandbox::FakeToolSandbox;
    use agents_core::tool::{
        DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput,
    };
    use agents_core::{AgentSpec, RunId};

    /// A fake sandbox wrapped in a [`LazySandbox`] plus a context to call
    /// tools with.
    pub struct Fixture {
        pub fake: FakeToolSandbox,
        pub agent: AgentSpec,
        pub run_id: RunId,
        pub lazy: LazySandbox,
        pub max_bytes: usize,
    }

    impl Fixture {
        pub fn new() -> Self {
            Self::with_max_bytes(100 * 1024)
        }

        pub fn with_max_bytes(max_bytes: usize) -> Self {
            let fake = FakeToolSandbox::new();
            let agent = agent_spec("tools-test");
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
                max_bytes,
            }
        }

        pub fn ctx(&self) -> ToolContext<'_> {
            ToolContext {
                agent: &self.agent,
                run_id: self.run_id,
                conversation_id: None,
                sandbox: &self.lazy,
                max_result_bytes: self.max_bytes,
            }
        }

        /// Call `tool`, panicking on a fatal error.
        pub async fn call(&self, tool: &dyn Tool, input: serde_json::Value) -> ToolOutput {
            tool.call(&self.ctx(), input).await.expect("no fatal error")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_output_keeps_short_content() {
        assert_eq!(cap_output("abc".into(), 10, false), "abc");
    }

    #[test]
    fn cap_output_truncates_within_limit() {
        let out = cap_output("x".repeat(100), 50, false);
        assert!(out.len() <= 50, "{}", out.len());
        assert!(out.ends_with(TRUNCATION_NOTE));
        assert!(out.starts_with("xxx"));
    }

    #[test]
    fn cap_output_respects_char_boundaries() {
        let out = cap_output("é".repeat(100), 41, false);
        assert!(out.len() <= 41);
        assert!(out.ends_with(TRUNCATION_NOTE));
    }

    #[test]
    fn cap_output_notes_upstream_truncation() {
        let out = cap_output("abc".into(), 100, true);
        assert_eq!(out, format!("abc\n{TRUNCATION_NOTE}"));
    }

    #[test]
    fn fmt_secs_formats() {
        assert_eq!(fmt_secs(Duration::from_secs(120)), "120s");
        assert_eq!(fmt_secs(Duration::from_millis(1500)), "1.5s");
    }

    #[test]
    fn sandbox_tools_are_bash_and_editor() {
        let tools = sandbox_tools();
        let names: Vec<_> = tools.iter().map(|t| t.name().to_owned()).collect();
        assert_eq!(names, ["bash", "str_replace_based_edit_tool"]);
        assert!(tools.iter().all(|t| t.uses_sandbox()));
        for t in &tools {
            assert_eq!(t.definition()["name"], t.name());
        }
    }
}
