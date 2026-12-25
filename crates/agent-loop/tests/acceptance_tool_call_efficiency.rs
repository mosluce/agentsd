//! Blind acceptance: tool-call-efficiency, platform prompt requirement.

use agents_agent_loop::prompt::{base_prompt, system_blocks};
use agents_core::testing::agent_spec;

// Scenario: 基本指示包含避免佔位指令
#[test]
fn base_prompt_discourages_placeholder_commands() {
    let p = base_prompt();
    for cmd in ["echo", "true", "sleep"] {
        assert!(p.contains(cmd), "missing {cmd}");
    }
    assert!(
        p.to_lowercase().contains("only"),
        "call tools only when needed"
    );
}

// Scenario: 基本指示說明時間來源
#[test]
fn base_prompt_explains_time_source() {
    let p = base_prompt();
    assert!(p.contains("date"), "mentions date");
    assert!(
        p.to_lowercase().contains("user message"),
        "time is in user message"
    );
}

// Scenario: 指示不含動態內容
#[test]
fn system_prompt_identical_across_runs() {
    let a = agent_spec("a");
    let s1 = serde_json::to_string(&system_blocks(&a)).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let s2 = serde_json::to_string(&system_blocks(&a)).unwrap();
    assert_eq!(s1, s2);
    assert!(s1.contains("echo") && s1.contains("sleep"));
}
