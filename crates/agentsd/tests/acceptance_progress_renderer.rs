//! Blind acceptance tests of the progress renderer (discord-progress-feedback,
//! discord-channel spec: "執行進度訊息" and "進度訊息完成後的處理"; design
//! D4/D5). The renderer is driven only through its public API: RunEvents are
//! fed to `observer()` under a paused tokio clock and the resulting progress
//! operations are read back from `FakeChannel`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use agents_agent_loop::{RunEvent, RunObserver};
use agents_core::agent::ProgressDisplay;
use agents_core::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, OutboundMessage, OutboundTarget,
};
use agents_core::testing::{FakeChannel, ProgressOp};
use agents_core::tool::ToolCategory;
use agentsd::progress::{
    ProgressConfig, ProgressRenderer, ProgressSnapshot, RenderState, Step, StepStatus, render,
};
use async_trait::async_trait;
use tokio::time::{Instant, sleep};

const LABELS: [&str; 6] = [
    "Running a command",
    "Working with files",
    "Google Drive",
    "Google Calendar",
    "Schedules",
    "Using a tool",
];

fn cfg() -> ProgressConfig {
    ProgressConfig {
        delay: Duration::from_secs(3),
        min_edit: Duration::from_secs(1),
        idle_refresh: Duration::from_secs(10),
        finish_timeout: Duration::from_secs(2),
    }
}

fn conv() -> ConversationRef {
    ConversationRef {
        channel_kind: FakeChannel::KIND.to_owned(),
        channel_key: "chan-1".to_owned(),
        conversation_key: "thread-1".to_owned(),
    }
}

fn start(ch: &Arc<FakeChannel>, display: ProgressDisplay) -> ProgressRenderer {
    ProgressRenderer::start(ch.clone(), conv(), display, cfg())
}

fn ops(ch: &FakeChannel) -> Vec<ProgressOp> {
    ch.progress.lock().unwrap().clone()
}

/// Texts of every post / edit, in order.
fn texts(ch: &FakeChannel) -> Vec<String> {
    ops(ch)
        .into_iter()
        .filter_map(|op| match op {
            ProgressOp::Post { text, .. } | ProgressOp::Edit { text, .. } => Some(text),
            ProgressOp::Delete { .. } => None,
        })
        .collect()
}

fn last_text(ch: &FakeChannel) -> String {
    texts(ch).pop().expect("a progress message was posted")
}

fn has_delete(ch: &FakeChannel) -> bool {
    ops(ch)
        .iter()
        .any(|op| matches!(op, ProgressOp::Delete { .. }))
}

fn tool_start(obs: &Arc<dyn RunObserver>, id: &str, category: ToolCategory) {
    obs.on_event(RunEvent::ToolStarted {
        id: id.to_owned(),
        category,
    });
}

fn tool_end(obs: &Arc<dyn RunObserver>, id: &str, ok: bool) {
    obs.on_event(RunEvent::ToolFinished {
        id: id.to_owned(),
        ok,
    });
}

/// `m:ss`.
fn is_mss(s: &str) -> bool {
    let Some((m, ss)) = s.split_once(':') else {
        return false;
    };
    !m.is_empty()
        && m.chars().all(|c| c.is_ascii_digit())
        && ss.len() == 2
        && ss.chars().all(|c| c.is_ascii_digit())
}

fn is_count_of(s: &str, singular: &str) -> bool {
    let Some((n, noun)) = s.split_once(' ') else {
        return false;
    };
    !n.is_empty()
        && n.chars().all(|c| c.is_ascii_digit())
        && (noun == singular || noun == format!("{singular}s"))
}

/// The elapsed `m:ss` of a header line, if it is one.
fn header_elapsed(line: &str) -> Option<String> {
    for prefix in ["⏳ Working… (", "✓ Done (", "✗ Stopped ("] {
        if let Some(rest) = line.strip_prefix(prefix) {
            let inner = rest.strip_suffix(')')?;
            return is_mss(inner).then(|| inner.to_owned());
        }
    }
    None
}

fn is_collapsed_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("✓ Done · ") else {
        return false;
    };
    let Some((count, time)) = rest.split_once(" · ") else {
        return false;
    };
    is_count_of(count, "step") && is_mss(time)
}

fn is_step_line(line: &str) -> bool {
    let mut chars = line.chars();
    let marker = chars.next();
    if !matches!(marker, Some('✓' | '▸' | '✗')) {
        return false;
    }
    let Some(rest) = chars.as_str().strip_prefix(' ') else {
        return false;
    };
    let label = match rest.rsplit_once(" ×") {
        Some((label, n)) if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) => label,
        _ => rest,
    };
    LABELS.contains(&label)
}

fn is_earlier_line(line: &str) -> bool {
    line.strip_prefix("… ")
        .and_then(|r| {
            r.strip_suffix(" earlier steps")
                .or_else(|| r.strip_suffix(" earlier step"))
        })
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

fn narration_ok(line: &str) -> bool {
    let Some(n) = line.strip_prefix("> ") else {
        return false;
    };
    let body = n.strip_suffix('…').unwrap_or(n);
    !body.is_empty() && body.chars().count() <= 100
}

/// Every line of a progress message is one of the forms of design D5; nothing
/// else (tool ids, inputs, outputs) can appear.
fn assert_well_formed(text: &str) {
    assert!(
        text.chars().count() <= 2000,
        "progress message longer than 2000 chars: {}",
        text.chars().count()
    );
    let lines: Vec<&str> = text.lines().collect();
    assert!(!lines.is_empty(), "empty progress message");
    let first = lines[0];
    if is_collapsed_line(first) {
        assert_eq!(
            lines.len(),
            1,
            "collapsed message must be one line: {text:?}"
        );
        return;
    }
    assert!(
        header_elapsed(first).is_some(),
        "first line is not a header: {first:?} in {text:?}"
    );
    let mut narrations = 0;
    let mut step_lines = 0;
    for line in &lines[1..] {
        if line.starts_with("> ") {
            assert!(narration_ok(line), "bad narration line {line:?}");
            narrations += 1;
        } else if is_step_line(line) {
            step_lines += 1;
        } else {
            assert!(
                is_earlier_line(line),
                "unexpected line {line:?} in {text:?}"
            );
        }
    }
    assert!(narrations <= 1, "more than one narration line: {text:?}");
    assert!(step_lines <= 15, "more than 15 step lines: {text:?}");
}

// ---------------------------------------------------------------------------
// 執行進度訊息
// ---------------------------------------------------------------------------

/// Scenario: 短執行不送進度訊息.
#[tokio::test(start_paused = true)]
async fn short_run_posts_no_progress_message() {
    for display in [
        ProgressDisplay::Delete,
        ProgressDisplay::Collapse,
        ProgressDisplay::Keep,
    ] {
        let ch = Arc::new(FakeChannel::default());
        let r = start(&ch, display);
        let obs = r.observer();
        tool_start(&obs, "t1", ToolCategory::Command);
        sleep(Duration::from_millis(1000)).await;
        tool_end(&obs, "t1", true);
        sleep(Duration::from_millis(1500)).await;
        r.finish(true).await;
        sleep(Duration::from_secs(30)).await;
        assert!(ops(&ch).is_empty(), "{display}: {:?}", ops(&ch));
        assert!(ch.sent.lock().unwrap().is_empty());
    }
}

/// Scenario: 長執行顯示步驟.
#[tokio::test(start_paused = true)]
async fn long_run_shows_done_drive_running_command_and_elapsed() {
    let ch = Arc::new(FakeChannel::default());
    let r = start(&ch, ProgressDisplay::Delete);
    let obs = r.observer();
    obs.on_event(RunEvent::ModelCall { n: 1 });
    tool_start(&obs, "toolu_drive", ToolCategory::GoogleDrive);
    sleep(Duration::from_millis(500)).await;
    tool_end(&obs, "toolu_drive", true);
    obs.on_event(RunEvent::ModelCall { n: 2 });
    tool_start(&obs, "toolu_cmd", ToolCategory::Command);
    sleep(Duration::from_millis(4000)).await;

    let all = ops(&ch);
    assert!(
        matches!(all.first(), Some(ProgressOp::Post { .. })),
        "a progress message is posted after the delay: {all:?}"
    );
    let posts = all
        .iter()
        .filter(|op| matches!(op, ProgressOp::Post { .. }))
        .count();
    assert_eq!(posts, 1, "exactly one progress message: {all:?}");
    for op in &all {
        match op {
            ProgressOp::Post { conversation, .. } | ProgressOp::Edit { conversation, .. } => {
                assert_eq!(conversation, &conv())
            }
            ProgressOp::Delete { .. } => panic!("unexpected delete while running"),
        }
    }

    sleep(Duration::from_millis(1500)).await;
    let text = last_text(&ch);
    assert_well_formed(&text);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("⏳ Working… ("), "{text:?}");
    let first_elapsed = header_elapsed(lines[0]).unwrap();
    assert!(lines.contains(&"✓ Google Drive"), "{text:?}");
    assert!(lines.contains(&"▸ Running a command"), "{text:?}");
    let drive = lines.iter().position(|l| *l == "✓ Google Drive").unwrap();
    let cmd = lines
        .iter()
        .position(|l| *l == "▸ Running a command")
        .unwrap();
    assert!(drive < cmd, "steps in start order: {text:?}");

    // Idle: the elapsed time keeps being refreshed.
    sleep(Duration::from_secs(12)).await;
    let text2 = last_text(&ch);
    assert_well_formed(&text2);
    let later = header_elapsed(text2.lines().next().unwrap()).unwrap();
    assert_ne!(first_elapsed, later, "elapsed time refreshed while idle");
    assert!(text2.lines().any(|l| l == "▸ Running a command"));

    tool_end(&obs, "toolu_cmd", true);
    r.finish(true).await;
}

/// Scenario: 設定為 off.
#[tokio::test(start_paused = true)]
async fn off_never_touches_progress() {
    for success in [true, false] {
        let ch = Arc::new(FakeChannel::default());
        let r = start(&ch, ProgressDisplay::Off);
        let obs = r.observer();
        for i in 0..12 {
            let id = format!("t{i}");
            obs.on_event(RunEvent::ModelCall { n: i + 1 });
            obs.on_event(RunEvent::Narration {
                text: format!("step {i}"),
            });
            tool_start(&obs, &id, ToolCategory::Command);
            sleep(Duration::from_secs(5)).await;
            tool_end(&obs, &id, true);
        }
        r.finish(success).await;
        sleep(Duration::from_secs(30)).await;
        assert!(ops(&ch).is_empty(), "off posted: {:?}", ops(&ch));
        assert!(ch.sent.lock().unwrap().is_empty());
    }
}

/// Scenario: 大量事件 — edits are coalesced and spaced at least `min_edit`.
#[tokio::test(start_paused = true)]
async fn burst_of_events_is_coalesced() {
    let ch = Arc::new(FakeChannel::default());
    let r = start(&ch, ProgressDisplay::Keep);
    let obs = r.observer();
    tool_start(&obs, "first", ToolCategory::Files);
    sleep(Duration::from_millis(3500)).await;
    assert_eq!(ops(&ch).len(), 1, "posted once: {:?}", ops(&ch));

    // Record when each later operation shows up (poll every 10 ms). The post
    // happened at an unknown instant before this point, so only the edits
    // after it are timed.
    let mut seen = 1usize;
    let mut times: Vec<Instant> = Vec::new();
    let burst_start = Instant::now();
    let cats = [
        ToolCategory::Command,
        ToolCategory::Files,
        ToolCategory::GoogleDrive,
        ToolCategory::GoogleCalendar,
    ];
    let poll = |seen: &mut usize, times: &mut Vec<Instant>| {
        let n = ops(&ch).len();
        while *seen < n {
            times.push(Instant::now());
            *seen += 1;
        }
    };
    // 40 events within one second.
    for i in 0..20 {
        let id = format!("b{i}");
        tool_start(&obs, &id, cats[i % cats.len()]);
        sleep(Duration::from_millis(10)).await;
        poll(&mut seen, &mut times);
        tool_end(&obs, &id, true);
        sleep(Duration::from_millis(10)).await;
        poll(&mut seen, &mut times);
        sleep(Duration::from_millis(25)).await;
        poll(&mut seen, &mut times);
    }
    obs.on_event(RunEvent::Narration {
        text: "burst finished".to_owned(),
    });
    for _ in 0..300 {
        sleep(Duration::from_millis(10)).await;
        poll(&mut seen, &mut times);
    }
    assert!(Instant::now() - burst_start < Duration::from_secs(5));

    let in_burst = times
        .iter()
        .filter(|t| **t >= burst_start && **t <= burst_start + Duration::from_secs(1))
        .count();
    assert!(
        in_burst <= 2,
        "{in_burst} edits within one second of a burst (min_edit 1s)"
    );
    for w in times.windows(2) {
        assert!(
            w[1] - w[0] >= Duration::from_millis(1000) - Duration::from_millis(10),
            "two progress writes {:?} apart (min_edit 1s): {:?}",
            w[1] - w[0],
            ops(&ch)
        );
    }
    // Coalesced, not dropped: the latest state is eventually shown.
    let text = last_text(&ch);
    assert_well_formed(&text);
    assert!(text.contains("> burst finished"), "{text:?}");
    assert!(!text.contains('▸') || text.contains("▸ Working with files"));
    r.finish(true).await;
}

/// Narration: one line, truncated to 100 characters, only the latest one.
#[tokio::test(start_paused = true)]
async fn narration_is_first_line_truncated_latest_only() {
    let ch = Arc::new(FakeChannel::default());
    let r = start(&ch, ProgressDisplay::Keep);
    let obs = r.observer();
    obs.on_event(RunEvent::Narration {
        text: "old narration".to_owned(),
    });
    tool_start(&obs, "a", ToolCategory::Command);
    sleep(Duration::from_millis(3500)).await;
    assert!(last_text(&ch).contains("old narration"));

    let long_first = "日".repeat(300);
    obs.on_event(RunEvent::Narration {
        text: format!("\n\n{long_first}\nSECOND_LINE_SHOULD_NOT_SHOW\nthird"),
    });
    sleep(Duration::from_millis(2000)).await;
    let text = last_text(&ch);
    assert_well_formed(&text);
    assert!(!text.contains("old narration"), "only the latest: {text:?}");
    assert!(!text.contains("SECOND_LINE_SHOULD_NOT_SHOW"), "{text:?}");
    assert!(!text.contains("third"), "{text:?}");
    let line = text
        .lines()
        .find(|l| l.starts_with("> "))
        .expect("narration line");
    let body = line.strip_prefix("> ").unwrap();
    let body = body.strip_suffix('…').unwrap_or(body);
    assert!(body.chars().count() <= 100, "{}", body.chars().count());
    assert!(
        body.chars().count() >= 50,
        "kept a meaningful prefix: {body:?}"
    );
    assert!(body.chars().all(|c| c == '日'));

    r.finish(true).await;
}

/// Adversarial: tool ids and any other event data never reach the message;
/// every line is a defined header / label / narration form.
#[tokio::test(start_paused = true)]
async fn messages_contain_only_defined_forms() {
    let ch = Arc::new(FakeChannel::default());
    let r = start(&ch, ProgressDisplay::Keep);
    let obs = r.observer();
    let cats = [
        ToolCategory::Command,
        ToolCategory::Files,
        ToolCategory::GoogleDrive,
        ToolCategory::GoogleCalendar,
        ToolCategory::Schedules,
        ToolCategory::Other,
    ];
    for (i, c) in cats.iter().enumerate() {
        let id = format!("toolu_SECRET_{i}_rm -rf /");
        obs.on_event(RunEvent::ModelCall { n: i as u32 + 1 });
        tool_start(&obs, &id, *c);
        // Same category twice in a row (merged with a count).
        let id2 = format!("toolu_SECRET_{i}_b");
        tool_start(&obs, &id2, *c);
        sleep(Duration::from_millis(1700)).await;
        tool_end(&obs, &id, i % 2 == 0);
        tool_end(&obs, &id2, true);
    }
    // A finish for an unknown id and a duplicate finish must be harmless.
    tool_end(&obs, "toolu_SECRET_unknown", false);
    tool_end(&obs, "toolu_SECRET_0_b", true);
    sleep(Duration::from_secs(3)).await;
    r.finish(true).await;

    let all = texts(&ch);
    assert!(!all.is_empty());
    for t in &all {
        assert!(!t.contains("SECRET"), "tool id leaked: {t:?}");
        assert!(!t.contains("rm -rf"), "tool data leaked: {t:?}");
        assert_well_formed(t);
    }
    let last = all.last().unwrap();
    for label in LABELS {
        assert!(last.contains(label), "{label} missing in {last:?}");
    }
    assert!(
        last.contains('×'),
        "same-category steps merged with a count: {last:?}"
    );
}

/// Adversarial: 100 steps (and a long narration) stay within 2000 chars.
#[tokio::test(start_paused = true)]
async fn hundred_steps_stay_within_discord_limit() {
    for (display, success) in [
        (ProgressDisplay::Keep, true),
        (ProgressDisplay::Collapse, true),
        (ProgressDisplay::Delete, false),
    ] {
        let ch = Arc::new(FakeChannel::default());
        let r = start(&ch, display);
        let obs = r.observer();
        let cats = [
            ToolCategory::Command,
            ToolCategory::Files,
            ToolCategory::Other,
        ];
        for i in 0..100 {
            let id = format!("s{i}");
            obs.on_event(RunEvent::Narration {
                text: "x".repeat(5000),
            });
            tool_start(&obs, &id, cats[i % cats.len()]);
            sleep(Duration::from_millis(100)).await;
            tool_end(&obs, &id, i % 7 != 0);
        }
        tool_start(&obs, "last", ToolCategory::GoogleCalendar);
        sleep(Duration::from_secs(2)).await;
        r.finish(success).await;
        let all = texts(&ch);
        assert!(all.len() >= 2, "{display}: {all:?}");
        for t in &all {
            assert_well_formed(t);
        }
        let running = &all[all.len() - 2];
        if display == ProgressDisplay::Keep {
            assert!(
                running.lines().any(is_earlier_line),
                "earlier steps summarised: {running:?}"
            );
        }
        let last = all.last().unwrap();
        if display == ProgressDisplay::Collapse {
            assert!(last.contains("101 steps"), "{last:?}");
        }
    }
}

/// `render` itself never exceeds 2000 characters.
#[test]
fn render_bounds_message_length() {
    let cats = [
        ToolCategory::Command,
        ToolCategory::Files,
        ToolCategory::GoogleDrive,
        ToolCategory::GoogleCalendar,
        ToolCategory::Schedules,
        ToolCategory::Other,
    ];
    for n in [0usize, 1, 15, 16, 100, 1000] {
        let steps = (0..n)
            .map(|i| Step {
                category: cats[i % cats.len()],
                status: if i + 1 == n {
                    StepStatus::Running
                } else if i % 5 == 0 {
                    StepStatus::Failed
                } else {
                    StepStatus::Done
                },
            })
            .collect();
        let snap = ProgressSnapshot {
            steps,
            narration: Some(format!("{}…", "n".repeat(100))),
        };
        for state in [
            RenderState::Running,
            RenderState::Collapsed,
            RenderState::Kept,
            RenderState::Stopped,
        ] {
            let text = render(&snap, Duration::from_secs(3 * 3600 + 7), state);
            assert_well_formed(&text);
        }
    }
}

// ---------------------------------------------------------------------------
// 進度訊息完成後的處理
// ---------------------------------------------------------------------------

/// Posts the progress message by running Drive then a command for 5 s.
async fn long_run(ch: &Arc<FakeChannel>, display: ProgressDisplay) -> ProgressRenderer {
    let r = start(ch, display);
    let obs = r.observer();
    tool_start(&obs, "d", ToolCategory::GoogleDrive);
    sleep(Duration::from_millis(500)).await;
    tool_end(&obs, "d", true);
    tool_start(&obs, "c", ToolCategory::Command);
    sleep(Duration::from_millis(4500)).await;
    assert!(
        matches!(ops(ch).first(), Some(ProgressOp::Post { .. })),
        "posted: {:?}",
        ops(ch)
    );
    r
}

fn post_id(ch: &FakeChannel) -> String {
    match ops(ch).first() {
        Some(ProgressOp::Post { id, .. }) => id.clone(),
        other => panic!("first op is not a post: {other:?}"),
    }
}

/// Scenario: 預設刪除.
#[tokio::test(start_paused = true)]
async fn delete_removes_message_on_success() {
    let ch = Arc::new(FakeChannel::default());
    let r = long_run(&ch, ProgressDisplay::Delete).await;
    tool_end(&r.observer(), "c", true);
    r.finish(true).await;
    sleep(Duration::from_secs(30)).await;
    let all = ops(&ch);
    let id = post_id(&ch);
    assert_eq!(
        all.last(),
        Some(&ProgressOp::Delete {
            conversation: conv(),
            id
        }),
        "{all:?}"
    );
    assert_eq!(
        all.iter()
            .filter(|op| matches!(op, ProgressOp::Delete { .. }))
            .count(),
        1
    );
    assert!(
        ch.sent.lock().unwrap().is_empty(),
        "renderer never sends replies"
    );
}

/// Scenario: 縮成一行 — 5 steps, 1:13.
#[tokio::test(start_paused = true)]
async fn collapse_to_one_line_summary() {
    let ch = Arc::new(FakeChannel::default());
    let r = start(&ch, ProgressDisplay::Collapse);
    let obs = r.observer();
    let cats = [
        ToolCategory::GoogleDrive,
        ToolCategory::Command,
        ToolCategory::Command,
        ToolCategory::Files,
        ToolCategory::GoogleCalendar,
    ];
    for (i, c) in cats.iter().enumerate() {
        let id = format!("c{i}");
        tool_start(&obs, &id, *c);
        sleep(Duration::from_secs(14)).await;
        tool_end(&obs, &id, true);
    }
    sleep(Duration::from_secs(3)).await; // 73 s in total
    r.finish(true).await;
    sleep(Duration::from_secs(30)).await;

    let all = ops(&ch);
    assert!(!has_delete(&ch), "collapse never deletes: {all:?}");
    let id = post_id(&ch);
    let Some(ProgressOp::Edit {
        id: last_id, text, ..
    }) = all.last()
    else {
        panic!("last op is not an edit: {all:?}");
    };
    assert_eq!(last_id, &id, "the same progress message is edited");
    assert!(!text.trim().contains('\n'), "one line: {text:?}");
    assert!(text.contains("5 steps"), "{text:?}");
    assert!(text.contains("1:13"), "{text:?}");
    assert_eq!(text.trim(), "✓ Done · 5 steps · 1:13");
    assert!(
        ch.sent.lock().unwrap().is_empty(),
        "renderer never sends replies"
    );
}

/// Scenario: 保留完整步驟.
#[tokio::test(start_paused = true)]
async fn keep_keeps_every_step_marked_done() {
    let ch = Arc::new(FakeChannel::default());
    let r = long_run(&ch, ProgressDisplay::Keep).await;
    let obs = r.observer();
    tool_end(&obs, "c", true);
    tool_start(&obs, "f", ToolCategory::Files);
    sleep(Duration::from_secs(2)).await;
    tool_end(&obs, "f", true);
    r.finish(true).await;
    sleep(Duration::from_secs(30)).await;

    assert!(!has_delete(&ch), "keep never deletes: {:?}", ops(&ch));
    let all = ops(&ch);
    assert!(
        matches!(all.last(), Some(ProgressOp::Edit { .. })),
        "{all:?}"
    );
    let text = last_text(&ch);
    assert_well_formed(&text);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("✓ Done ("), "{text:?}");
    assert!(lines.contains(&"✓ Google Drive"), "{text:?}");
    assert!(lines.contains(&"✓ Running a command"), "{text:?}");
    assert!(lines.contains(&"✓ Working with files"), "{text:?}");
    assert!(!text.contains('▸'), "nothing still running: {text:?}");
    assert!(!text.contains('✗'), "{text:?}");
}

/// Scenario: 失敗時保留 — delete setting, timed out while running a command.
#[tokio::test(start_paused = true)]
async fn failure_keeps_message_and_marks_failed_step() {
    for display in [
        ProgressDisplay::Delete,
        ProgressDisplay::Collapse,
        ProgressDisplay::Keep,
    ] {
        let ch = Arc::new(FakeChannel::default());
        let r = long_run(&ch, display).await;
        // Timed out while "c" (a command) is still running.
        r.finish(false).await;
        sleep(Duration::from_secs(30)).await;

        let all = ops(&ch);
        assert!(
            !has_delete(&ch),
            "{display}: failure must keep the message: {all:?}"
        );
        assert!(
            matches!(all.last(), Some(ProgressOp::Edit { .. })),
            "{all:?}"
        );
        let text = last_text(&ch);
        assert_well_formed(&text);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("✗ Stopped ("), "{display}: {text:?}");
        assert!(lines.contains(&"✓ Google Drive"), "{text:?}");
        assert!(lines.contains(&"✗ Running a command"), "{text:?}");
        assert!(!text.contains('▸'), "{text:?}");
        assert!(ch.sent.lock().unwrap().is_empty());
    }
}

/// Failure after the last step finished: the last step is marked failed.
#[tokio::test(start_paused = true)]
async fn failure_after_last_step_marks_last_step() {
    let ch = Arc::new(FakeChannel::default());
    let r = long_run(&ch, ProgressDisplay::Delete).await;
    tool_end(&r.observer(), "c", true);
    sleep(Duration::from_secs(2)).await;
    r.finish(false).await;
    assert!(!has_delete(&ch));
    let text = last_text(&ch);
    assert_well_formed(&text);
    assert!(text.starts_with("✗ Stopped ("), "{text:?}");
    assert!(text.lines().any(|l| l == "✗ Running a command"), "{text:?}");
}

/// Final reply is never written into the progress message.
#[tokio::test(start_paused = true)]
async fn final_reply_never_written_into_progress() {
    for display in [
        ProgressDisplay::Delete,
        ProgressDisplay::Collapse,
        ProgressDisplay::Keep,
    ] {
        let ch = Arc::new(FakeChannel::default());
        let r = long_run(&ch, display).await;
        let obs = r.observer();
        tool_end(&obs, "c", true);
        // The reply is posted by the caller as a new message.
        let reply = "FINAL_REPLY: here is your summary";
        let _ = ch
            .send(
                OutboundTarget::Conversation(conv()),
                OutboundMessage {
                    text: reply.to_owned(),
                },
            )
            .await;
        r.finish(true).await;
        sleep(Duration::from_secs(30)).await;
        for t in texts(&ch) {
            assert!(!t.contains("FINAL_REPLY"), "{t:?}");
            assert_well_formed(&t);
        }
        assert_eq!(ch.sent.lock().unwrap().len(), 1, "only the caller's reply");
    }
}

/// Finish before the progress message was posted (failure): nothing posted.
#[tokio::test(start_paused = true)]
async fn failure_before_post_posts_nothing() {
    let ch = Arc::new(FakeChannel::default());
    let r = start(&ch, ProgressDisplay::Delete);
    let obs = r.observer();
    tool_start(&obs, "c", ToolCategory::Command);
    sleep(Duration::from_millis(2900)).await;
    r.finish(false).await;
    sleep(Duration::from_secs(60)).await;
    assert!(ops(&ch).is_empty(), "{:?}", ops(&ch));
}

// ---------------------------------------------------------------------------
// Failing / slow channels
// ---------------------------------------------------------------------------

/// Every progress operation fails: no panic, finish within the timeout.
#[tokio::test(start_paused = true)]
async fn failing_channel_is_ignored() {
    for (display, success) in [
        (ProgressDisplay::Delete, true),
        (ProgressDisplay::Collapse, true),
        (ProgressDisplay::Keep, false),
    ] {
        let ch = Arc::new(FakeChannel::default());
        ch.fail_progress(Some("403 Missing Permissions"));
        let r = start(&ch, display);
        let obs = r.observer();
        for i in 0..10 {
            let id = format!("x{i}");
            tool_start(&obs, &id, ToolCategory::Command);
            sleep(Duration::from_secs(2)).await;
            tool_end(&obs, &id, true);
        }
        let t = Instant::now();
        r.finish(success).await;
        assert!(
            Instant::now() - t <= cfg().finish_timeout,
            "{display}: finish took {:?}",
            Instant::now() - t
        );
        // The renderer attempted at least the post.
        assert!(!ops(&ch).is_empty());
    }
}

/// Post works, then edits fail: the final delete is still attempted / no hang.
#[tokio::test(start_paused = true)]
async fn failing_edits_do_not_block_finish() {
    let ch = Arc::new(FakeChannel::default());
    let r = long_run(&ch, ProgressDisplay::Delete).await;
    ch.fail_progress(Some("rate limited"));
    let obs = r.observer();
    tool_end(&obs, "c", true);
    sleep(Duration::from_secs(15)).await;
    let t = Instant::now();
    r.finish(true).await;
    assert!(Instant::now() - t <= cfg().finish_timeout);
}

/// A channel whose progress operations never complete.
#[derive(Default)]
struct HangingChannel {
    hang_post: bool,
    calls: AtomicUsize,
}

#[async_trait]
impl ChannelAdapter for HangingChannel {
    fn kind(&self) -> &'static str {
        "hanging"
    }
    async fn run(&self, _handler: Arc<dyn InboundHandler>) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn send(
        &self,
        _target: OutboundTarget,
        _msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError> {
        Ok(conv())
    }
    async fn indicate_working(&self, _c: &ConversationRef) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn post_progress(
        &self,
        _c: &ConversationRef,
        _text: &str,
    ) -> Result<Option<String>, ChannelError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.hang_post {
            std::future::pending::<()>().await;
        }
        Ok(Some("m1".to_owned()))
    }
    async fn edit_progress(
        &self,
        _c: &ConversationRef,
        _id: &str,
        _text: &str,
    ) -> Result<(), ChannelError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::future::pending::<()>().await;
        Ok(())
    }
    async fn delete_progress(&self, _c: &ConversationRef, _id: &str) -> Result<(), ChannelError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::future::pending::<()>().await;
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn hanging_channel_finish_returns_within_timeout() {
    for hang_post in [true, false] {
        for (display, success) in [
            (ProgressDisplay::Delete, true),
            (ProgressDisplay::Collapse, true),
            (ProgressDisplay::Keep, false),
        ] {
            let ch = Arc::new(HangingChannel {
                hang_post,
                ..Default::default()
            });
            let r = ProgressRenderer::start(ch.clone(), conv(), display, cfg());
            let obs = r.observer();
            for i in 0..5 {
                let id = format!("h{i}");
                tool_start(&obs, &id, ToolCategory::Files);
                sleep(Duration::from_secs(2)).await;
                tool_end(&obs, &id, true);
            }
            // Events never block even while the channel hangs.
            for i in 0..1000 {
                obs.on_event(RunEvent::ModelCall { n: i });
            }
            let t = Instant::now();
            r.finish(success).await;
            let took = Instant::now() - t;
            assert!(
                took <= cfg().finish_timeout,
                "hang_post={hang_post} {display}: finish took {took:?}"
            );
            assert!(ch.calls.load(Ordering::SeqCst) >= 1);
        }
    }
}

/// Adapter without editable messages: no edits or deletes ever follow.
#[tokio::test(start_paused = true)]
async fn unsupported_adapter_gets_no_further_ops() {
    let ch = Arc::new(FakeChannel::default());
    ch.progress_unsupported.store(true, Ordering::SeqCst);
    let r = start(&ch, ProgressDisplay::Delete);
    let obs = r.observer();
    for i in 0..5 {
        let id = format!("u{i}");
        tool_start(&obs, &id, ToolCategory::Command);
        sleep(Duration::from_secs(3)).await;
        tool_end(&obs, &id, true);
    }
    let t = Instant::now();
    r.finish(true).await;
    assert!(Instant::now() - t <= cfg().finish_timeout);
    assert!(
        !ops(&ch)
            .iter()
            .any(|op| matches!(op, ProgressOp::Edit { .. } | ProgressOp::Delete { .. })),
        "{:?}",
        ops(&ch)
    );
}
