//! Background conversation compaction (conversation-compaction D2-D4,
//! compaction-platform-summary D1-D5).
//!
//! After a run completes on a Claude provider and its last model call's
//! prompt reached `trigger_prompt_tokens`, the loop starts a background
//! task that turns the older part of the conversation into a plain-text
//! transcript ([`transcript`]) and asks a model for a summary in an
//! ordinary request (no tools, no context editing, no provider
//! compaction). The summary is stored in `conversation_compactions` as a
//! `platform` record (`{"type":"text","text":…}`); later runs start with
//! one user text `[先前對話摘要]\n<summary>` merged with the stored messages
//! after it ([`request_history`]). `messages` itself stays append-only.
//!
//! - Cached summary request (idle-warm-compaction D1): the loop keeps each
//!   conversation's last model request and its reply ([`LastRequest`]).
//!   When it is still there and the summary model is that request's model,
//!   the summary request is that request unchanged (tools, system,
//!   thinking, context editing, prompt caching) plus the reply and one user
//!   message with [`CACHED_SUMMARY_INSTRUCTIONS`], so its input is mostly
//!   read from the provider cache. Otherwise (another summary model, or
//!   nothing kept, e.g. after a restart) the transcript request above is
//!   sent. A reply that calls a tool is no summary; no tool ever runs.
//! - Idle compaction (idle-warm-compaction D3/D4): when a run's last call
//!   was large enough but below the threshold, a timer ([`IdleTimers`])
//!   fires `idle_after_secs` after that call started, before the provider
//!   cache expires, and runs the same [`Job`] with the kept request
//!   (trigger `idle`). It is given up past [`IDLE_GIVE_UP_SECS`] and
//!   cancelled when the next run of the conversation starts. An idle
//!   summary records when its request started (`prefix_read_at`) and is
//!   only used once the prefix that request read has left the cache.
//! - Cut ([`plan`]): the most recent `keep_recent_runs` runs stay verbatim.
//!   A run starts with a user message that carries anything other than
//!   `tool_result` blocks; everything before the cut (including repair
//!   messages) is summarized, so a tool call and its result never end up on
//!   different sides.
//! - Summary model: the run's model, effort and credentials; when
//!   `[model_provider.compaction] model` is set that model goes first, and
//!   the run's model retries once when it is rejected or returns no
//!   summary (D4). Every call is metered with the price of the model used.
//! - Single flight: at most one compaction per conversation at a time
//!   ([`Flights`]); runs never wait for one.
//! - Any failure leaves the conversation as it was (logged as `warn`,
//!   without content); the next run sends the history it would have sent.
//!   After [`MAX_FAILED_COMPACTIONS`] failed compactions in a row the
//!   conversation is no longer compacted until the platform restarts.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use agents_core::config::{CompactionConfig, IDLE_AFTER_SECS_RANGE, PricingEntry};
use agents_core::{AgentSpec, RunId};
use agents_model::{
    MessagesRequest, ModelProvider, PLATFORM_IMAGE_BLOCK, ProviderError, ProviderKind, StopReason,
    provider_model_id,
};
use agents_store::{
    CallKind, CompactionKind, CompactionRecord, CompactionTrigger, Conversation, ConversationId,
    CredentialSource, KeptToolResults, MessageRole, NewCompaction, Store, StoredMessage,
};
use serde_json::{Value, json};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::Instant;

use crate::budget::BudgetGuard;
use crate::history::merged_messages;
use crate::metering::{Meter, Pricing};
use crate::trace::{
    CompactionEvent, CompactionSkippedEvent, RunTrace, SKIP_TOO_LITTLE, TraceEvent, TraceUsage,
};

/// The platform's fixed summary instructions, sent as the `system` prompt
/// of the summary request (D1): the summary replaces the older messages
/// for the model, so it must keep what later runs need, and it ends with an
/// identifier list (it kept more identifiers in the 1.1 spike).
///
/// compaction-summary-size D1: a hard length limit (prod summaries ran 3-4x
/// the old target and grew with every fold), and only identifiers that no
/// tool can return again: Google Drive ids are left out, since
/// `gdrive_list_files` lists every file and folder the agent can access.
pub const COMPACTION_INSTRUCTIONS: &str = "\
You summarize a conversation between a user and an AI agent so that the summary can replace \
the earlier messages for the agent. The conversation is given as a transcript: entries start \
with [先前摘要] (an earlier summary), [使用者] (the user), [助理] (the agent), \
[工具呼叫 name] (a tool call and its arguments), [工具結果] (a tool's result) or \
[圖片：name] (an image the user sent). Long tool payloads were cut. \
Write the summary in the language the conversation uses (for example Traditional Chinese \
when the user writes in Traditional Chinese). Fold the earlier summary, if any, into the new one. \
Keep: the user's preferences and standing instructions; decisions made and their reasons; \
requests that are still open or in progress. \
The summary must not exceed about 2,000 tokens (about 3,000 Chinese characters); when it would, \
shorten the details of finished work first, and keep preferences, standing instructions and open \
requests. \
Keep an identifier verbatim only when an open request needs it and no tool can return it again \
(for example calendar ids and event ids, schedule ids, skill names, file paths, URLs). Do not \
list Google Drive file or folder ids: write once that the agent can get them with \
gdrive_list_files, which lists every Drive file and folder it can access. \
End the summary with an identifier list (識別碼清單) of only those identifiers, one per line, \
each followed by a few words on what it is. \
Do not call any tools. Output only the summary.";

/// The summary instructions of a cached summary request (idle-warm-
/// compaction D1), sent as the last user message after the conversation's
/// last request and its reply. They ask for a short summary of the part
/// before the latest user request (that part stays verbatim), folding in
/// an earlier summary, ending with the identifier list, and for no tool
/// call. Same length limit and identifier rule as
/// [`COMPACTION_INSTRUCTIONS`] (compaction-summary-size D1).
pub const CACHED_SUMMARY_INSTRUCTIONS: &str = "\
[平台指示：對話摘要] 這不是使用者的訊息。請把到目前為止的對話整理成一份精簡摘要，\
之後它會取代較早的訊息；最近一次使用者請求及你對它的處理會原樣保留，請著重在那之前的部分。\
如果對話開頭有 [先前對話摘要]，請把它合併進新的摘要。\
用對話使用的語言撰寫（使用者寫繁體中文時用繁體中文）。\
保留：使用者的偏好與長期指示；已做的決定與原因；尚未完成或進行中的事項。\
摘要不得超過約 2,000 token（中文約 3,000 字）；超過時先刪減已完成事項的細節，\
偏好、長期指示與進行中的事項要保留。\
識別碼只在進行中的事項需要、且無法再用工具查回時才逐字保留（例如行事曆 id 與活動 id、\
排程 id、技能名稱、檔案路徑、URL）。不要列出 Google Drive 檔案或資料夾 id，\
只寫一句：需要時用 gdrive_list_files 查詢（它會列出你能存取的全部 Drive 檔案與資料夾）。\
摘要最後附上識別碼清單，只列上述識別碼：每行一個，後面用幾個字說明它是什麼。\
不要呼叫任何工具，只輸出摘要。";

/// First line of the user text that carries a stored summary at the start
/// of a compacted history (D5).
pub const SUMMARY_PREFIX: &str = "[先前對話摘要]";

/// Transcript labels (D1).
const PREVIOUS_SUMMARY_LABEL: &str = "[先前摘要]";
const USER_LABEL: &str = "[使用者]";
const ASSISTANT_LABEL: &str = "[助理]";
const TOOL_RESULT_LABEL: &str = "[工具結果]";

/// Consecutive failed compactions (every attempt of each failed) after
/// which a conversation is no longer compacted until the platform restarts
/// (D4).
pub(crate) const MAX_FAILED_COMPACTIONS: u32 = 2;

/// Whether runs on `kind` are compacted: the Claude providers (Anthropic
/// API, Bedrock, also with a tenant key), never OpenAI.
pub(crate) fn supports_compaction(kind: ProviderKind) -> bool {
    match kind {
        ProviderKind::Anthropic | ProviderKind::Bedrock => true,
        ProviderKind::OpenAi => false,
    }
}

/// Prompt size of a call: input plus cache read plus cache creation tokens
/// (the size after context editing, D2).
pub(crate) fn prompt_tokens(usage: &agents_model::Usage) -> u64 {
    usage.input_tokens + usage.cache_read_input_tokens + usage.cache_creation_input_tokens
}

/// Whether `req` is a summary request made by a compaction: a transcript
/// request (its system prompt is [`COMPACTION_INSTRUCTIONS`]) or a cached
/// one ([`is_cached_summary_request`]); for tests and fakes that route
/// summary calls separately from ordinary turns.
pub fn is_summary_request(req: &MessagesRequest) -> bool {
    req.system
        .first()
        .and_then(|b| b.get("text"))
        .and_then(Value::as_str)
        == Some(COMPACTION_INSTRUCTIONS)
        || is_cached_summary_request(req)
}

/// Whether `req` is a cached summary request (idle-warm-compaction D1): its
/// last message is the user text [`CACHED_SUMMARY_INSTRUCTIONS`].
pub fn is_cached_summary_request(req: &MessagesRequest) -> bool {
    req.messages.last().is_some_and(|m| {
        m.get("role").and_then(Value::as_str) == Some("user")
            && m.get("content")
                .and_then(Value::as_array)
                .and_then(|blocks| blocks.last())
                .and_then(|b| b.get("text"))
                .and_then(Value::as_str)
                == Some(CACHED_SUMMARY_INSTRUCTIONS)
    })
}

/// A conversation's last model request and its reply (idle-warm-compaction
/// D1), kept so that a summary request can repeat that request's exact
/// prefix and read it from the provider cache.
#[derive(Debug, Clone)]
pub(crate) struct LastRequest {
    /// The request exactly as it was sent (after any context editing retry).
    pub request: MessagesRequest,
    /// The reply's content blocks (thinking included, no tool call).
    pub reply: Vec<Value>,
    /// When the call started; the provider cache TTL counts from there,
    /// and so does the idle timer (idle-warm-compaction D3).
    pub started_at: Instant,
}

impl LastRequest {
    /// The cached summary request (D1): the request unchanged, then the
    /// reply as an assistant turn and [`CACHED_SUMMARY_INSTRUCTIONS`] as a
    /// user turn. Only `max_tokens` changes; `tool_choice` and everything
    /// else stay, since a change would invalidate the cached messages.
    fn summary_request(&self, max_tokens: u32) -> MessagesRequest {
        let mut req = self.request.clone();
        req.messages
            .push(json!({"role": "assistant", "content": self.reply}));
        req.messages.push(json!({
            "role": "user",
            "content": [{"type": "text", "text": CACHED_SUMMARY_INSTRUCTIONS}],
        }));
        req.max_tokens = max_tokens;
        req
    }
}

/// The [`LastRequest`] of each conversation (at most one): written when a
/// run ends, removed when the next run of the conversation starts or a
/// compaction takes it.
#[derive(Clone, Default)]
pub(crate) struct LastRequests(Arc<Mutex<HashMap<ConversationId, LastRequest>>>);

impl LastRequests {
    fn lock(&self) -> MutexGuard<'_, HashMap<ConversationId, LastRequest>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keeps `last` for `conversation`, replacing what was kept.
    pub(crate) fn put(&self, conversation: ConversationId, last: LastRequest) {
        self.lock().insert(conversation, last);
    }

    /// Removes and returns what is kept for `conversation`.
    pub(crate) fn take(&self, conversation: ConversationId) -> Option<LastRequest> {
        self.lock().remove(&conversation)
    }

    /// A copy of what is kept for `conversation` (for tests).
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn get(&self, conversation: ConversationId) -> Option<LastRequest> {
        self.lock().get(&conversation).cloned()
    }
}

/// Seconds after the start of a conversation's last model call past which
/// an idle compaction is given up (idle-warm-compaction D3): the provider
/// cache (5 minutes from the start of the request that last read it) may
/// have expired, and the summary request would pay the full input price.
pub(crate) const IDLE_GIVE_UP_SECS: u64 = *IDLE_AFTER_SECS_RANGE.end();

/// Waits until `after` past `started` (the start of the conversation's
/// last model call, D3) and tells whether the idle compaction may still go
/// ahead: `false` once the clock is past [`IDLE_GIVE_UP_SECS`] after
/// `started` (the timer was late, e.g. under load, or the call itself ran
/// that long).
pub(crate) async fn idle_wait(started: Instant, after: Duration) -> bool {
    tokio::time::sleep_until(started + after).await;
    Instant::now() <= started + Duration::from_secs(IDLE_GIVE_UP_SECS)
}

#[derive(Default)]
struct IdleTimersInner {
    next: u64,
    /// The pending timer of each conversation, with the token it was
    /// scheduled under.
    timers: HashMap<ConversationId, (u64, AbortHandle)>,
}

/// The pending idle compaction timer of each conversation (at most one,
/// idle-warm-compaction D3): scheduled when a run ends, cancelled when the
/// next run of the conversation starts. Timers are not waited for by
/// [`Flights::wait_idle`]; the compaction a timer starts is.
#[derive(Clone, Default)]
pub(crate) struct IdleTimers(Arc<Mutex<IdleTimersInner>>);

impl IdleTimers {
    fn lock(&self) -> MutexGuard<'_, IdleTimersInner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Spawns `task` as the timer of `conversation`, aborting a pending
    /// one.
    pub(crate) fn schedule(
        &self,
        conversation: ConversationId,
        task: impl Future<Output = ()> + Send + 'static,
    ) {
        let mut inner = self.lock();
        inner.next += 1;
        let token = inner.next;
        let timers = self.clone();
        // Spawned under the lock, so the task cannot finish (and remove
        // its entry) before the entry exists.
        let handle = tokio::spawn(async move {
            task.await;
            timers.finished(conversation, token);
        });
        if let Some((_, old)) = inner
            .timers
            .insert(conversation, (token, handle.abort_handle()))
        {
            old.abort();
        }
    }

    /// Aborts the pending timer of `conversation`; whether there was one.
    pub(crate) fn cancel(&self, conversation: ConversationId) -> bool {
        let removed = self.lock().timers.remove(&conversation);
        removed.map(|(_, timer)| timer.abort()).is_some()
    }

    /// Removes the entry of a timer that ran to its end (unless another
    /// timer replaced it).
    fn finished(&self, conversation: ConversationId, token: u64) {
        let mut inner = self.lock();
        if inner
            .timers
            .get(&conversation)
            .is_some_and(|(t, _)| *t == token)
        {
            inner.timers.remove(&conversation);
        }
    }

    /// Whether a timer of `conversation` is pending (for tests).
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn pending(&self, conversation: ConversationId) -> bool {
        self.lock().timers.contains_key(&conversation)
    }
}

/// The summary text of a usable record (D5): a `platform` record's text
/// block, or the `content` of a `provider` record's compaction block from
/// before platform summaries (its signature is never sent, so it cannot be
/// rejected). Blank text and provider text with U+FFFD are not used.
fn summary_text(record: &CompactionRecord) -> Option<&str> {
    let (block_type, field) = match record.kind {
        CompactionKind::Platform => ("text", "text"),
        CompactionKind::Provider => ("compaction", "content"),
    };
    if record.block.get("type").and_then(Value::as_str) != Some(block_type) {
        return None;
    }
    let text = record.block.get(field).and_then(Value::as_str)?;
    if text.trim().is_empty()
        || (record.kind == CompactionKind::Provider && text.contains('\u{FFFD}'))
    {
        return None;
    }
    Some(text)
}

/// The request `messages` for `history` (D5): with a usable compaction
/// `record`, one user text `[先前對話摘要]\n<summary>` followed by the
/// stored messages with `seq > through_seq`; without one, the whole
/// history. The kept tail starts with a user message (a run start), which
/// the merge of consecutive same-role messages joins with the summary, so
/// roles keep alternating.
///
/// With `window` (line-history-window D1/D2), only the messages from the
/// `window`-th last run start on are sent; the summary only while it
/// reaches up to that start (no skipped messages in between).
#[cfg(test)]
pub(crate) fn request_history(
    record: Option<&CompactionRecord>,
    history: &[StoredMessage],
    window: Option<usize>,
) -> Vec<Value> {
    request_history_with_summary(record, history, window).0
}

/// [`request_history`], plus the summary text (`[先前對話摘要]\n<summary>`)
/// merged into the messages, if one was (run-cost-trace D4: measured
/// apart from the rest of the history).
pub(crate) fn request_history_with_summary(
    record: Option<&CompactionRecord>,
    history: &[StoredMessage],
    window: Option<usize>,
) -> (Vec<Value>, Option<String>) {
    let start = window.and_then(|runs| window_start(history, runs));
    let record = record.filter(|r| start.is_none_or(|s| r.through_seq.saturating_add(1) >= s));
    let Some((record, text)) = record.and_then(|r| summary_text(r).map(|t| (r, t))) else {
        let messages = match start {
            Some(s) => merged_messages(history.iter().filter(|m| m.seq >= s)),
            None => merged_messages(history),
        };
        return (messages, None);
    };
    let merged = format!("{SUMMARY_PREFIX}\n{text}");
    let summary = StoredMessage {
        seq: record.through_seq,
        role: MessageRole::User,
        content: json!([{"type": "text", "text": merged}]),
    };
    let tail: Vec<Cow<'_, StoredMessage>> = history
        .iter()
        .filter(|m| m.seq > record.through_seq)
        .map(|m| match record.kept_tool_results {
            Some(kept) if m.seq <= kept.kept_through_seq => {
                cut_kept_message(m, kept.max_chars as usize)
                    .map_or(Cow::Borrowed(m), |(cut, _, _)| Cow::Owned(cut))
            }
            _ => Cow::Borrowed(m),
        })
        .collect();
    let messages =
        merged_messages(std::iter::once(&summary).chain(tail.iter().map(|m| m.as_ref())));
    (messages, Some(merged))
}

/// Appended to a kept tool result's text cut by
/// [`request_history_with_summary`] (compaction-clear-kept-tool-results
/// D2). Fixed, so every request using one summary has the same bytes.
pub const KEPT_TOOL_RESULT_CUT_NOTE: &str =
    "…[此工具結果已因對話壓縮截斷；需要完整內容請重新呼叫工具]";

/// `m` with its `tool_result` blocks cut to `max_chars`
/// ([`cut_tool_result`] with [`KEPT_TOOL_RESULT_CUT_NOTE`]); `None` when
/// nothing is longer. Also the number of tool results cut and of
/// characters cut off.
fn cut_kept_message(m: &StoredMessage, max_chars: usize) -> Option<(StoredMessage, usize, usize)> {
    if m.role != MessageRole::User {
        return None;
    }
    let Value::Array(blocks) = &m.content else {
        return None;
    };
    let (mut results, mut removed) = (0, 0);
    let content: Vec<Value> = blocks
        .iter()
        .map(|b| {
            if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                return b.clone();
            }
            match cut_tool_result(b, max_chars, KEPT_TOOL_RESULT_CUT_NOTE) {
                Some((cut, n)) => {
                    results += 1;
                    removed += n;
                    cut
                }
                None => b.clone(),
            }
        })
        .collect();
    (results > 0).then(|| {
        let cut = StoredMessage {
            seq: m.seq,
            role: m.role,
            content: Value::Array(content),
        };
        (cut, results, removed)
    })
}

/// How many tool results in `history` after `through_seq` a summary with
/// `max_chars` would cut, and how many characters it would cut off
/// (compaction-clear-kept-tool-results D4; only counts, for the log).
pub(crate) fn kept_cut_stats(
    history: &[StoredMessage],
    through_seq: u32,
    max_chars: usize,
) -> (usize, usize) {
    history
        .iter()
        .filter(|m| m.seq > through_seq)
        .filter_map(|m| cut_kept_message(m, max_chars))
        .fold((0, 0), |(r, c), (_, results, removed)| {
            (r + results, c + removed)
        })
}

/// The `seq` of the `runs`-th last run start of `history` (D1); `None`
/// when `runs` is 0 or there are no more than `runs` run starts, i.e.
/// nothing is left out.
fn window_start(history: &[StoredMessage], runs: usize) -> Option<u32> {
    if runs == 0 {
        return None;
    }
    let starts: Vec<u32> = history
        .iter()
        .filter(|m| starts_run(m))
        .map(|m| m.seq)
        .collect();
    let index = starts.len().checked_sub(runs)?;
    // The first message is a run start too when nothing precedes it, so
    // only a later start actually leaves messages out.
    let start = starts[index];
    history
        .first()
        .is_some_and(|m| m.seq < start)
        .then_some(start)
}

/// Whether a user message starts a run: it carries anything other than
/// `tool_result` blocks (D3). Repair messages hold only `tool_result`s.
fn starts_run(m: &StoredMessage) -> bool {
    if m.role != MessageRole::User {
        return false;
    }
    match &m.content {
        Value::Array(blocks) => blocks
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) != Some("tool_result")),
        _ => true,
    }
}

/// What one compaction summarizes (D3).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Plan {
    /// Highest `seq` the new summary covers (`cut - 1`).
    pub through_seq: u32,
    /// Stored messages with `previous through_seq < seq < cut`.
    pub messages: Vec<StoredMessage>,
}

/// The cut for `history` (D3): the `seq` of the `keep_recent_runs`-th last
/// run start (`0`: after the last message). `None` when nothing new lies
/// between the previous summary (`prev_through`) and the cut, or there are
/// fewer runs than are to be kept.
pub(crate) fn plan(
    history: &[StoredMessage],
    prev_through: Option<u32>,
    keep_recent_runs: u64,
) -> Option<Plan> {
    let cut = if keep_recent_runs == 0 {
        history.last()?.seq.checked_add(1)?
    } else {
        let starts: Vec<u32> = history
            .iter()
            .filter(|m| starts_run(m))
            .map(|m| m.seq)
            .collect();
        let keep = usize::try_from(keep_recent_runs).ok()?;
        let index = starts.len().checked_sub(keep)?;
        starts[index]
    };
    let messages: Vec<StoredMessage> = history
        .iter()
        .filter(|m| prev_through.is_none_or(|p| m.seq > p) && m.seq < cut)
        .cloned()
        .collect();
    (!messages.is_empty()).then(|| Plan {
        through_seq: cut - 1,
        messages,
    })
}

/// Serialized size of a JSON value in bytes (0 if it cannot be
/// serialized, which never happens for stored messages).
fn json_bytes(v: &impl serde::Serialize) -> usize {
    serde_json::to_vec(v).map_or(0, |b| b.len())
}

/// The estimated tokens of the messages a compaction would summarize
/// (compaction-summary-size D2): `prompt_tokens` (the last request's real
/// prompt size) times the share `part_bytes` has of `total_bytes`, the
/// serialized size of what that prompt was built from. No tokenizer is
/// needed; the share is capped at 1 (e.g. messages outside a history
/// window were never sent). An empty `total_bytes` gives `prompt_tokens`.
pub(crate) fn estimate_summarized_tokens(
    prompt_tokens: u64,
    part_bytes: usize,
    total_bytes: usize,
) -> u64 {
    if total_bytes == 0 {
        return prompt_tokens;
    }
    let part = part_bytes.min(total_bytes) as u128;
    let est = u128::from(prompt_tokens) * part / total_bytes as u128;
    u64::try_from(est).unwrap_or(u64::MAX)
}

/// Serialized size of the request `prompt_tokens_before` was measured on
/// (compaction-summary-size D2): the kept last request's system, tools and
/// messages; without one (e.g. after a restart) the messages the next run
/// would send, which leaves out system and tools and so estimates high,
/// towards compacting as before.
fn request_bytes(
    last: Option<&LastRequest>,
    prev: Option<&CompactionRecord>,
    history: &[StoredMessage],
) -> usize {
    match last {
        Some(l) => {
            json_bytes(&l.request.system)
                + json_bytes(&l.request.tools)
                + json_bytes(&l.request.messages)
        }
        None => json_bytes(&request_history_with_summary(prev, history, None).0),
    }
}

/// Longest tool call input (serialized) or tool result text, in
/// characters, kept in the summary transcript (conversation-compaction D5,
/// compaction-platform-summary D1). The messages are replaced by the
/// summary, so their full tool payloads only add cost.
pub(crate) const SUMMARY_TOOL_MAX_CHARS: usize = 2_000;

const SUMMARY_TRUNCATED_NOTE: &str = "…[truncated for the summary]";

/// `m` as the summary transcript renders it (D1): thinking blocks dropped,
/// tool call inputs and tool result texts longer than
/// [`SUMMARY_TOOL_MAX_CHARS`] cut down. Other blocks (text, images) are
/// unchanged.
pub(crate) fn slim_for_summary(m: &StoredMessage) -> StoredMessage {
    let content = match &m.content {
        Value::Array(blocks) => Value::Array(
            blocks
                .iter()
                .filter(|b| {
                    !matches!(
                        b.get("type").and_then(Value::as_str),
                        Some("thinking" | "redacted_thinking")
                    )
                })
                .map(slim_block)
                .collect(),
        ),
        other => other.clone(),
    };
    StoredMessage {
        seq: m.seq,
        role: m.role,
        content,
    }
}

fn slim_block(b: &Value) -> Value {
    match b.get("type").and_then(Value::as_str) {
        Some("tool_use") => {
            let input = b.get("input").cloned().unwrap_or(Value::Null);
            let serialized = input.to_string();
            if serialized.chars().count() <= SUMMARY_TOOL_MAX_CHARS {
                return b.clone();
            }
            let mut out = b.clone();
            out["input"] = json!({"truncated_input": truncate_chars(&serialized)});
            out
        }
        Some("tool_result") => cut_tool_result(b, SUMMARY_TOOL_MAX_CHARS, SUMMARY_TRUNCATED_NOTE)
            .map_or_else(|| b.clone(), |(cut, _)| cut),
        _ => b.clone(),
    }
}

fn truncate_chars(s: &str) -> String {
    cut_text(s, SUMMARY_TOOL_MAX_CHARS, SUMMARY_TRUNCATED_NOTE)
}

/// The first `max_chars` characters of `s` followed by `note`.
fn cut_text(s: &str, max_chars: usize, note: &str) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    out.push_str(note);
    out
}

/// `b` (a `tool_result` block) with every text longer than `max_chars`
/// characters cut to that length followed by `note`
/// (compaction-clear-kept-tool-results D2): a string `content`, or the
/// `text` blocks of a block-list `content`. Other blocks (images) and
/// fields (`tool_use_id`, `is_error`) stay. `None` when nothing is longer;
/// otherwise also the number of characters cut off.
fn cut_tool_result(b: &Value, max_chars: usize, note: &str) -> Option<(Value, usize)> {
    let mut removed = 0;
    let mut cut = |t: &str| -> Option<String> {
        let len = t.chars().count();
        (len > max_chars).then(|| {
            removed += len - max_chars;
            cut_text(t, max_chars, note)
        })
    };
    let content = match b.get("content") {
        Some(Value::String(s)) => Value::String(cut(s)?),
        Some(Value::Array(inner)) => {
            let blocks: Vec<Value> = inner
                .iter()
                .map(|c| match c.get("text").and_then(Value::as_str) {
                    Some(t) if c.get("type").and_then(Value::as_str) == Some("text") => {
                        cut(t).map_or_else(|| c.clone(), |t| json!({"type": "text", "text": t}))
                    }
                    _ => c.clone(),
                })
                .collect();
            Value::Array(blocks)
        }
        _ => return None,
    };
    if removed == 0 {
        return None;
    }
    let mut out = b.clone();
    out["content"] = content;
    Some((out, removed))
}

/// The transcript a summary request sends (D1): the previous summary (if
/// any) first, then the messages to summarize after [`slim_for_summary`],
/// one entry per content block, entries separated by a blank line:
/// `[使用者] …` / `[助理] …` for text, `[工具呼叫 name] <arguments>`,
/// `[工具結果] …`, and `[圖片：name]` in place of an image. Thinking is
/// dropped; blocks without content to summarize are left out.
pub(crate) fn transcript(previous: Option<&str>, messages: &[StoredMessage]) -> String {
    let mut entries: Vec<String> = Vec::new();
    if let Some(previous) = previous {
        entries.push(format!("{PREVIOUS_SUMMARY_LABEL}\n{previous}"));
    }
    for m in messages {
        let label = match m.role {
            MessageRole::User => USER_LABEL,
            MessageRole::Assistant => ASSISTANT_LABEL,
        };
        match &slim_for_summary(m).content {
            Value::String(text) => push_text(&mut entries, label, text),
            Value::Array(blocks) => {
                for b in blocks {
                    push_block(&mut entries, label, b);
                }
            }
            _ => {}
        }
    }
    entries.join("\n\n")
}

fn push_text(entries: &mut Vec<String>, label: &str, text: &str) {
    if !text.trim().is_empty() {
        entries.push(format!("{label} {text}"));
    }
}

fn str_field<'a>(b: &'a Value, key: &str) -> &'a str {
    b.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn push_block(entries: &mut Vec<String>, label: &str, b: &Value) {
    match b.get("type").and_then(Value::as_str) {
        Some("text") => push_text(entries, label, str_field(b, "text")),
        Some("tool_use") => {
            let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
            // An input cut by `slim_for_summary` is shown as the cut text.
            let args = match input.as_object() {
                Some(o) if o.len() == 1 && o.contains_key("truncated_input") => {
                    str_field(&input, "truncated_input").to_owned()
                }
                _ => input.to_string(),
            };
            entries.push(format!("[工具呼叫 {}] {args}", str_field(b, "name")));
        }
        Some("tool_result") => {
            entries.push(format!("{TOOL_RESULT_LABEL} {}", tool_result_text(b)));
        }
        Some(PLATFORM_IMAGE_BLOCK) => entries.push(image_placeholder(str_field(b, "name"))),
        Some("image") => entries.push(image_placeholder("")),
        _ => {}
    }
}

fn image_placeholder(name: &str) -> String {
    if name.is_empty() {
        "[圖片]".to_owned()
    } else {
        format!("[圖片：{name}]")
    }
}

fn tool_result_text(b: &Value) -> String {
    match b.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|c| match c.get("type").and_then(Value::as_str) {
                Some("text") => Some(str_field(c, "text").to_owned()),
                Some(PLATFORM_IMAGE_BLOCK) => Some(image_placeholder(str_field(c, "name"))),
                Some("image") => Some(image_placeholder("")),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// A short name of a provider error for logs (never its detail, which may
/// quote the request).
fn error_class(e: &ProviderError) -> &'static str {
    match e {
        ProviderError::Transient { .. } => "transient",
        ProviderError::Auth(_) => "auth",
        ProviderError::QuotaExhausted(_) => "quota_exhausted",
        ProviderError::InvalidRequest(_) => "invalid_request",
        ProviderError::ContextTooLong(_) => "context_too_long",
        ProviderError::Other(_) => "other",
    }
}

#[derive(Default)]
struct FlightsInner {
    active: HashSet<ConversationId>,
    handles: Vec<JoinHandle<()>>,
    /// Consecutive failed compactions per conversation.
    failures: HashMap<ConversationId, u32>,
}

/// Compactions in progress: at most one per conversation (single flight),
/// plus the tasks' handles so tests (and a shutdown) can wait for them.
#[derive(Clone, Default)]
pub(crate) struct Flights(Arc<Mutex<FlightsInner>>);

impl Flights {
    fn lock(&self) -> MutexGuard<'_, FlightsInner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Claims `conversation`; `None` while a compaction of it is running
    /// or after [`MAX_FAILED_COMPACTIONS`] failed compactions in a row.
    pub(crate) fn claim(&self, conversation: ConversationId) -> Option<Flight> {
        let mut inner = self.lock();
        if inner.failures.get(&conversation).copied().unwrap_or(0) >= MAX_FAILED_COMPACTIONS {
            return None;
        }
        inner.active.insert(conversation).then(|| Flight {
            flights: self.clone(),
            conversation,
        })
    }

    /// Counts a failed compaction of `conversation`; returns the count.
    fn failed(&self, conversation: ConversationId) -> u32 {
        let mut inner = self.lock();
        let n = inner.failures.entry(conversation).or_insert(0);
        *n += 1;
        *n
    }

    /// Resets the count after a summary was stored.
    fn succeeded(&self, conversation: ConversationId) {
        self.lock().failures.remove(&conversation);
    }

    /// Spawns `task` without waiting for it.
    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let handle = tokio::spawn(task);
        let mut inner = self.lock();
        inner.handles.retain(|h| !h.is_finished());
        inner.handles.push(handle);
    }

    /// Waits until every compaction started so far (and any started while
    /// waiting) has finished.
    pub(crate) async fn wait_idle(&self) {
        loop {
            let handles = std::mem::take(&mut self.lock().handles);
            if handles.is_empty() {
                return;
            }
            for handle in handles {
                let _ = handle.await;
            }
        }
    }
}

/// A claimed conversation; released when dropped (also when the task
/// panics or is aborted).
pub(crate) struct Flight {
    flights: Flights,
    conversation: ConversationId,
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.flights.lock().active.remove(&self.conversation);
    }
}

/// The price-table provider of `kind` (the core config mirrors it).
fn config_kind(kind: ProviderKind) -> agents_core::config::ProviderKind {
    use agents_core::config::ProviderKind as K;
    match kind {
        ProviderKind::Anthropic => K::Anthropic,
        ProviderKind::Bedrock => K::Bedrock,
        ProviderKind::OpenAi => K::OpenAi,
    }
}

/// A model that may write the summary, with the price table its calls are
/// metered with (D2).
struct SummaryModel {
    model: String,
    pricing: Pricing,
}

/// Why a summary attempt produced no summary.
enum Failure {
    Error(ProviderError),
    /// The response had no complete summary text (refusal, cut off at
    /// `max_tokens`, blank).
    NoSummary(StopReason),
}

impl Failure {
    /// Whether the run's model retries after a separately configured
    /// summary model failed this way (D4): the provider rejected the
    /// request (too long for the model, model not supported) or there was
    /// no summary.
    fn retries_with_run_model(&self) -> bool {
        matches!(
            self,
            Self::Error(ProviderError::ContextTooLong(_) | ProviderError::InvalidRequest(_))
                | Self::NoSummary(_)
        )
    }

    fn error_class(&self) -> Option<&'static str> {
        match self {
            Self::Error(e) => Some(error_class(e)),
            Self::NoSummary(_) => None,
        }
    }

    fn stop_reason(&self) -> Option<&str> {
        match self {
            Self::Error(_) => None,
            Self::NoSummary(stop) => Some(stop.as_str()),
        }
    }
}

/// One background compaction (D1, D2, D4): an ordinary summary request on
/// the run's provider and credentials.
pub(crate) struct Job {
    pub store: Store,
    /// The loop's price table (the platform model's price).
    pub pricing: Pricing,
    pub budget: Arc<dyn BudgetGuard>,
    pub provider: Arc<dyn ModelProvider>,
    pub source: CredentialSource,
    /// The run's agent with the run's model and effort.
    pub agent: AgentSpec,
    pub run_id: RunId,
    pub conversation: Conversation,
    pub effort: &'static str,
    pub config: CompactionConfig,
    /// Prompt size of the run's last model call.
    pub prompt_tokens_before: u64,
    /// The run's trace (run-cost-trace D3): each summary request appends a
    /// `compaction` event, after the run's `run_end`. `None`: not traced.
    pub trace: Option<Arc<RunTrace>>,
    /// The conversation's last request and reply, if still kept
    /// (idle-warm-compaction D1): with it, a summary by its model is a
    /// cached summary request; without it, a transcript request.
    pub last: Option<LastRequest>,
    /// What started this compaction (stored with the summary, traced).
    pub trigger: CompactionTrigger,
}

/// The input of a summary request (idle-warm-compaction D1).
enum SummaryInput<'a> {
    /// The conversation's last request and reply, for its own model.
    Cached(&'a LastRequest),
    /// The plain-text transcript of the messages to summarize.
    Transcript(&'a str),
}

/// A summary a request returned.
struct Summary {
    text: String,
    /// When the request started (a cached one read the conversation's
    /// prefix then, refreshing its cache TTL).
    started_at: chrono::DateTime<chrono::Utc>,
}

impl Job {
    /// The models that may write the summary, in order (D2, D4): the
    /// configured summary model (metered with `[model_provider.compaction.
    /// price]`) when it differs from the run's model and the provider can
    /// serve it, then the run's model (metered with the loop's table).
    fn summary_models(&self) -> (SummaryModel, Option<SummaryModel>) {
        let run = SummaryModel {
            model: self.agent.model.clone(),
            pricing: self.pricing.clone(),
        };
        let Some(model) = self
            .config
            .model
            .as_deref()
            .filter(|m| *m != self.agent.model)
        else {
            return (run, None);
        };
        let kind = self.provider.kind();
        if provider_model_id(kind, model).is_none() {
            tracing::info!(
                agent = %self.agent.id,
                run_id = %self.run_id,
                conversation = %self.conversation.id,
                summary_model = model,
                provider = kind.as_str(),
                "the summary model is not available with this provider; using the run's model"
            );
            return (run, None);
        }
        let pricing = Pricing::new(
            self.config
                .price
                .iter()
                .map(|p| PricingEntry {
                    provider: config_kind(kind),
                    model: model.to_owned(),
                    input_per_mtok_micros: p.input_per_mtok_micros,
                    output_per_mtok_micros: p.output_per_mtok_micros,
                    cache_write_per_mtok_micros: p.cache_write_per_mtok_micros,
                    cache_read_per_mtok_micros: p.cache_read_per_mtok_micros,
                })
                .collect(),
        );
        let configured = SummaryModel {
            model: model.to_owned(),
            pricing,
        };
        (configured, Some(run))
    }

    /// The input of a summary by `with` (idle-warm-compaction D1): the
    /// kept last request when it was sent to `with`'s model (the provider
    /// cache is per model), the transcript otherwise.
    fn input_for<'a>(&'a self, with: &SummaryModel, transcript: &'a str) -> SummaryInput<'a> {
        match &self.last {
            Some(last) if last.request.model == with.model => SummaryInput::Cached(last),
            _ => SummaryInput::Transcript(transcript),
        }
    }

    /// One summary request with `with`. A transcript request (D1): system
    /// = the summary instructions, one user message with the transcript,
    /// no tools, no context editing, no provider compaction, no prompt
    /// caching. A cached request: the kept last request plus its reply and
    /// [`CACHED_SUMMARY_INSTRUCTIONS`] (idle-warm-compaction D1); a reply
    /// with a tool call is no summary, and the tool never runs. Metered as
    /// a compaction call with `with`'s price table, and traced as a
    /// `compaction` event (`fallback`: `with` is the run's model retried
    /// after the configured summary model failed).
    async fn summarize(
        &self,
        with: &SummaryModel,
        input: &SummaryInput<'_>,
        fallback: bool,
        summarized_tokens_est: u64,
    ) -> Result<Summary, Failure> {
        let max_tokens = u32::try_from(self.config.max_tokens).unwrap_or(u32::MAX);
        let req = match input {
            SummaryInput::Cached(last) => last.summary_request(max_tokens),
            SummaryInput::Transcript(transcript) => MessagesRequest::new(with.model.clone())
                .system(vec![
                    json!({"type": "text", "text": COMPACTION_INSTRUCTIONS}),
                ])
                .messages(vec![json!({
                    "role": "user",
                    "content": [{"type": "text", "text": transcript}],
                })])
                .max_tokens(max_tokens)
                .effort(self.effort)
                // The summary request's prefix is never read again (3.6).
                .cache_prompt(false),
        };
        let ts = chrono::Utc::now();
        let begun = std::time::Instant::now();
        let outcome = self.provider.create(&req).await;
        let ms = u64::try_from(begun.elapsed().as_millis()).unwrap_or(u64::MAX);
        Meter {
            store: &self.store,
            pricing: &with.pricing,
            budget: &*self.budget,
            agent: &self.agent,
            run_id: self.run_id,
            conversation: self.conversation.id,
            provider: self.provider.kind(),
            source: self.source,
        }
        .record(&req.model, &outcome.attempts, CallKind::Compaction)
        .await;
        let attempts = outcome.attempts;
        let result = outcome.result.map_err(Failure::Error).and_then(|response| {
            let text = response.text();
            let text = text.trim();
            // A cached request offers the run's tools; a tool call is not
            // a summary (and is never executed).
            let calls_tool = response.tool_uses().next().is_some();
            match response.stop_reason {
                StopReason::EndTurn | StopReason::StopSequence
                    if !text.is_empty() && !calls_tool =>
                {
                    Ok(Summary {
                        text: text.to_owned(),
                        started_at: ts,
                    })
                }
                stop => Err(Failure::NoSummary(stop)),
            }
        });
        // Model, timing and usage only, never the transcript or summary.
        if let Some(trace) = &self.trace {
            trace.event(TraceEvent::Compaction(CompactionEvent {
                ts,
                ms,
                model: req.model.clone(),
                attempts: attempts.iter().map(TraceUsage::from).collect(),
                ok: result.is_ok(),
                fallback,
                trigger: self.trigger.as_str().to_owned(),
                summary_chars: result.as_ref().ok().map(|s| s.text.chars().count() as u64),
                summarized_tokens_est: Some(summarized_tokens_est),
            }));
        }
        result
    }

    /// Whether the quota allows a call (only platform spending is limited).
    async fn quota_allows(&self) -> bool {
        self.source != CredentialSource::Platform || self.budget.allows(&self.agent).await
    }

    /// Runs the compaction; every outcome is logged, nothing is returned.
    pub(crate) async fn run(self, flight: Flight) {
        let agent = &self.agent;
        let conversation = self.conversation.id;
        let warn = |what: &str, error: &dyn std::fmt::Display| {
            tracing::warn!(
                agent = %agent.id,
                run_id = %self.run_id,
                %conversation,
                error = %error,
                "conversation compaction skipped: {what}"
            );
        };
        let quota_exhausted = || {
            tracing::info!(
                agent = %agent.id,
                run_id = %self.run_id,
                %conversation,
                "tenant quota exhausted; not compacting the conversation"
            );
        };
        if !self.quota_allows().await {
            return quota_exhausted();
        }
        let store = match self.store.tenant(agent.tenant_id).agent(agent.key).await {
            Ok(s) => s,
            Err(e) => return warn("cannot open the agent's store", &e),
        };
        match store
            .active_conversation(
                &self.conversation.channel_kind,
                &self.conversation.conversation_key,
            )
            .await
        {
            Ok(Some(active)) if active.id == conversation => {}
            Ok(_) => {
                tracing::info!(
                    agent = %agent.id,
                    run_id = %self.run_id,
                    %conversation,
                    "conversation was superseded; not compacting it"
                );
                return;
            }
            Err(e) => return warn("cannot check the conversation", &e),
        }
        let prev = match store.latest_usable_compaction(conversation).await {
            Ok(p) => p,
            Err(e) => return warn("cannot load the previous compaction", &e),
        };
        let history = match store.conversation_messages(conversation).await {
            Ok(h) => h,
            Err(e) => return warn("cannot load the history", &e),
        };
        // A record that is not a usable platform summary is not built on:
        // the plan then starts at the beginning of the history.
        let prev_text = prev.as_ref().and_then(|r| summary_text(r).map(|t| (r, t)));
        let Some(plan) = plan(
            &history,
            prev_text.map(|(r, _)| r.through_seq),
            self.config.keep_recent_runs,
        ) else {
            tracing::debug!(
                agent = %agent.id,
                run_id = %self.run_id,
                %conversation,
                "nothing new to compact"
            );
            return;
        };
        // compaction-summary-size D2: too little new to summarize makes a
        // summary that barely differs from the previous one; skip it (not a
        // failure: nothing is called, metered or stored).
        let summarized_tokens_est = estimate_summarized_tokens(
            self.prompt_tokens_before,
            json_bytes(&plan.messages.iter().map(|m| &m.content).collect::<Vec<_>>()),
            request_bytes(self.last.as_ref(), prev_text.map(|(r, _)| r), &history),
        );
        let min = self.config.min_summarized_tokens;
        if min > 0 && summarized_tokens_est < min {
            tracing::debug!(
                agent = %agent.id,
                run_id = %self.run_id,
                %conversation,
                trigger = self.trigger.as_str(),
                summarized_tokens_est,
                min_summarized_tokens = min,
                "compaction skipped: too little to summarize"
            );
            if let Some(trace) = &self.trace {
                trace.event(TraceEvent::CompactionSkipped(CompactionSkippedEvent {
                    ts: chrono::Utc::now(),
                    trigger: self.trigger.as_str().to_owned(),
                    summarized_tokens_est,
                    min_summarized_tokens: min,
                    reason: SKIP_TOO_LITTLE.to_owned(),
                }));
            }
            return;
        }
        let transcript = transcript(prev_text.map(|(_, t)| t), &plan.messages);

        let (first, fallback) = self.summary_models();
        let mut used = &first;
        let mut input = self.input_for(&first, &transcript);
        let mut result = self
            .summarize(&first, &input, false, summarized_tokens_est)
            .await;
        if let (Err(failure), Some(run_model)) = (&result, &fallback)
            && failure.retries_with_run_model()
        {
            tracing::warn!(
                agent = %agent.id,
                run_id = %self.run_id,
                %conversation,
                summary_model = %first.model,
                model = %run_model.model,
                error_class = failure.error_class(),
                stop_reason = failure.stop_reason(),
                "the summary model produced no summary; retrying with the run's model"
            );
            if !self.quota_allows().await {
                return quota_exhausted();
            }
            used = run_model;
            input = self.input_for(run_model, &transcript);
            result = self
                .summarize(run_model, &input, true, summarized_tokens_est)
                .await;
        }
        let cached = matches!(input, SummaryInput::Cached(_));
        let summary = match result {
            Ok(s) => s,
            Err(failure) => {
                let failed = flight.flights.failed(conversation);
                tracing::warn!(
                    agent = %agent.id,
                    run_id = %self.run_id,
                    %conversation,
                    model = %used.model,
                    error_class = failure.error_class(),
                    stop_reason = failure.stop_reason(),
                    cached,
                    trigger = self.trigger.as_str(),
                    consecutive = failed,
                    "conversation compaction failed"
                );
                if failed >= MAX_FAILED_COMPACTIONS {
                    tracing::warn!(
                        agent = %agent.id,
                        run_id = %self.run_id,
                        %conversation,
                        "conversation compaction suspended for this conversation until restart"
                    );
                }
                return;
            }
        };
        // A few replacement characters do not make the summary unusable
        // (D4); only their number is logged (the SSE decoder logs whether
        // the provider sent invalid UTF-8, D6).
        let Summary {
            text: summary,
            started_at,
        } = summary;
        let replacement_chars = summary.chars().filter(|c| *c == '\u{FFFD}').count();
        let summary_chars = summary.chars().count();
        // compaction-clear-kept-tool-results D1: the kept range ends at the
        // last message loaded above; messages saved since then belong to a
        // newer run and are never cut by this summary.
        let kept_tool_results = self
            .config
            .clear_kept_tool_results
            .then(|| history.last().map(|m| m.seq))
            .flatten()
            .map(|kept_through_seq| KeptToolResults {
                kept_through_seq,
                max_chars: u32::try_from(self.config.kept_tool_result_max_chars)
                    .unwrap_or(u32::MAX),
            });
        let (kept_results_cut, kept_chars_cut) = kept_tool_results.map_or((0, 0), |k| {
            kept_cut_stats(&history, plan.through_seq, k.max_chars as usize)
        });
        let new = NewCompaction {
            conversation_id: conversation,
            through_seq: plan.through_seq,
            kind: CompactionKind::Platform,
            block: json!({"type": "text", "text": summary}),
            model: used.model.clone(),
            prompt_tokens_before: self.prompt_tokens_before,
            trigger: self.trigger,
            // An idle summary is used once the prefix its request read has
            // left the cache (idle-warm-compaction D4).
            prefix_read_at: (self.trigger == CompactionTrigger::Idle).then_some(started_at),
            kept_tool_results,
        };
        match store.insert_compaction(&new).await {
            Ok(id) => {
                flight.flights.succeeded(conversation);
                tracing::info!(
                    agent = %agent.id,
                    run_id = %self.run_id,
                    %conversation,
                    compaction_id = id,
                    model = %used.model,
                    through_seq = plan.through_seq,
                    prompt_tokens_before = self.prompt_tokens_before,
                    cached,
                    trigger = self.trigger.as_str(),
                    transcript_chars = (!cached).then(|| transcript.chars().count()),
                    summary_chars,
                    summarized_tokens_est,
                    replacement_chars,
                    kept_through_seq = kept_tool_results.map(|k| k.kept_through_seq),
                    kept_results_cut,
                    kept_chars_cut,
                    "conversation compacted"
                );
            }
            Err(e) => warn("cannot store the compaction", &e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(seq: u32, text: &str) -> StoredMessage {
        StoredMessage {
            seq,
            role: MessageRole::User,
            content: json!([{"type": "text", "text": text}]),
        }
    }

    fn assistant(seq: u32, text: &str) -> StoredMessage {
        StoredMessage {
            seq,
            role: MessageRole::Assistant,
            content: json!([{"type": "text", "text": text}]),
        }
    }

    fn tool_call(seq: u32, id: &str) -> StoredMessage {
        StoredMessage {
            seq,
            role: MessageRole::Assistant,
            content: json!([{"type": "tool_use", "id": id, "name": "bash", "input": {}}]),
        }
    }

    fn tool_result(seq: u32, id: &str) -> StoredMessage {
        StoredMessage {
            seq,
            role: MessageRole::User,
            content: json!([{"type": "tool_result", "tool_use_id": id, "content": "x"}]),
        }
    }

    #[test]
    fn failed_compactions_suspend_a_conversation_until_a_summary_resets_it() {
        let flights = Flights::default();
        let a = ConversationId(uuid::Uuid::new_v4());
        let b = ConversationId(uuid::Uuid::new_v4());
        assert_eq!(flights.failed(a), 1);
        assert!(flights.claim(a).is_some(), "one failure does not suspend");
        flights.succeeded(a);
        assert_eq!(flights.failed(a), 1, "a stored summary resets the count");
        assert_eq!(flights.failed(a), MAX_FAILED_COMPACTIONS);
        assert!(
            flights.claim(a).is_none(),
            "suspended after {MAX_FAILED_COMPACTIONS}"
        );
        assert!(flights.claim(b).is_some(), "other conversations unaffected");
    }

    #[test]
    fn slim_drops_thinking_and_cuts_long_tool_payloads() {
        let long = "長".repeat(SUMMARY_TOOL_MAX_CHARS + 500);
        let call = StoredMessage {
            seq: 2,
            role: MessageRole::Assistant,
            content: json!([
                {"type": "thinking", "thinking": "t", "signature": "s"},
                {"type": "redacted_thinking", "data": "r"},
                {"type": "text", "text": "reading"},
                {"type": "tool_use", "id": "a", "name": "bash", "input": {"cmd": long}},
                {"type": "tool_use", "id": "b", "name": "bash", "input": {"cmd": "ls"}},
            ]),
        };
        let slim = slim_for_summary(&call);
        let blocks = slim.content.as_array().unwrap();
        assert_eq!(blocks.len(), 3, "thinking blocks dropped");
        assert_eq!(blocks[0], json!({"type": "text", "text": "reading"}));
        let cut = blocks[1]["input"]["truncated_input"].as_str().unwrap();
        assert!(cut.ends_with(SUMMARY_TRUNCATED_NOTE));
        assert_eq!(
            cut.chars().count(),
            SUMMARY_TOOL_MAX_CHARS + SUMMARY_TRUNCATED_NOTE.chars().count()
        );
        assert_eq!(blocks[1]["id"], "a");
        assert_eq!(blocks[2], call.content[4], "short input unchanged");

        let result = StoredMessage {
            seq: 3,
            role: MessageRole::User,
            content: json!([
                {"type": "tool_result", "tool_use_id": "a", "content": long},
                {"type": "tool_result", "tool_use_id": "b", "content": [
                    {"type": "text", "text": long},
                    {"type": "text", "text": "short"},
                ]},
            ]),
        };
        let slim = slim_for_summary(&result);
        let a = slim.content[0]["content"].as_str().unwrap();
        assert!(a.ends_with(SUMMARY_TRUNCATED_NOTE));
        assert!(a.chars().count() < long.chars().count());
        assert_eq!(slim.content[0]["tool_use_id"], "a");
        let b = &slim.content[1]["content"];
        assert!(
            b[0]["text"]
                .as_str()
                .unwrap()
                .ends_with(SUMMARY_TRUNCATED_NOTE)
        );
        assert_eq!(b[1], json!({"type": "text", "text": "short"}));
    }

    #[test]
    fn transcript_renders_every_block_kind() {
        let messages = vec![
            StoredMessage {
                seq: 1,
                role: MessageRole::User,
                content: json!([
                    {"type": "text", "text": "[context] 2026-11-18"},
                    {"type": "text", "text": "看這張圖"},
                    {"type": "text", "text": "  "},
                    {"type": "platform_image", "sha256": "aa", "media_type": "image/png",
                     "name": "p.png", "path": "/workspace/inbox/p.png"},
                ]),
            },
            StoredMessage {
                seq: 2,
                role: MessageRole::Assistant,
                content: json!([
                    {"type": "thinking", "thinking": "SECRET-THOUGHT", "signature": "SIG"},
                    {"type": "redacted_thinking", "data": "REDACTED"},
                    {"type": "text", "text": "我來查"},
                    {"type": "tool_use", "id": "t1", "name": "gdrive_search",
                     "input": {"query": "報表"}},
                ]),
            },
            StoredMessage {
                seq: 3,
                role: MessageRole::User,
                content: json!([
                    {"type": "tool_result", "tool_use_id": "t1", "content": "id: DRV-42"},
                    {"type": "tool_result", "tool_use_id": "t2", "is_error": true, "content": [
                        {"type": "text", "text": "line 1"},
                        {"type": "image", "source": {"type": "base64", "data": "QUJD"}},
                        {"type": "text", "text": "line 2"},
                    ]},
                ]),
            },
            StoredMessage {
                seq: 4,
                role: MessageRole::Assistant,
                content: json!("找到了"),
            },
            StoredMessage {
                seq: 5,
                role: MessageRole::User,
                content: json!([{"type": "image", "source": {"type": "base64", "data": "QUJD"}}]),
            },
        ];
        assert_eq!(
            transcript(None, &messages),
            "[使用者] [context] 2026-11-18\n\n\
             [使用者] 看這張圖\n\n\
             [圖片：p.png]\n\n\
             [助理] 我來查\n\n\
             [工具呼叫 gdrive_search] {\"query\":\"報表\"}\n\n\
             [工具結果] id: DRV-42\n\n\
             [工具結果] line 1\n[圖片]\nline 2\n\n\
             [助理] 找到了\n\n\
             [圖片]"
        );
    }

    #[test]
    fn transcript_starts_with_the_previous_summary() {
        let t = transcript(
            Some("舊摘要\n第二行"),
            &[user(5, "run 2"), assistant(6, "ok")],
        );
        assert_eq!(
            t,
            "[先前摘要]\n舊摘要\n第二行\n\n[使用者] run 2\n\n[助理] ok"
        );
        assert_eq!(transcript(Some("S"), &[]), "[先前摘要]\nS");
        assert_eq!(transcript(None, &[]), "");
    }

    #[test]
    fn transcript_cuts_long_tool_payloads() {
        let long = "長".repeat(SUMMARY_TOOL_MAX_CHARS + 500);
        let messages = vec![
            StoredMessage {
                seq: 1,
                role: MessageRole::Assistant,
                content: json!([{"type": "tool_use", "id": "a", "name": "bash",
                                 "input": {"cmd": long}}]),
            },
            StoredMessage {
                seq: 2,
                role: MessageRole::User,
                content: json!([{"type": "tool_result", "tool_use_id": "a", "content": long}]),
            },
        ];
        let t = transcript(None, &messages);
        let entries: Vec<&str> = t.split("\n\n").collect();
        assert_eq!(entries.len(), 2);
        // The serialized input is cut (and shown as the cut text).
        assert!(
            entries[0].starts_with("[工具呼叫 bash] {\"cmd\":\"長"),
            "{}",
            entries[0]
        );
        assert!(entries[0].ends_with(SUMMARY_TRUNCATED_NOTE));
        assert_eq!(
            entries[0].chars().count(),
            "[工具呼叫 bash] ".chars().count()
                + SUMMARY_TOOL_MAX_CHARS
                + SUMMARY_TRUNCATED_NOTE.chars().count()
        );
        assert!(entries[1].starts_with("[工具結果] 長"));
        assert!(entries[1].ends_with(SUMMARY_TRUNCATED_NOTE));
        assert_eq!(
            entries[1].chars().count(),
            "[工具結果] ".chars().count()
                + SUMMARY_TOOL_MAX_CHARS
                + SUMMARY_TRUNCATED_NOTE.chars().count()
        );
    }

    /// Three runs: the first with a tool call, the second interrupted (its
    /// tool call answered by a repair message at the start of the third).
    fn three_runs() -> Vec<StoredMessage> {
        vec![
            user(1, "run 1"),
            tool_call(2, "a"),
            tool_result(3, "a"),
            assistant(4, "done 1"),
            user(5, "run 2"),
            tool_call(6, "b"),
            tool_result(7, "b"), // repair at the start of run 3
            user(8, "run 3"),
            assistant(9, "done 3"),
        ]
    }

    fn seqs(plan: &Plan) -> Vec<u32> {
        plan.messages.iter().map(|m| m.seq).collect()
    }

    #[test]
    fn keep_one_run_cuts_at_the_last_run_start() {
        let p = plan(&three_runs(), None, 1).unwrap();
        assert_eq!(p.through_seq, 7);
        // The repair message of the interrupted run is summarized.
        assert_eq!(seqs(&p), vec![1, 2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn keep_two_runs() {
        let p = plan(&three_runs(), None, 2).unwrap();
        assert_eq!(p.through_seq, 4);
        assert_eq!(seqs(&p), vec![1, 2, 3, 4]);
    }

    #[test]
    fn keep_zero_runs_summarizes_everything() {
        let p = plan(&three_runs(), None, 0).unwrap();
        assert_eq!(p.through_seq, 9);
        assert_eq!(seqs(&p), (1..=9).collect::<Vec<_>>());
    }

    #[test]
    fn too_few_runs_or_nothing_new_is_no_plan() {
        assert_eq!(plan(&three_runs(), None, 3), None);
        assert_eq!(plan(&three_runs(), None, 4), None);
        assert_eq!(plan(&[user(1, "only")], None, 1), None);
        assert_eq!(plan(&[], None, 0), None);
        // Already summarized up to the cut.
        assert_eq!(plan(&three_runs(), Some(7), 1), None);
        assert_eq!(plan(&three_runs(), Some(9), 0), None);
    }

    #[test]
    fn later_compactions_only_take_messages_after_the_previous_one() {
        let p = plan(&three_runs(), Some(4), 1).unwrap();
        assert_eq!(p.through_seq, 7);
        assert_eq!(seqs(&p), vec![5, 6, 7]);
    }

    #[test]
    fn plain_string_user_content_starts_a_run() {
        let h = vec![
            StoredMessage {
                seq: 1,
                role: MessageRole::User,
                content: json!("hi"),
            },
            assistant(2, "a"),
            StoredMessage {
                seq: 3,
                role: MessageRole::User,
                content: json!("again"),
            },
        ];
        assert_eq!(seqs(&plan(&h, None, 1).unwrap()), vec![1, 2]);
    }

    fn record(through_seq: u32, kind: CompactionKind, block: Value) -> CompactionRecord {
        CompactionRecord {
            id: 1,
            conversation_id: ConversationId(uuid::Uuid::nil()),
            through_seq,
            kind,
            block,
            model: "claude-opus-5-5".into(),
            prompt_tokens_before: 1,
            created_at: chrono::Utc::now(),
            unusable_at: None,
            trigger: CompactionTrigger::Threshold,
            prefix_read_at: None,
            kept_tool_results: None,
        }
    }

    fn platform(through_seq: u32, text: &str) -> CompactionRecord {
        record(
            through_seq,
            CompactionKind::Platform,
            json!({"type": "text", "text": text}),
        )
    }

    #[test]
    fn request_history_starts_with_the_summary_merged_into_the_first_user_turn() {
        let h = three_runs();
        assert_eq!(request_history(None, &h, None), merged_messages(&h));
        let m = request_history(Some(&platform(7, "S")), &h, None);
        assert_eq!(
            m,
            vec![
                json!({"role": "user", "content": [
                    {"type": "text", "text": "[先前對話摘要]\nS"},
                    {"type": "text", "text": "run 3"},
                ]}),
                json!({"role": "assistant", "content": [{"type": "text", "text": "done 3"}]}),
            ]
        );
        assert!(!serde_json::to_string(&m).unwrap().contains("compaction"));
    }

    #[test]
    fn provider_records_are_used_as_text_and_broken_ones_are_not() {
        let h = three_runs();
        let full = merged_messages(&h);
        // A provider record's content is used as the summary text, without
        // its signature.
        let provider = record(
            7,
            CompactionKind::Provider,
            json!({"type": "compaction", "content": "S", "signature": "SIGVALUE"}),
        );
        assert_eq!(
            request_history(Some(&provider), &h, None),
            request_history(Some(&platform(7, "S")), &h, None)
        );
        let m = serde_json::to_string(&request_history(Some(&provider), &h, None)).unwrap();
        assert!(!m.contains("SIGVALUE"), "{m}");
        // Provider text with U+FFFD is not used.
        let broken = record(
            7,
            CompactionKind::Provider,
            json!({"type": "compaction", "content": "S\u{FFFD}", "signature": "SIGVALUE"}),
        );
        assert_eq!(request_history(Some(&broken), &h, None), full);
        // A provider-shaped block labelled platform is not a text summary.
        let odd = record(
            7,
            CompactionKind::Platform,
            json!({"type": "compaction", "content": "S", "signature": "SIGVALUE"}),
        );
        assert_eq!(request_history(Some(&odd), &h, None), full);
        assert_eq!(request_history(Some(&platform(7, "  ")), &h, None), full);
    }

    fn after(h: &[StoredMessage], seq: u32) -> Vec<StoredMessage> {
        h.iter().filter(|m| m.seq >= seq).cloned().collect()
    }

    #[test]
    fn a_window_keeps_the_last_runs_with_their_tool_round_trips() {
        let h = three_runs();
        // Runs start at 1, 5 and 8; the repair (7) is not a run start.
        assert_eq!(
            request_history(None, &h, Some(1)),
            merged_messages(&after(&h, 8))
        );
        // Run 2's tool call (6) and its repair result (7) stay together.
        assert_eq!(
            request_history(None, &h, Some(2)),
            merged_messages(&after(&h, 5))
        );
        // No more runs than the window, or no window: everything.
        assert_eq!(request_history(None, &h, Some(3)), merged_messages(&h));
        assert_eq!(request_history(None, &h, Some(10)), merged_messages(&h));
        assert_eq!(request_history(None, &h, Some(0)), merged_messages(&h));
        // The kept messages start with a user turn.
        let m = request_history(None, &h, Some(2));
        assert_eq!(m[0]["role"], "user");
    }

    #[test]
    fn a_summary_is_sent_only_while_it_reaches_the_window() {
        let h = three_runs();
        // Summary through 4, window of 2 runs starting at 5: adjacent.
        assert_eq!(
            request_history(Some(&platform(4, "S")), &h, Some(2)),
            request_history(Some(&platform(4, "S")), &h, None)
        );
        // Summary through 7, window of 2 runs (from 5): overlapping; the
        // summary and what follows it (run 3) are sent.
        assert_eq!(
            request_history(Some(&platform(7, "S")), &h, Some(2)),
            request_history(Some(&platform(7, "S")), &h, None)
        );
        // Summary through 4, window of 1 run (from 8): messages 5-7 would
        // be skipped, so no summary.
        let m = request_history(Some(&platform(4, "S")), &h, Some(1));
        assert_eq!(m, merged_messages(&after(&h, 8)));
        assert!(
            !serde_json::to_string(&m)
                .unwrap()
                .contains("[先前對話摘要]")
        );
    }

    fn big_result(seq: u32, blocks: Value) -> StoredMessage {
        StoredMessage {
            seq,
            role: MessageRole::User,
            content: blocks,
        }
    }

    /// A summary through 4 whose kept run is 5-8: run 2 calls two tools
    /// and gets a 30,000-character and a 500-character result.
    fn kept_history() -> Vec<StoredMessage> {
        vec![
            user(1, "run 1"),
            tool_call(2, "a"),
            big_result(
                3,
                json!([{"type": "tool_result", "tool_use_id": "a", "content": "o".repeat(30_000)}]),
            ),
            assistant(4, "done 1"),
            user(5, "run 2"),
            StoredMessage {
                seq: 6,
                role: MessageRole::Assistant,
                content: json!([
                    {"type": "tool_use", "id": "b", "name": "bash", "input": {"cmd": "cat big"}},
                    {"type": "tool_use", "id": "c", "name": "bash", "input": {"cmd": "cat small"}},
                ]),
            },
            big_result(
                7,
                json!([
                    {"type": "tool_result", "tool_use_id": "b", "content": "x".repeat(30_000)},
                    {"type": "tool_result", "tool_use_id": "c", "content": "y".repeat(500)},
                ]),
            ),
            assistant(8, "done 2"),
        ]
    }

    fn kept(through_seq: u32, kept_through_seq: u32, max_chars: u32) -> CompactionRecord {
        CompactionRecord {
            kept_tool_results: Some(KeptToolResults {
                kept_through_seq,
                max_chars,
            }),
            ..platform(through_seq, "S")
        }
    }

    /// The blocks of the request message that carries `tool_use_id`'s result.
    fn result_block(messages: &[Value], tool_use_id: &str) -> Value {
        messages
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .find(|b| b["tool_use_id"] == tool_use_id)
            .unwrap()
    }

    /// 門檻壓縮後截斷大型工具結果 (compaction-clear-kept-tool-results).
    #[test]
    fn kept_tool_results_longer_than_the_recorded_length_are_cut() {
        let h = kept_history();
        let m = request_history(Some(&kept(4, 8, 2_000)), &h, None);
        let big = result_block(&m, "b");
        let text = big["content"].as_str().unwrap();
        assert_eq!(
            text,
            format!("{}{KEPT_TOOL_RESULT_CUT_NOTE}", "x".repeat(2_000))
        );
        assert_eq!(big["type"], "tool_result");
        // The short result and both tool calls are sent as they are.
        assert_eq!(result_block(&m, "c")["content"], "y".repeat(500));
        let calls = serde_json::to_string(&m).unwrap();
        assert!(calls.contains("cat big") && calls.contains("cat small"));
        // Only the cut text differs from a summary that records nothing.
        let whole = request_history(Some(&platform(4, "S")), &h, None);
        assert_eq!(result_block(&whole, "b")["content"], "x".repeat(30_000));
        assert_eq!(m.len(), whole.len());
        assert_eq!(m[0], whole[0], "the summary turn is unchanged");
        // The summarized messages (1-4) are not sent at all.
        assert!(!calls.contains(&"o".repeat(100)));
    }

    /// 截斷後的新訊息不受影響: messages saved after the kept range stay.
    #[test]
    fn messages_after_the_kept_range_are_not_cut() {
        let mut h = kept_history();
        h.extend([
            user(9, "run 3"),
            tool_call(10, "d"),
            big_result(
                11,
                json!([{"type": "tool_result", "tool_use_id": "d", "content": "z".repeat(30_000)}]),
            ),
            assistant(12, "done 3"),
        ]);
        let m = request_history(Some(&kept(4, 8, 2_000)), &h, None);
        assert_eq!(result_block(&m, "d")["content"], "z".repeat(30_000));
        assert!(
            result_block(&m, "b")["content"]
                .as_str()
                .unwrap()
                .ends_with(KEPT_TOOL_RESULT_CUT_NOTE)
        );
    }

    /// 上線前的摘要: a record without the kept range cuts nothing.
    #[test]
    fn a_summary_without_a_kept_range_cuts_nothing() {
        let h = kept_history();
        let m = request_history(Some(&platform(4, "S")), &h, None);
        assert_eq!(result_block(&m, "b")["content"], "x".repeat(30_000));
        assert!(
            !serde_json::to_string(&m)
                .unwrap()
                .contains(KEPT_TOOL_RESULT_CUT_NOTE)
        );
    }

    /// Block-list contents: long text blocks are cut, images and
    /// `is_error` stay; text is cut on character boundaries.
    #[test]
    fn kept_cut_handles_block_lists_images_and_multibyte_text() {
        let image = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}});
        let h = vec![
            user(1, "run 1"),
            assistant(2, "done 1"),
            user(3, "run 2"),
            tool_call(4, "a"),
            big_result(
                5,
                json!([{"type": "tool_result", "tool_use_id": "a", "is_error": true, "content": [
                    {"type": "text", "text": "中".repeat(3_000)},
                    image.clone(),
                    {"type": "text", "text": "short"},
                ]}]),
            ),
            assistant(6, "done 2"),
        ];
        let m = request_history(Some(&kept(2, 6, 10)), &h, None);
        let b = result_block(&m, "a");
        assert_eq!(b["is_error"], true);
        let inner = b["content"].as_array().unwrap();
        assert_eq!(
            inner[0],
            json!({"type": "text", "text": format!("{}{KEPT_TOOL_RESULT_CUT_NOTE}", "中".repeat(10))})
        );
        assert_eq!(inner[1], image);
        assert_eq!(inner[2], json!({"type": "text", "text": "short"}));
    }

    /// A window that leaves the summary out sends the window uncut.
    #[test]
    fn no_cut_when_the_window_leaves_the_summary_out() {
        let h = kept_history();
        // Summary through 2 (kept range up to 8), window of 1 run (from
        // 5): messages 3-4 would be skipped, so the summary is left out and
        // the window, kept range included, is sent uncut.
        let m = request_history(Some(&kept(2, 8, 2_000)), &h, Some(1));
        assert_eq!(m, request_history(None, &h, Some(1)));
        assert_eq!(result_block(&m, "b")["content"], "x".repeat(30_000));
        assert!(
            !serde_json::to_string(&m)
                .unwrap()
                .contains("[先前對話摘要]")
        );
        // A window that reaches the summary keeps the cut.
        let m = request_history(Some(&kept(4, 8, 2_000)), &h, Some(1));
        assert!(
            result_block(&m, "b")["content"]
                .as_str()
                .unwrap()
                .ends_with(KEPT_TOOL_RESULT_CUT_NOTE)
        );
    }

    #[test]
    fn kept_cut_stats_count_results_and_characters() {
        let h = kept_history();
        // After 4: one 30,000-character result is cut by 28,000.
        assert_eq!(kept_cut_stats(&h, 4, 2_000), (1, 28_000));
        // A shorter length also cuts the 500-character one.
        assert_eq!(kept_cut_stats(&h, 4, 100), (2, 29_900 + 400));
        assert_eq!(kept_cut_stats(&h, 8, 2_000), (0, 0));
    }

    #[test]
    fn summary_requests_are_recognized_by_their_instructions() {
        let req = MessagesRequest::new("m").system(vec![
            json!({"type": "text", "text": COMPACTION_INSTRUCTIONS}),
        ]);
        assert!(is_summary_request(&req));
        let turn = MessagesRequest::new("m").system(vec![json!({"type": "text", "text": "x"})]);
        assert!(!is_summary_request(&turn));
        assert!(!is_summary_request(&MessagesRequest::new("m")));
    }

    #[test]
    fn instructions_ask_for_the_identifier_list() {
        assert!(COMPACTION_INSTRUCTIONS.contains("識別碼清單"));
        assert!(COMPACTION_INSTRUCTIONS.contains("Output only the summary"));
        // idle-warm-compaction D1: short, identifier list, no tool call.
        assert!(CACHED_SUMMARY_INSTRUCTIONS.contains("識別碼清單"));
        assert!(CACHED_SUMMARY_INSTRUCTIONS.contains("不要呼叫任何工具"));
        assert!(CACHED_SUMMARY_INSTRUCTIONS.contains(SUMMARY_PREFIX));
    }

    /// compaction-summary-size D2: the estimate is the prompt's real size
    /// times the byte share, capped at the whole prompt.
    #[test]
    fn summarized_tokens_are_estimated_by_byte_share() {
        assert_eq!(estimate_summarized_tokens(40_000, 1_000, 4_000), 10_000);
        assert_eq!(estimate_summarized_tokens(40_000, 0, 4_000), 0);
        // Messages outside a history window were never sent: at most all.
        assert_eq!(estimate_summarized_tokens(40_000, 9_000, 4_000), 40_000);
        assert_eq!(estimate_summarized_tokens(40_000, 10, 0), 40_000);
        assert_eq!(estimate_summarized_tokens(u64::MAX, 1, 1), u64::MAX);
    }

    /// compaction-summary-size D2: the denominator is the kept request's
    /// system, tools and messages; without one, the messages the next run
    /// would send (summary first).
    #[test]
    fn the_estimate_denominator_follows_what_was_sent() {
        let h = three_runs();
        let last = last_request("q");
        assert_eq!(
            request_bytes(Some(&last), None, &h),
            json_bytes(&last.request.system)
                + json_bytes(&last.request.tools)
                + json_bytes(&last.request.messages)
        );
        let record = platform(4, "S");
        assert_eq!(
            request_bytes(None, Some(&record), &h),
            json_bytes(&request_history(Some(&record), &h, None))
        );
        assert!(request_bytes(None, Some(&record), &h) < request_bytes(None, None, &h));
    }

    /// compaction-summary-size D1: both instructions set a hard length limit
    /// and leave out Google Drive ids (the agent lists them again with
    /// gdrive_list_files), keeping only identifiers no tool can return.
    #[test]
    fn instructions_limit_length_and_leave_out_drive_ids() {
        for (text, parts) in [
            (
                COMPACTION_INSTRUCTIONS,
                &[
                    "must not exceed about 2,000 tokens",
                    "about 3,000 Chinese characters",
                    "shorten the details of finished work first",
                    "no tool can return it again",
                    "Do not list Google Drive file or folder ids",
                    "gdrive_list_files",
                ][..],
            ),
            (
                CACHED_SUMMARY_INSTRUCTIONS,
                &[
                    "不得超過約 2,000 token",
                    "中文約 3,000 字",
                    "先刪減已完成事項的細節",
                    "無法再用工具查回",
                    "不要列出 Google Drive 檔案或資料夾 id",
                    "gdrive_list_files",
                ][..],
            ),
        ] {
            for part in parts {
                assert!(text.contains(part), "missing {part:?}");
            }
            // The old rule kept every identifier a tool returned.
            assert!(!text.contains("every identifier"), "{text}");
            assert!(!text.contains("每個識別碼"), "{text}");
        }
    }

    fn last_request(text: &str) -> LastRequest {
        LastRequest {
            request: MessagesRequest::new("claude-opus-5-5")
                .system(vec![json!({"type": "text", "text": "sys"})])
                .tools(vec![json!({"name": "bash"})])
                .messages(vec![
                    json!({"role": "user", "content": [{"type": "text", "text": text}]}),
                ])
                .max_tokens(64_000)
                .effort("high"),
            reply: vec![
                json!({"type": "thinking", "thinking": "t", "signature": "s"}),
                json!({"type": "text", "text": "answer"}),
            ],
            started_at: Instant::now(),
        }
    }

    /// idle-warm-compaction 3.1: one kept request per conversation, saved,
    /// replaced and removed.
    #[test]
    fn last_requests_are_saved_replaced_and_removed() {
        let kept = LastRequests::default();
        let a = ConversationId(uuid::Uuid::from_u128(1));
        let b = ConversationId(uuid::Uuid::from_u128(2));
        assert!(kept.get(a).is_none());
        kept.put(a, last_request("first"));
        kept.put(b, last_request("other"));
        assert_eq!(kept.get(a).unwrap().request, last_request("first").request);
        kept.put(a, last_request("second"));
        assert_eq!(
            kept.get(a).unwrap().request,
            last_request("second").request,
            "replaced"
        );
        let taken = kept.take(a).unwrap();
        assert_eq!(taken.request, last_request("second").request);
        assert!(kept.get(a).is_none(), "removed");
        assert!(kept.take(a).is_none());
        assert_eq!(
            kept.get(b).unwrap().request,
            last_request("other").request,
            "other conversations unaffected"
        );
    }

    #[test]
    fn a_cached_summary_request_extends_the_last_request() {
        let last = last_request("q");
        let req = last.summary_request(4096);
        assert_eq!(req.max_tokens, 4096);
        assert_eq!(
            req,
            MessagesRequest {
                messages: req.messages.clone(),
                max_tokens: 4096,
                ..last.request.clone()
            },
            "everything but messages and max_tokens unchanged"
        );
        assert_eq!(req.messages[0], last.request.messages[0]);
        assert_eq!(
            req.messages[1],
            json!({"role": "assistant", "content": last.reply})
        );
        assert_eq!(req.messages.len(), 3);
        assert!(is_cached_summary_request(&req));
        assert!(is_summary_request(&req));
        assert!(!is_cached_summary_request(&last.request));
        assert!(!is_summary_request(&last.request));
    }

    /// idle-warm-compaction D3: the timer fires `after` past the call's
    /// start, and is given up once the clock is past 280 s after it.
    #[tokio::test(start_paused = true)]
    async fn idle_wait_fires_after_the_call_start_and_gives_up_late() {
        let started = Instant::now();
        assert!(idle_wait(started, Duration::from_secs(240)).await);
        assert_eq!(started.elapsed(), Duration::from_secs(240));

        // The call itself ran 100 s: the timer still counts from its start.
        let started = Instant::now();
        tokio::time::advance(Duration::from_secs(100)).await;
        assert!(idle_wait(started, Duration::from_secs(240)).await);
        assert_eq!(started.elapsed(), Duration::from_secs(240));

        // Exactly at the limit: still fine.
        let started = Instant::now();
        tokio::time::advance(Duration::from_secs(IDLE_GIVE_UP_SECS)).await;
        assert!(idle_wait(started, Duration::from_secs(240)).await);

        // Past it (a late timer, or a call that ran 300 s): given up.
        let started = Instant::now();
        tokio::time::advance(Duration::from_secs(IDLE_GIVE_UP_SECS + 1)).await;
        assert!(!idle_wait(started, Duration::from_secs(240)).await);
        let started = Instant::now();
        tokio::time::advance(Duration::from_secs(300)).await;
        assert!(!idle_wait(started, Duration::from_secs(60)).await);
    }

    /// idle-warm-compaction D3: one timer per conversation; a new one
    /// replaces (aborts) the pending one, cancel aborts it, and a timer
    /// that ran removes its own entry only.
    #[tokio::test(start_paused = true)]
    async fn idle_timers_are_replaced_cancelled_and_cleared() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let timers = IdleTimers::default();
        let fired = Arc::new(AtomicU32::new(0));
        let a = ConversationId(uuid::Uuid::from_u128(1));
        let b = ConversationId(uuid::Uuid::from_u128(2));
        let timer = |secs: u64, bit: u32| {
            let fired = fired.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(secs)).await;
                fired.fetch_or(bit, Ordering::SeqCst);
            }
        };
        timers.schedule(a, timer(10, 1));
        timers.schedule(a, timer(20, 2)); // replaces the first
        timers.schedule(b, timer(10, 4));
        assert!(timers.pending(a) && timers.pending(b));
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(
            fired.load(Ordering::SeqCst),
            2 | 4,
            "the replaced one never fired"
        );
        assert!(!timers.pending(a) && !timers.pending(b), "entries cleared");

        timers.schedule(a, timer(10, 8));
        assert!(timers.cancel(a));
        assert!(!timers.cancel(a), "nothing pending any more");
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(
            fired.load(Ordering::SeqCst),
            2 | 4,
            "the cancelled one never fired"
        );
    }

    #[test]
    fn flights_are_single_per_conversation() {
        let flights = Flights::default();
        let a = ConversationId(uuid::Uuid::from_u128(1));
        let b = ConversationId(uuid::Uuid::from_u128(2));
        let first = flights.claim(a).unwrap();
        assert!(flights.claim(a).is_none());
        let other = flights.claim(b);
        assert!(other.is_some());
        drop(first);
        assert!(flights.claim(a).is_some());
    }
}
