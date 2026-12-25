//! Blind acceptance tests (idle-warm-compaction), config side, from the
//! spec delta and design D5/D7 only:
//! - 閒置時預先壓縮: the operator can tune the timing and the minimum, or
//!   turn off only idle compaction; existing config files need no change.
//! - 長對話的上下文清理: thinking blocks are kept by default; the operator
//!   may limit them to the last N turns.

use agents_core::config::Config;

const BASE: &str = r#"
data_dir = "/var/lib/agents"
public_url = "https://agents.example.com"

[runtime_image]
image = "agents-tools:0.1.0"

[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
price.input_per_mtok_micros = 4000000
price.output_per_mtok_micros = 20000000
price.cache_write_per_mtok_micros = 5000000
price.cache_read_per_mtok_micros = 200000
"#;

fn with_compaction(body: &str) -> Result<Config, String> {
    Config::parse(&format!("{BASE}\n[model_provider.compaction]\n{body}\n"))
        .map_err(|e| e.to_string())
}

fn with_context_editing(body: &str) -> Result<Config, String> {
    Config::parse(&format!(
        "{BASE}\n[model_provider.context_editing]\n{body}\n"
    ))
    .map_err(|e| e.to_string())
}

// ================================================================ defaults

#[test]
fn existing_config_gets_idle_defaults_without_changes() {
    let c = Config::parse(BASE).unwrap();
    let k = &c.model_provider.compaction;
    assert!(k.enabled);
    assert!(k.idle_enabled, "idle compaction is on by default");
    assert_eq!(k.idle_after_secs, 240);
    assert_eq!(k.idle_apply_after_secs, 300);
    assert_eq!(k.idle_min_prompt_tokens, 40_000);
    // Threshold defaults unchanged (Non-Goal: no change to the trigger).
    assert_eq!(k.trigger_prompt_tokens, 50_000);
}

#[test]
fn existing_compaction_table_without_idle_fields_still_parses() {
    let c = with_compaction("enabled = true\ntrigger_prompt_tokens = 60000\nkeep_recent_runs = 1")
        .unwrap();
    let k = &c.model_provider.compaction;
    assert_eq!(k.trigger_prompt_tokens, 60_000);
    assert!(k.idle_enabled);
    assert_eq!(k.idle_after_secs, 240);
    assert_eq!(k.idle_apply_after_secs, 300);
    assert_eq!(k.idle_min_prompt_tokens, 40_000);
}

#[test]
fn thinking_blocks_are_kept_by_default() {
    let c = Config::parse(BASE).unwrap();
    assert!(c.model_provider.context_editing.enabled);
    assert_eq!(c.model_provider.context_editing.keep_thinking_turns, None);
    // An existing context_editing table without the field: also unset.
    let c = with_context_editing("enabled = true\nkeep_tool_uses = 5").unwrap();
    assert_eq!(c.model_provider.context_editing.keep_thinking_turns, None);
}

// ================================================================ operator settings

#[test]
fn operator_can_tune_idle_timing_and_minimum() {
    let c = with_compaction(
        "idle_after_secs = 200\nidle_apply_after_secs = 600\nidle_min_prompt_tokens = 30000",
    )
    .unwrap();
    let k = &c.model_provider.compaction;
    assert_eq!(k.idle_after_secs, 200);
    assert_eq!(k.idle_apply_after_secs, 600);
    assert_eq!(k.idle_min_prompt_tokens, 30_000);
    assert!(k.idle_enabled);
}

#[test]
fn operator_can_turn_off_only_idle_compaction() {
    let c = with_compaction("idle_enabled = false").unwrap();
    let k = &c.model_provider.compaction;
    assert!(!k.idle_enabled);
    assert!(k.enabled, "threshold compaction stays on");
    assert_eq!(k.trigger_prompt_tokens, 50_000);
}

#[test]
fn idle_after_secs_bounds_are_60_to_280() {
    for ok in [60, 120, 240, 280] {
        let c = with_compaction(&format!("idle_after_secs = {ok}"))
            .unwrap_or_else(|e| panic!("{ok} must be accepted: {e}"));
        assert_eq!(c.model_provider.compaction.idle_after_secs, ok);
    }
    for bad in [0, 59, 281, 300, 3600] {
        assert!(
            with_compaction(&format!("idle_after_secs = {bad}")).is_err(),
            "idle_after_secs = {bad} must be rejected (must start before the 300 s cache TTL)"
        );
    }
}

#[test]
fn idle_apply_after_secs_must_be_at_least_the_cache_ttl() {
    for ok in [300, 301, 1200] {
        let c = with_compaction(&format!("idle_apply_after_secs = {ok}"))
            .unwrap_or_else(|e| panic!("{ok} must be accepted: {e}"));
        assert_eq!(c.model_provider.compaction.idle_apply_after_secs, ok);
    }
    for bad in [0, 60, 299] {
        assert!(
            with_compaction(&format!("idle_apply_after_secs = {bad}")).is_err(),
            "idle_apply_after_secs = {bad} must be rejected"
        );
    }
}

#[test]
fn unknown_idle_field_is_rejected() {
    assert!(with_compaction("idle_enable = false").is_err());
}

#[test]
fn operator_can_limit_thinking_turns() {
    let c = with_context_editing("keep_thinking_turns = 2").unwrap();
    assert_eq!(
        c.model_provider.context_editing.keep_thinking_turns,
        Some(2)
    );
}

#[test]
fn context_editing_can_be_disabled() {
    let c = with_context_editing("enabled = false").unwrap();
    assert!(!c.model_provider.context_editing.enabled);
}
