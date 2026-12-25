//! The progress message of a chat run (discord-progress-feedback design D4,
//! D5).
//!
//! The tool loop reports [`RunEvent`]s to the [`RunObserver`] of a
//! [`ProgressRenderer`], which only records them in shared state and wakes
//! the renderer's background task. That single task owns every progress
//! operation of the run (post, edits, final edit or delete), so they never
//! race: it waits [`ProgressConfig::delay`] before posting, coalesces events
//! into at most one edit per [`ProgressConfig::min_edit`], refreshes the
//! elapsed time while idle and applies the agent's [`ProgressDisplay`] when
//! the run ends. Channel errors are logged at debug level and ignored; the
//! run never waits for the channel.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::{RunEvent, RunObserver};
use agents_core::agent::ProgressDisplay;
use agents_core::channel::{ChannelAdapter, ConversationRef};
use agents_core::tool::ToolCategory;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until};

/// Most step lines shown; earlier lines are summarised in one line.
pub const MAX_STEP_LINES: usize = 15;
/// Most characters of narration shown (before the ellipsis).
pub const MAX_NARRATION_CHARS: usize = 100;
/// Hard bound of a rendered progress message (Discord's message limit).
pub const MAX_MESSAGE_CHARS: usize = 2000;

/// Timing of a [`ProgressRenderer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressConfig {
    /// Runs that end within this time get no progress message.
    pub delay: Duration,
    /// Minimum time between two edits (events in between are coalesced).
    pub min_edit: Duration,
    /// Edit at least this often while no event arrives (elapsed time).
    pub idle_refresh: Duration,
    /// How long [`ProgressRenderer::finish`] waits for the final operation.
    pub finish_timeout: Duration,
}

impl Default for ProgressConfig {
    fn default() -> Self {
        Self {
            delay: Duration::from_secs(3),
            min_edit: Duration::from_millis(1500),
            idle_refresh: Duration::from_secs(10),
            finish_timeout: Duration::from_secs(5),
        }
    }
}

/// State of one step (one tool call).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepStatus {
    Running,
    Done,
    Failed,
}

/// One tool call of the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    pub category: ToolCategory,
    pub status: StepStatus,
}

/// What the run has done so far, as rendered by [`render`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProgressSnapshot {
    /// Every tool call, in start order.
    pub steps: Vec<Step>,
    /// The latest narration, already cut to one line of at most
    /// [`MAX_NARRATION_CHARS`] characters (plus `…`).
    pub narration: Option<String>,
}

/// Which form of the progress message to render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderState {
    /// The run is still going.
    Running,
    /// Succeeded, [`ProgressDisplay::Collapse`]: one summary line.
    Collapsed,
    /// Succeeded, [`ProgressDisplay::Keep`]: the full step list.
    Kept,
    /// Failed: the running (or last) step is marked failed.
    Stopped,
}

/// The user-facing label of a tool category (design D5).
pub fn category_label(category: ToolCategory) -> &'static str {
    match category {
        ToolCategory::Command => "Running a command",
        ToolCategory::Files => "Working with files",
        ToolCategory::GoogleDrive => "Google Drive",
        ToolCategory::GoogleCalendar => "Google Calendar",
        ToolCategory::Github => "GitHub",
        ToolCategory::Schedules => "Schedules",
        ToolCategory::Skills => "Skills",
        ToolCategory::Images => "Creating an image",
        ToolCategory::Other => "Using a tool",
    }
}

/// `m:ss` (minutes are not wrapped into hours).
fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// The first non-empty line of `text`, cut to [`MAX_NARRATION_CHARS`]
/// characters with `…` when cut; `None` when there is no text.
pub fn narration_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut chars = line.chars();
    let head: String = chars.by_ref().take(MAX_NARRATION_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{}…", head.trim_end()))
    } else {
        Some(head)
    }
}

/// Renders the progress message (design D5). Never longer than
/// [`MAX_MESSAGE_CHARS`] characters.
pub fn render(steps: &ProgressSnapshot, elapsed: Duration, state: RenderState) -> String {
    let time = format_elapsed(elapsed);
    if state == RenderState::Collapsed {
        return format!("✓ Done · {} · {time}", plural(steps.steps.len(), "step"));
    }

    let mut list: Vec<Step> = steps.steps.clone();
    if state == RenderState::Stopped {
        let mut marked = false;
        for step in list.iter_mut().filter(|s| s.status == StepStatus::Running) {
            step.status = StepStatus::Failed;
            marked = true;
        }
        if !marked && let Some(last) = list.last_mut() {
            last.status = StepStatus::Failed;
        }
    }

    // Merge consecutive steps of the same category and status.
    let mut groups: Vec<(Step, usize)> = Vec::new();
    for step in list {
        match groups.last_mut() {
            Some((g, n)) if *g == step => *n += 1,
            _ => groups.push((step, 1)),
        }
    }

    let header = match state {
        RenderState::Running => format!("⏳ Working… ({time})"),
        RenderState::Kept => format!("✓ Done ({time})"),
        RenderState::Stopped => format!("✗ Stopped ({time})"),
        RenderState::Collapsed => unreachable!("handled above"),
    };
    let mut lines = vec![header];

    let hidden = groups.len().saturating_sub(MAX_STEP_LINES);
    if hidden > 0 {
        let earlier: usize = groups[..hidden].iter().map(|(_, n)| n).sum();
        lines.push(format!("… {}", plural(earlier, "earlier step")));
    }
    for (step, n) in &groups[hidden..] {
        let mark = match step.status {
            StepStatus::Done => "✓",
            StepStatus::Running => "▸",
            StepStatus::Failed => "✗",
        };
        let label = category_label(step.category);
        if *n > 1 {
            lines.push(format!("{mark} {label} ×{n}"));
        } else {
            lines.push(format!("{mark} {label}"));
        }
    }
    if state == RenderState::Running
        && let Some(narration) = steps.narration.as_deref().and_then(narration_line)
    {
        lines.push(format!("> {narration}"));
    }

    let text = lines.join("\n");
    clamp_chars(text, MAX_MESSAGE_CHARS)
}

/// `n` followed by `noun`, with an `s` unless `n` is 1.
fn plural(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("{n} {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// `text` cut to at most `max` characters (ending in `…` when cut).
fn clamp_chars(text: String, max: usize) -> String {
    if text.chars().count() <= max {
        return text;
    }
    let mut cut: String = text.chars().take(max - 1).collect();
    cut.push('…');
    cut
}

/// Run events recorded so far.
#[derive(Default)]
struct Recorded {
    snapshot: ProgressSnapshot,
    /// `tool_use` id → index into `snapshot.steps`.
    running: HashMap<String, usize>,
    /// Bumped on every recorded change (lets the task ignore stale wakes).
    version: u64,
}

/// State shared by the observer (tool loop side) and the renderer task.
#[derive(Default)]
struct Shared {
    recorded: Mutex<Recorded>,
    notify: Notify,
}

impl Shared {
    fn snapshot(&self) -> ProgressSnapshot {
        self.versioned().0
    }

    /// The snapshot and its version.
    fn versioned(&self) -> (ProgressSnapshot, u64) {
        let r = match self.recorded.lock() {
            Ok(r) => r,
            Err(poisoned) => poisoned.into_inner(),
        };
        (r.snapshot.clone(), r.version)
    }
}

impl RunObserver for Shared {
    fn on_event(&self, event: RunEvent) {
        {
            let mut r = match self.recorded.lock() {
                Ok(r) => r,
                Err(poisoned) => poisoned.into_inner(),
            };
            match event {
                // Nothing to show for a model call itself.
                RunEvent::ModelCall { .. } => return,
                RunEvent::ToolStarted { id, category } => {
                    let index = r.snapshot.steps.len();
                    r.snapshot.steps.push(Step {
                        category,
                        status: StepStatus::Running,
                    });
                    r.running.insert(id, index);
                }
                RunEvent::ToolFinished { id, ok } => {
                    let Some(index) = r.running.remove(&id) else {
                        return;
                    };
                    r.snapshot.steps[index].status = if ok {
                        StepStatus::Done
                    } else {
                        StepStatus::Failed
                    };
                }
                RunEvent::Narration { text } => match narration_line(&text) {
                    Some(line) => r.snapshot.narration = Some(line),
                    None => return,
                },
            }
            r.version += 1;
        }
        self.notify.notify_one();
    }
}

/// How the run ended, sent from [`ProgressRenderer::finish`] to the task.
struct Finish {
    success: bool,
    at: Instant,
}

/// The progress message of one run (design D4).
pub struct ProgressRenderer {
    shared: Arc<Shared>,
    task: Option<(JoinHandle<()>, oneshot::Sender<Finish>)>,
    finish_timeout: Duration,
}

impl ProgressRenderer {
    /// Starts the background task (nothing is posted before `cfg.delay`).
    /// With [`ProgressDisplay::Off`] it starts no task and posts nothing.
    pub fn start(
        channel: Arc<dyn ChannelAdapter>,
        conversation: ConversationRef,
        display: ProgressDisplay,
        cfg: ProgressConfig,
    ) -> Self {
        let shared = Arc::new(Shared::default());
        let task = (display != ProgressDisplay::Off).then(|| {
            let (tx, rx) = oneshot::channel();
            let task = Task {
                shared: shared.clone(),
                channel,
                conversation,
                display,
                cfg,
                started: Instant::now(),
            };
            (tokio::spawn(task.run(rx)), tx)
        });
        Self {
            shared,
            task,
            finish_timeout: cfg.finish_timeout,
        }
    }

    /// Observer to hand to `AgentRunner::run_observed` (records into shared
    /// state and wakes the task; never blocks).
    pub fn observer(&self) -> Arc<dyn RunObserver> {
        self.shared.clone()
    }

    /// Ends the progress: `success` applies the display setting (delete the
    /// message, collapse it to one line or keep the full list); a failure
    /// keeps the message and marks the running (or last) step failed. If
    /// nothing was posted yet, nothing is posted. A pending edit is dropped.
    /// Waits at most `finish_timeout` for the task.
    pub async fn finish(self, success: bool) {
        let Some((mut handle, tx)) = self.task else {
            return;
        };
        // The task may have stopped already (e.g. unsupported channel).
        let _ = tx.send(Finish {
            success,
            at: Instant::now(),
        });
        if tokio::time::timeout(self.finish_timeout, &mut handle)
            .await
            .is_err()
        {
            tracing::debug!("progress renderer did not finish in time; abandoning it");
            handle.abort();
        }
    }
}

/// The renderer's background task: owns every progress operation of a run.
struct Task {
    shared: Arc<Shared>,
    channel: Arc<dyn ChannelAdapter>,
    conversation: ConversationRef,
    display: ProgressDisplay,
    cfg: ProgressConfig,
    started: Instant,
}

impl Task {
    async fn run(self, mut finish: oneshot::Receiver<Finish>) {
        // Short runs get no progress message at all.
        tokio::select! {
            biased;
            _ = &mut finish => return,
            () = sleep(self.cfg.delay) => {}
        }

        let (snapshot, mut version) = self.shared.versioned();
        let mut shown = render(&snapshot, self.started.elapsed(), RenderState::Running);
        let id = match self.channel.post_progress(&self.conversation, &shown).await {
            Ok(Some(id)) => id,
            Ok(None) => return, // the adapter has no editable messages
            Err(e) => {
                tracing::debug!(error = %e, "posting the progress message failed");
                return;
            }
        };
        let mut last = Instant::now();

        let end = loop {
            // Wait for an event, the idle refresh or the end of the run.
            let idle = tokio::select! {
                biased;
                f = &mut finish => break f.ok(),
                () = self.shared.notify.notified() => false,
                () = sleep_until(last + self.cfg.idle_refresh) => true,
            };
            // A wake left over from events already shown changes nothing.
            if !idle && self.shared.versioned().1 == version {
                continue;
            }
            // Throttle; events meanwhile are coalesced into this edit, and
            // the edit is dropped when the run ends first.
            tokio::select! {
                biased;
                f = &mut finish => break f.ok(),
                () = sleep_until(last + self.cfg.min_edit) => {}
            }
            let (snapshot, seen) = self.shared.versioned();
            version = seen;
            let text = render(&snapshot, self.started.elapsed(), RenderState::Running);
            if text != shown {
                self.edit(&id, &text).await;
                shown = text;
            }
            last = Instant::now();
        };

        // A dropped renderer counts as a failed run.
        let (success, at) = match end {
            Some(f) => (f.success, f.at),
            None => (false, Instant::now()),
        };
        let elapsed = at.saturating_duration_since(self.started);
        let snapshot = self.shared.snapshot();
        if !success {
            self.edit(&id, &render(&snapshot, elapsed, RenderState::Stopped))
                .await;
            return;
        }
        match self.display {
            ProgressDisplay::Delete | ProgressDisplay::Off => {
                if let Err(e) = self.channel.delete_progress(&self.conversation, &id).await {
                    tracing::debug!(error = %e, "deleting the progress message failed");
                }
            }
            ProgressDisplay::Collapse => {
                self.edit(&id, &render(&snapshot, elapsed, RenderState::Collapsed))
                    .await;
            }
            ProgressDisplay::Keep => {
                self.edit(&id, &render(&snapshot, elapsed, RenderState::Kept))
                    .await;
            }
        }
    }

    async fn edit(&self, id: &str, text: &str) {
        if let Err(e) = self
            .channel
            .edit_progress(&self.conversation, id, text)
            .await
        {
            tracing::debug!(error = %e, "editing the progress message failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_core::testing::{FakeChannel, ProgressOp};

    fn step(category: ToolCategory, status: StepStatus) -> Step {
        Step { category, status }
    }

    fn snap(steps: Vec<Step>, narration: Option<&str>) -> ProgressSnapshot {
        ProgressSnapshot {
            steps,
            narration: narration.map(str::to_owned),
        }
    }

    const D: StepStatus = StepStatus::Done;
    const R: StepStatus = StepStatus::Running;
    const F: StepStatus = StepStatus::Failed;

    // ---- render ----------------------------------------------------------

    #[test]
    fn running_header_with_elapsed_time() {
        let s = snap(vec![], None);
        assert_eq!(
            render(&s, Duration::from_secs(42), RenderState::Running),
            "⏳ Working… (0:42)"
        );
        assert_eq!(
            render(&s, Duration::from_secs(73), RenderState::Running),
            "⏳ Working… (1:13)"
        );
        assert_eq!(
            render(&s, Duration::from_secs(3_725), RenderState::Running),
            "⏳ Working… (62:05)"
        );
    }

    #[test]
    fn step_marks_and_labels() {
        let s = snap(
            vec![
                step(ToolCategory::GoogleDrive, D),
                step(ToolCategory::Command, F),
                step(ToolCategory::Files, R),
            ],
            None,
        );
        assert_eq!(
            render(&s, Duration::from_secs(5), RenderState::Running),
            "⏳ Working… (0:05)\n✓ Google Drive\n✗ Running a command\n▸ Working with files"
        );
    }

    #[test]
    fn every_category_has_its_label() {
        let cases = [
            (ToolCategory::Command, "Running a command"),
            (ToolCategory::Files, "Working with files"),
            (ToolCategory::GoogleDrive, "Google Drive"),
            (ToolCategory::GoogleCalendar, "Google Calendar"),
            (ToolCategory::Schedules, "Schedules"),
            (ToolCategory::Skills, "Skills"),
            (ToolCategory::Other, "Using a tool"),
        ];
        for (category, label) in cases {
            let s = snap(vec![step(category, D)], None);
            assert_eq!(
                render(&s, Duration::ZERO, RenderState::Running),
                format!("⏳ Working… (0:00)\n✓ {label}")
            );
        }
    }

    #[test]
    fn consecutive_finished_steps_of_one_category_merge() {
        let s = snap(
            vec![
                step(ToolCategory::Command, D),
                step(ToolCategory::Command, D),
                step(ToolCategory::Command, D),
                step(ToolCategory::Files, D),
                step(ToolCategory::Command, D),
                step(ToolCategory::Command, R),
            ],
            None,
        );
        assert_eq!(
            render(&s, Duration::ZERO, RenderState::Running),
            "⏳ Working… (0:00)\n✓ Running a command ×3\n✓ Working with files\n\
             ✓ Running a command\n▸ Running a command"
        );
    }

    #[test]
    fn narration_shows_first_line_only() {
        let s = snap(vec![], Some("I'll check the calendar first\nand then more"));
        assert_eq!(
            render(&s, Duration::ZERO, RenderState::Running),
            "⏳ Working… (0:00)\n> I'll check the calendar first"
        );
    }

    #[test]
    fn narration_is_cut_to_100_chars() {
        let long = "x".repeat(150);
        let s = snap(vec![], Some(&long));
        let text = render(&s, Duration::ZERO, RenderState::Running);
        let line = text.lines().last().unwrap();
        assert_eq!(line, format!("> {}…", "x".repeat(100)));

        let exact = "y".repeat(100);
        let s = snap(vec![], Some(&exact));
        let text = render(&s, Duration::ZERO, RenderState::Running);
        assert_eq!(text.lines().last().unwrap(), format!("> {exact}"));
    }

    #[test]
    fn narration_line_skips_blank_lines_and_counts_chars() {
        assert_eq!(
            narration_line("\n  \n  hello  \nworld"),
            Some("hello".into())
        );
        assert_eq!(narration_line("   \n"), None);
        let wide = "日".repeat(120);
        assert_eq!(
            narration_line(&wide),
            Some(format!("{}…", "日".repeat(100)))
        );
    }

    #[test]
    fn at_most_15_step_lines_with_earlier_count() {
        // Alternating categories so nothing merges: 20 lines, 20 steps.
        let steps: Vec<Step> = (0..20)
            .map(|i| {
                let c = if i % 2 == 0 {
                    ToolCategory::Command
                } else {
                    ToolCategory::Files
                };
                step(c, D)
            })
            .collect();
        let text = render(&snap(steps, None), Duration::ZERO, RenderState::Running);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[1], "… 5 earlier steps");
        assert_eq!(lines.len(), 1 + 1 + MAX_STEP_LINES);
        assert_eq!(lines[2], "✓ Working with files");
    }

    #[test]
    fn earlier_count_counts_merged_steps() {
        let mut steps = vec![step(ToolCategory::Command, D); 4];
        for i in 0..15 {
            let c = if i % 2 == 0 {
                ToolCategory::Files
            } else {
                ToolCategory::GoogleDrive
            };
            steps.push(step(c, D));
        }
        let text = render(&snap(steps, None), Duration::ZERO, RenderState::Running);
        assert_eq!(text.lines().nth(1), Some("… 4 earlier steps"));
    }

    #[test]
    fn collapse_is_one_summary_line() {
        let s = snap(
            vec![
                step(ToolCategory::Command, D),
                step(ToolCategory::Command, D),
                step(ToolCategory::Files, D),
                step(ToolCategory::GoogleDrive, D),
                step(ToolCategory::Other, D),
            ],
            Some("narration"),
        );
        assert_eq!(
            render(&s, Duration::from_secs(73), RenderState::Collapsed),
            "✓ Done · 5 steps · 1:13"
        );
    }

    #[test]
    fn keep_shows_done_header_and_full_list() {
        let s = snap(
            vec![
                step(ToolCategory::GoogleDrive, D),
                step(ToolCategory::Command, D),
            ],
            Some("narration"),
        );
        assert_eq!(
            render(&s, Duration::from_secs(73), RenderState::Kept),
            "✓ Done (1:13)\n✓ Google Drive\n✓ Running a command"
        );
    }

    #[test]
    fn stopped_marks_running_step_failed() {
        let s = snap(
            vec![
                step(ToolCategory::GoogleDrive, D),
                step(ToolCategory::Command, R),
            ],
            None,
        );
        assert_eq!(
            render(&s, Duration::from_secs(600), RenderState::Stopped),
            "✗ Stopped (10:00)\n✓ Google Drive\n✗ Running a command"
        );
    }

    #[test]
    fn stopped_marks_last_step_when_none_running() {
        let s = snap(
            vec![
                step(ToolCategory::GoogleDrive, D),
                step(ToolCategory::Command, D),
            ],
            None,
        );
        assert_eq!(
            render(&s, Duration::from_secs(1), RenderState::Stopped),
            "✗ Stopped (0:01)\n✓ Google Drive\n✗ Running a command"
        );
        let empty = snap(vec![], None);
        assert_eq!(
            render(&empty, Duration::from_secs(1), RenderState::Stopped),
            "✗ Stopped (0:01)"
        );
    }

    #[test]
    fn output_never_exceeds_2000_chars() {
        let categories = [
            ToolCategory::Command,
            ToolCategory::Files,
            ToolCategory::GoogleDrive,
            ToolCategory::GoogleCalendar,
            ToolCategory::Schedules,
            ToolCategory::Skills,
            ToolCategory::Other,
        ];
        let steps: Vec<Step> = (0..5_000)
            .map(|i| step(categories[i % categories.len()], [D, R, F][i % 3]))
            .collect();
        let s = snap(steps, Some(&"長".repeat(10_000)));
        for state in [
            RenderState::Running,
            RenderState::Collapsed,
            RenderState::Kept,
            RenderState::Stopped,
        ] {
            let text = render(&s, Duration::from_secs(u64::from(u32::MAX)), state);
            assert!(text.chars().count() <= MAX_MESSAGE_CHARS, "{state:?}");
            assert!(text.lines().count() <= 1 + 1 + MAX_STEP_LINES + 1);
        }
        assert_eq!(
            clamp_chars("a".repeat(2_500), MAX_MESSAGE_CHARS)
                .chars()
                .count(),
            2000
        );
    }

    // ---- observer --------------------------------------------------------

    #[test]
    fn observer_records_steps_and_ignores_unknown_ids() {
        let shared = Shared::default();
        shared.on_event(RunEvent::ModelCall { n: 1 });
        shared.on_event(RunEvent::Narration {
            text: "first\nsecond".into(),
        });
        shared.on_event(RunEvent::ToolStarted {
            id: "a".into(),
            category: ToolCategory::Command,
        });
        shared.on_event(RunEvent::ToolStarted {
            id: "b".into(),
            category: ToolCategory::Files,
        });
        shared.on_event(RunEvent::ToolFinished {
            id: "b".into(),
            ok: false,
        });
        shared.on_event(RunEvent::ToolFinished {
            id: "zzz".into(),
            ok: true,
        });
        let s = shared.snapshot();
        assert_eq!(
            s.steps,
            vec![step(ToolCategory::Command, R), step(ToolCategory::Files, F)]
        );
        assert_eq!(s.narration.as_deref(), Some("first"));
    }

    /// agent-runtime scenario 技能工具: a skill tool's progress step shows
    /// the skills category label.
    #[test]
    fn skill_tool_shows_the_skills_label() {
        let shared = Shared::default();
        shared.on_event(RunEvent::ToolStarted {
            id: "s".into(),
            category: ToolCategory::Skills,
        });
        shared.on_event(RunEvent::ToolFinished {
            id: "s".into(),
            ok: true,
        });
        let s = shared.snapshot();
        assert_eq!(s.steps, vec![step(ToolCategory::Skills, D)]);
        assert_eq!(category_label(ToolCategory::Skills), "Skills");
        assert_eq!(
            render(&s, Duration::ZERO, RenderState::Running),
            "⏳ Working… (0:00)\n✓ Skills"
        );
    }

    // ---- renderer --------------------------------------------------------

    fn conv() -> ConversationRef {
        ConversationRef {
            channel_kind: FakeChannel::KIND.into(),
            channel_key: "chan".into(),
            conversation_key: "thread".into(),
        }
    }

    fn ops(ch: &FakeChannel) -> Vec<ProgressOp> {
        ch.progress.lock().unwrap().clone()
    }

    fn texts(ops: &[ProgressOp]) -> Vec<String> {
        ops.iter()
            .filter_map(|op| match op {
                ProgressOp::Post { text, .. } | ProgressOp::Edit { text, .. } => Some(text.clone()),
                ProgressOp::Delete { .. } => None,
            })
            .collect()
    }

    fn edits(ops: &[ProgressOp]) -> usize {
        ops.iter()
            .filter(|op| matches!(op, ProgressOp::Edit { .. }))
            .count()
    }

    fn start(ch: &Arc<FakeChannel>, display: ProgressDisplay) -> ProgressRenderer {
        ProgressRenderer::start(ch.clone(), conv(), display, ProgressConfig::default())
    }

    fn tool(obs: &Arc<dyn RunObserver>, id: &str, category: ToolCategory) {
        obs.on_event(RunEvent::ToolStarted {
            id: id.into(),
            category,
        });
    }

    fn done(obs: &Arc<dyn RunObserver>, id: &str) {
        obs.on_event(RunEvent::ToolFinished {
            id: id.into(),
            ok: true,
        });
    }

    #[tokio::test(start_paused = true)]
    async fn finishing_before_delay_posts_nothing() {
        let ch = Arc::new(FakeChannel::default());
        for success in [true, false] {
            let p = start(&ch, ProgressDisplay::Keep);
            let obs = p.observer();
            tool(&obs, "a", ToolCategory::Command);
            sleep(Duration::from_secs(2)).await;
            done(&obs, "a");
            p.finish(success).await;
        }
        sleep(Duration::from_secs(30)).await;
        assert!(ops(&ch).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn long_run_shows_steps_and_elapsed_time() {
        let ch = Arc::new(FakeChannel::default());
        let p = start(&ch, ProgressDisplay::Keep);
        let obs = p.observer();
        tool(&obs, "a", ToolCategory::GoogleDrive);
        sleep(Duration::from_secs(1)).await;
        done(&obs, "a");
        sleep(Duration::from_millis(2_500)).await; // t = 3.5: posted
        let posted = texts(&ops(&ch));
        assert_eq!(
            posted,
            vec!["⏳ Working… (0:03)\n✓ Google Drive".to_owned()]
        );

        tool(&obs, "b", ToolCategory::Command);
        sleep(Duration::from_secs(2)).await; // edit at 4.5
        assert_eq!(
            texts(&ops(&ch)).last().unwrap(),
            "⏳ Working… (0:04)\n✓ Google Drive\n▸ Running a command"
        );

        // Idle: the elapsed time is refreshed every 10 seconds.
        sleep(Duration::from_secs(10)).await; // t = 15.5, refresh at 14.5
        assert_eq!(
            texts(&ops(&ch)).last().unwrap(),
            "⏳ Working… (0:14)\n✓ Google Drive\n▸ Running a command"
        );
        done(&obs, "b");
        p.finish(true).await;
        let all = ops(&ch);
        assert!(all.iter().all(|op| match op {
            ProgressOp::Post {
                id, conversation, ..
            }
            | ProgressOp::Edit {
                id, conversation, ..
            }
            | ProgressOp::Delete { id, conversation } =>
                id == "progress-1" && *conversation == conv(),
        }));
        assert_eq!(
            texts(&all).last().unwrap(),
            "✓ Done (0:15)\n✓ Google Drive\n✓ Running a command"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bursts_are_coalesced_into_throttled_edits() {
        let ch = Arc::new(FakeChannel::default());
        let cfg = ProgressConfig::default();
        let p = ProgressRenderer::start(ch.clone(), conv(), ProgressDisplay::Delete, cfg);
        let obs = p.observer();
        sleep(Duration::from_millis(3_100)).await; // posted at 3.0
        assert_eq!(ops(&ch).len(), 1);

        // 20 events within one second.
        for i in 0..20 {
            tool(&obs, &format!("t{i}"), ToolCategory::Command);
            sleep(Duration::from_millis(50)).await;
        }
        // Let the pending edits go out, but stay below the idle refresh.
        sleep(Duration::from_secs(2)).await;
        let n = edits(&ops(&ch));
        let bound =
            (Duration::from_secs(1).as_secs_f64() / cfg.min_edit.as_secs_f64()).ceil() as usize + 1;
        assert!(n >= 1, "the burst is shown");
        assert!(n <= bound, "{n} edits > {bound}");
        assert!(
            texts(&ops(&ch))
                .last()
                .unwrap()
                .contains("▸ Running a command ×20")
        );
        p.finish(true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn off_posts_nothing() {
        let ch = Arc::new(FakeChannel::default());
        let p = start(&ch, ProgressDisplay::Off);
        let obs = p.observer();
        tool(&obs, "a", ToolCategory::Command);
        sleep(Duration::from_secs(60)).await;
        p.finish(false).await;
        assert!(ops(&ch).is_empty());
    }

    async fn long_run(display: ProgressDisplay, success: bool) -> Vec<ProgressOp> {
        let ch = Arc::new(FakeChannel::default());
        let p = start(&ch, display);
        let obs = p.observer();
        for i in 0..4 {
            tool(&obs, &format!("c{i}"), ToolCategory::Command);
            done(&obs, &format!("c{i}"));
        }
        tool(&obs, "f", ToolCategory::Files);
        sleep(Duration::from_secs(73)).await;
        if success {
            done(&obs, "f");
        }
        p.finish(success).await;
        ops(&ch)
    }

    #[tokio::test(start_paused = true)]
    async fn delete_on_success() {
        let all = long_run(ProgressDisplay::Delete, true).await;
        assert!(matches!(all.first(), Some(ProgressOp::Post { .. })));
        assert_eq!(
            all.last(),
            Some(&ProgressOp::Delete {
                conversation: conv(),
                id: "progress-1".into()
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn collapse_on_success() {
        let all = long_run(ProgressDisplay::Collapse, true).await;
        assert_eq!(texts(&all).last().unwrap(), "✓ Done · 5 steps · 1:13");
        assert!(!all.iter().any(|op| matches!(op, ProgressOp::Delete { .. })));
    }

    #[tokio::test(start_paused = true)]
    async fn keep_on_success() {
        let all = long_run(ProgressDisplay::Keep, true).await;
        assert_eq!(
            texts(&all).last().unwrap(),
            "✓ Done (1:13)\n✓ Running a command ×4\n✓ Working with files"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failure_keeps_message_and_marks_step() {
        for display in [
            ProgressDisplay::Delete,
            ProgressDisplay::Collapse,
            ProgressDisplay::Keep,
        ] {
            let all = long_run(display, false).await;
            assert!(!all.iter().any(|op| matches!(op, ProgressOp::Delete { .. })));
            assert_eq!(
                texts(&all).last().unwrap(),
                "✗ Stopped (1:13)\n✓ Running a command ×4\n✗ Working with files",
                "{display:?}"
            );
        }
    }

    /// Counts `post_progress` calls of an adapter without progress support.
    #[derive(Default)]
    struct Unsupported {
        inner: FakeChannel,
        posts: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ChannelAdapter for Unsupported {
        fn kind(&self) -> &'static str {
            "unsupported"
        }
        async fn run(
            &self,
            handler: Arc<dyn agents_core::channel::InboundHandler>,
        ) -> Result<(), agents_core::channel::ChannelError> {
            self.inner.run(handler).await
        }
        async fn send(
            &self,
            target: agents_core::channel::OutboundTarget,
            msg: agents_core::channel::OutboundMessage,
        ) -> Result<ConversationRef, agents_core::channel::ChannelError> {
            self.inner.send(target, msg).await
        }
        async fn indicate_working(
            &self,
            c: &ConversationRef,
        ) -> Result<(), agents_core::channel::ChannelError> {
            self.inner.indicate_working(c).await
        }
        async fn post_progress(
            &self,
            c: &ConversationRef,
            text: &str,
        ) -> Result<Option<String>, agents_core::channel::ChannelError> {
            self.posts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.post_progress(c, text).await
        }
        async fn edit_progress(
            &self,
            c: &ConversationRef,
            id: &str,
            text: &str,
        ) -> Result<(), agents_core::channel::ChannelError> {
            self.inner.edit_progress(c, id, text).await
        }
        async fn delete_progress(
            &self,
            c: &ConversationRef,
            id: &str,
        ) -> Result<(), agents_core::channel::ChannelError> {
            self.inner.delete_progress(c, id).await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unsupported_channel_stops_after_one_post_attempt() {
        let ch = Arc::new(Unsupported::default());
        ch.inner
            .progress_unsupported
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let p = ProgressRenderer::start(
            ch.clone(),
            conv(),
            ProgressDisplay::Keep,
            ProgressConfig::default(),
        );
        let obs = p.observer();
        for i in 0..5 {
            tool(&obs, &format!("t{i}"), ToolCategory::Command);
            sleep(Duration::from_secs(10)).await;
        }
        p.finish(false).await;
        assert_eq!(ch.posts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(ch.inner.progress.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn failing_post_stops_quietly() {
        let ch = Arc::new(FakeChannel::default());
        ch.fail_progress(Some("missing permission"));
        let p = start(&ch, ProgressDisplay::Keep);
        let obs = p.observer();
        tool(&obs, "a", ToolCategory::Command);
        sleep(Duration::from_secs(30)).await;
        p.finish(true).await;
        // Only the failed post; no edit of a message that does not exist.
        assert_eq!(ops(&ch).len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failing_edits_and_delete_do_not_panic() {
        for display in [ProgressDisplay::Delete, ProgressDisplay::Collapse] {
            let ch = Arc::new(FakeChannel::default());
            let p = start(&ch, display);
            let obs = p.observer();
            sleep(Duration::from_secs(4)).await; // posted
            ch.fail_progress(Some("rate limited"));
            tool(&obs, "a", ToolCategory::Command);
            sleep(Duration::from_secs(25)).await;
            done(&obs, "a");
            p.finish(true).await;
            let all = ops(&ch);
            assert!(edits(&all) >= 1);
            match display {
                ProgressDisplay::Delete => {
                    assert!(matches!(all.last(), Some(ProgressOp::Delete { .. })))
                }
                _ => assert_eq!(texts(&all).last().unwrap(), "✓ Done · 1 step · 0:29"),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pending_edit_is_dropped_at_finish() {
        let ch = Arc::new(FakeChannel::default());
        let p = start(&ch, ProgressDisplay::Delete);
        let obs = p.observer();
        sleep(Duration::from_millis(3_100)).await; // posted at 3.0
        tool(&obs, "a", ToolCategory::Command); // edit would go out at 4.5
        sleep(Duration::from_millis(500)).await;
        p.finish(true).await;
        let all = ops(&ch);
        assert_eq!(edits(&all), 0);
        assert!(matches!(all.last(), Some(ProgressOp::Delete { .. })));
    }

    /// A channel whose progress operations never complete.
    struct Hanging;

    #[async_trait::async_trait]
    impl ChannelAdapter for Hanging {
        fn kind(&self) -> &'static str {
            "hanging"
        }
        async fn run(
            &self,
            _: Arc<dyn agents_core::channel::InboundHandler>,
        ) -> Result<(), agents_core::channel::ChannelError> {
            Ok(())
        }
        async fn send(
            &self,
            _: agents_core::channel::OutboundTarget,
            _: agents_core::channel::OutboundMessage,
        ) -> Result<ConversationRef, agents_core::channel::ChannelError> {
            Ok(conv())
        }
        async fn indicate_working(
            &self,
            _: &ConversationRef,
        ) -> Result<(), agents_core::channel::ChannelError> {
            Ok(())
        }
        async fn post_progress(
            &self,
            _: &ConversationRef,
            _: &str,
        ) -> Result<Option<String>, agents_core::channel::ChannelError> {
            std::future::pending().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn finish_gives_up_after_timeout() {
        let cfg = ProgressConfig::default();
        let p = ProgressRenderer::start(Arc::new(Hanging), conv(), ProgressDisplay::Keep, cfg);
        sleep(Duration::from_secs(5)).await; // the post hangs
        let before = Instant::now();
        p.finish(true).await;
        assert_eq!(before.elapsed(), cfg.finish_timeout);
    }
}
