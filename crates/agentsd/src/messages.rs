//! User-facing texts of the chat path and of scheduled runs.
//!
//! Failures are shown to users in plain words; technical details (provider
//! error text, engine errors, database errors) only go to the platform log.
//! No text here ever contains a credential: none of the functions include
//! the diagnostic detail carried by a [`RunResult`].

use std::time::Duration;

use agents_agent_loop::{RunOutcome, RunResult};
use agents_core::AgentId;
use agents_model::ProviderError;
use agents_store::CredentialSource;

/// Added to a reply when the earlier context of the conversation could not
/// be used and the message was handled in a new, empty conversation.
pub const CONTEXT_LOST_NOTE: &str = "_Note: the earlier context of this conversation could not be used any more, so this reply starts a fresh conversation._";

/// Added to a reply that was cut off at the model's output limit.
pub const INCOMPLETE_NOTE: &str =
    "_Note: this reply is incomplete; it was cut off at the model's output length limit._";

/// Sent (once per window) when a user has sent more messages than the
/// platform accepts in a time window; the message was not run.
pub const USER_RATE_LIMITED: &str = "You have sent a lot of messages in a short time, so this one was not handled. Please wait a few minutes and try again.";

/// Used instead of an empty reply (a chat message must never be empty).
pub const EMPTY_REPLY: &str = "(The agent finished without a reply.)";

/// Generic failure text; details are in the platform log.
pub const RUN_FAILED: &str =
    "Sorry, the agent run failed. The platform operator can find the details in the platform log.";

/// The provider stayed overloaded / unreachable after its retries.
pub const MODEL_UNAVAILABLE: &str =
    "The model service is temporarily unavailable. Please try again in a few minutes.";

/// The platform's model quota or credit is exhausted.
pub const QUOTA_EXHAUSTED: &str = "The model service quota has been used up. The platform operator needs to check the model provider account.";

/// The provider rejected the platform's credentials.
pub const PROVIDER_MISCONFIGURED: &str = "The platform cannot use the model service because of a configuration problem. The platform operator can find the details in the platform log.";

/// The provider rejected the workspace's own API key (the run used the
/// tenant's key; platform credentials were not tried).
pub const TENANT_KEY_INVALID: &str =
    "This workspace's API key is invalid. A workspace admin needs to update it in the console.";

/// The provider account of the workspace's own API key is out of quota or
/// credit.
pub const TENANT_KEY_QUOTA_EXHAUSTED: &str = "This workspace's API key has used up its quota. A workspace admin needs to check the provider account of the key.";

/// The model refused the request.
pub const REFUSED: &str = "The model declined to handle this request.";

/// The sandbox (container engine or tool image) cannot be used.
pub const SANDBOX_UNAVAILABLE: &str = "The execution environment is unavailable right now (the container engine or the tool image cannot be used). The platform operator needs to check the host.";

/// The run was cancelled by a platform shutdown.
pub const CANCELLED: &str =
    "The run was cancelled because the platform is shutting down. Please try again in a moment.";

/// The run was stopped (or not started) because its agent was deleted or
/// its workspace (tenant) was suspended or deleted.
pub const STOPPED: &str =
    "The run was stopped because this agent or its workspace is no longer available.";

/// The tenant's monthly usage quota is used up; nothing was run.
pub const TENANT_QUOTA_EXHAUSTED: &str = "This workspace has used up its monthly usage quota, so the agent cannot run right now. A workspace admin can check the usage in the console; the quota resets at the start of next month (UTC).";

/// Added after the text a run produced before the quota stopped it.
pub const TENANT_QUOTA_STOPPED_NOTE: &str = "_Note: the agent stopped early because this workspace has used up its monthly usage quota. The quota resets at the start of next month (UTC)._";

/// The agent's model is not in the catalog or has no price; the model was
/// not called.
pub const MODEL_NOT_AVAILABLE: &str = "This agent's model is currently unavailable. A workspace admin needs to choose another model for this agent in the console.";

/// Reply for a conversation whose channel is not bound to any agent.
pub const NOT_BOUND: &str =
    "This channel is not bound to an agent. An admin can bind one with `/agent bind`.";

/// Reply in a console session whose binding is gone (the session was
/// deleted while a message was on its way; console-webchat).
pub const CONSOLE_SESSION_GONE: &str = "This session no longer exists.";

/// Reply in a console direct message whose agent was deleted meanwhile.
pub const CONSOLE_AGENT_GONE: &str = "This agent no longer exists.";

/// Reply in a LINE group the workspace claimed but bound to no agent:
/// agents are bound on the workspace's LINE page in the console
/// (`page`, when the platform's URL is known). `keyword` is the
/// workspace's group trigger keyword (line-group-keyword-trigger D5).
pub fn line_not_bound(page: Option<&str>, keyword: &str) -> String {
    let mut text = format!(
        "This LINE group is not bound to an agent yet. An admin can bind one on the workspace's LINE page in the console. \
         Once bound, mention me or start a message with \"{keyword} \" to talk to it."
    );
    if let Some(page) = page {
        text.push('\n');
        text.push_str(page);
    }
    text
}

/// Reply to an owner's direct message when the workspace has no
/// default agent (none chosen, or the chosen agent was deleted).
pub const DEFAULT_AGENT_NOT_SET: &str = "This workspace has no default agent yet. An owner can choose one in the console, in the workspace settings.";

/// Reply to an owner's direct message when the workspace's direct-message
/// agent is disabled.
pub fn default_agent_disabled(agent: &AgentId) -> String {
    format!(
        "The default agent `{agent}` is disabled. An owner can enable it, or choose another default agent in the console, in the workspace settings."
    )
}

pub fn agent_disabled(agent: &AgentId) -> String {
    format!("The agent `{agent}` is disabled.")
}

pub fn agent_unknown(agent: &AgentId) -> String {
    format!("The agent `{agent}` bound to this channel no longer exists.")
}

/// The run stopped at `max_model_calls`.
pub fn step_limit(model_calls: u32) -> String {
    format!(
        "The run was stopped because it reached the step limit ({model_calls} model calls) before \
         producing a final reply. Try splitting the request into smaller steps."
    )
}

/// The run exceeded the run timeout.
pub fn timed_out(timeout: Duration) -> String {
    format!(
        "The run timed out after {} and was stopped.",
        human_duration(timeout)
    )
}

/// Maps a provider failure of a run with platform credentials to its
/// user-facing text.
pub fn provider_error(error: &ProviderError) -> String {
    provider_error_for(error, None)
}

/// Maps a provider failure to its user-facing text; credential failures
/// name the workspace's key when the run used it (tenant-byok-providers
/// design D7).
pub fn provider_error_for(error: &ProviderError, source: Option<CredentialSource>) -> String {
    let tenant = source == Some(CredentialSource::Tenant);
    match error {
        ProviderError::QuotaExhausted(_) if tenant => TENANT_KEY_QUOTA_EXHAUSTED.to_owned(),
        ProviderError::Auth(_) if tenant => TENANT_KEY_INVALID.to_owned(),
        ProviderError::Transient { .. } => MODEL_UNAVAILABLE.to_owned(),
        ProviderError::QuotaExhausted(_) => QUOTA_EXHAUSTED.to_owned(),
        ProviderError::Auth(_) => PROVIDER_MISCONFIGURED.to_owned(),
        ProviderError::InvalidRequest(_)
        | ProviderError::ContextTooLong(_)
        | ProviderError::Other(_) => RUN_FAILED.to_owned(),
    }
}

/// The text for one run result of a run with platform credentials
/// (without the context-lost note).
pub fn result_text(result: &RunResult, run_timeout: Duration) -> String {
    result_text_for(result, None, run_timeout)
}

/// The text for one run result that used credentials of `source` (without
/// the context-lost note).
pub fn result_text_for(
    result: &RunResult,
    source: Option<CredentialSource>,
    run_timeout: Duration,
) -> String {
    match result {
        RunResult::Reply { text, incomplete } => {
            let body = if text.trim().is_empty() {
                EMPTY_REPLY
            } else {
                text.as_str()
            };
            if *incomplete {
                format!("{body}\n\n{INCOMPLETE_NOTE}")
            } else {
                body.to_owned()
            }
        }
        RunResult::EmptyReply => EMPTY_REPLY.to_owned(),
        RunResult::Refused { text } => {
            if text.trim().is_empty() {
                REFUSED.to_owned()
            } else {
                format!("{REFUSED}\n\n{text}")
            }
        }
        RunResult::StepLimit { model_calls } => step_limit(*model_calls),
        RunResult::ProviderError(e) => provider_error_for(e, source),
        RunResult::SandboxUnavailable(_) => SANDBOX_UNAVAILABLE.to_owned(),
        RunResult::TimedOut => timed_out(run_timeout),
        RunResult::Cancelled => CANCELLED.to_owned(),
        RunResult::Stopped => STOPPED.to_owned(),
        RunResult::QuotaExhausted { text } => {
            if text.trim().is_empty() {
                TENANT_QUOTA_EXHAUSTED.to_owned()
            } else {
                format!("{text}\n\n{TENANT_QUOTA_STOPPED_NOTE}")
            }
        }
        RunResult::ModelUnavailable { .. } => MODEL_NOT_AVAILABLE.to_owned(),
        RunResult::Internal(_) => RUN_FAILED.to_owned(),
    }
}

/// The text to send for a finished run: [`result_text`], with
/// [`CONTEXT_LOST_NOTE`] first when the earlier context was lost.
pub fn outcome_text(outcome: &RunOutcome, run_timeout: Duration) -> String {
    let body = result_text_for(&outcome.result, outcome.credential_source, run_timeout);
    if outcome.context_lost {
        format!("{CONTEXT_LOST_NOTE}\n\n{body}")
    } else {
        body
    }
}

/// Platform-side description of a failed run, for logs and run records.
/// Never shown to chat users. Provider and sandbox details never contain
/// credentials (the provider scrubs them).
pub fn failure_detail(result: &RunResult) -> String {
    match result {
        RunResult::StepLimit { model_calls } => {
            format!("step limit reached ({model_calls} model calls)")
        }
        RunResult::ProviderError(e) => e.to_string(),
        RunResult::SandboxUnavailable(e) => format!("sandbox unavailable: {e}"),
        RunResult::TimedOut => "timed out".to_owned(),
        RunResult::Cancelled => "cancelled by platform shutdown".to_owned(),
        RunResult::Stopped => {
            "stopped: the agent was deleted or its tenant suspended or deleted".to_owned()
        }
        RunResult::QuotaExhausted { .. } => "tenant monthly quota exhausted".to_owned(),
        RunResult::ModelUnavailable { model } => {
            format!("model `{model}` unavailable (not in the catalog or without a price)")
        }
        RunResult::Internal(e) => format!("internal error: {e}"),
        RunResult::Reply { .. } | RunResult::EmptyReply | RunResult::Refused { .. } => {
            String::new()
        }
    }
}

/// `90s` → `1m 30s`, `600s` → `10m`.
pub fn human_duration(d: Duration) -> String {
    let secs = d.as_secs();
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    let parts: Vec<String> = [(h, "h"), (m, "m"), (s, "s")]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, unit)| format!("{n}{unit}"))
        .collect();
    if parts.is_empty() {
        "0s".to_owned()
    } else {
        parts.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "sk-ant-api03-SECRET-KEY-123";
    const T: Duration = Duration::from_secs(600);

    fn outcome(result: RunResult, context_lost: bool) -> RunOutcome {
        RunOutcome {
            result,
            conversation_id: None,
            context_lost,
            model_calls: 3,
            credential_source: None,
        }
    }

    /// Every result kind, with secret-looking diagnostic details.
    fn all_results() -> Vec<RunResult> {
        let d = || format!("detail {SECRET} /var/run/docker.sock AKIAEXAMPLE");
        vec![
            RunResult::Reply {
                text: "hi".into(),
                incomplete: false,
            },
            RunResult::Reply {
                text: "partial".into(),
                incomplete: true,
            },
            RunResult::Reply {
                text: " ".into(),
                incomplete: true,
            },
            RunResult::EmptyReply,
            RunResult::Refused {
                text: String::new(),
            },
            RunResult::Refused {
                text: "I can't help with that.".into(),
            },
            RunResult::StepLimit { model_calls: 50 },
            RunResult::ProviderError(ProviderError::Transient {
                retry_after: None,
                message: d(),
            }),
            RunResult::ProviderError(ProviderError::QuotaExhausted(d())),
            RunResult::ProviderError(ProviderError::Auth(d())),
            RunResult::ProviderError(ProviderError::InvalidRequest(d())),
            RunResult::ProviderError(ProviderError::ContextTooLong(d())),
            RunResult::ProviderError(ProviderError::Other(d())),
            RunResult::SandboxUnavailable(d()),
            RunResult::TimedOut,
            RunResult::Cancelled,
            RunResult::Stopped,
            RunResult::QuotaExhausted {
                text: String::new(),
            },
            RunResult::QuotaExhausted {
                text: "partial answer".into(),
            },
            RunResult::ModelUnavailable {
                model: "claude-opus-9".into(),
            },
            RunResult::Internal(d()),
        ]
    }

    #[test]
    fn every_result_has_non_empty_text_without_details() {
        for result in all_results() {
            for lost in [false, true] {
                for source in [
                    None,
                    Some(CredentialSource::Platform),
                    Some(CredentialSource::Tenant),
                ] {
                    let mut o = outcome(result.clone(), lost);
                    o.credential_source = source;
                    let text = outcome_text(&o, T);
                    assert!(!text.trim().is_empty(), "{result:?}");
                    for needle in [SECRET, "docker.sock", "AKIA", "detail "] {
                        assert!(!text.contains(needle), "{result:?}: {text}");
                    }
                    assert_eq!(text.starts_with(CONTEXT_LOST_NOTE), lost, "{text}");
                }
            }
        }
    }

    #[test]
    fn credential_failures_depend_on_the_source() {
        use ProviderError::*;
        let text = |e: ProviderError, source| {
            let mut o = outcome(RunResult::ProviderError(e), false);
            o.credential_source = source;
            outcome_text(&o, T)
        };
        let tenant = Some(CredentialSource::Tenant);
        let platform = Some(CredentialSource::Platform);
        // tenant-model-credentials "Key 被撤銷" / "租戶的 provider 帳戶額度用盡".
        assert_eq!(text(Auth("x".into()), tenant), TENANT_KEY_INVALID);
        assert_eq!(
            text(QuotaExhausted("x".into()), tenant),
            TENANT_KEY_QUOTA_EXHAUSTED
        );
        assert!(TENANT_KEY_INVALID.contains("workspace's API key is invalid"));
        assert!(TENANT_KEY_QUOTA_EXHAUSTED.contains("workspace's API key has used up"));
        // Platform texts are unchanged.
        for source in [None, platform] {
            assert_eq!(text(Auth("x".into()), source), PROVIDER_MISCONFIGURED);
            assert_eq!(text(QuotaExhausted("x".into()), source), QUOTA_EXHAUSTED);
        }
        // Other failures read the same whatever the source.
        assert_eq!(
            text(
                Transient {
                    retry_after: None,
                    message: "x".into()
                },
                tenant
            ),
            MODEL_UNAVAILABLE
        );
        assert_eq!(text(Other("x".into()), tenant), RUN_FAILED);
        // Distinct from the platform's and the workspace quota's texts.
        assert_ne!(TENANT_KEY_QUOTA_EXHAUSTED, QUOTA_EXHAUSTED);
        assert_ne!(TENANT_KEY_QUOTA_EXHAUSTED, TENANT_QUOTA_EXHAUSTED);
        assert_ne!(TENANT_KEY_INVALID, PROVIDER_MISCONFIGURED);
    }

    #[test]
    fn specific_texts() {
        use ProviderError::*;
        let p = |e| result_text(&RunResult::ProviderError(e), T);
        assert_eq!(
            p(Transient {
                retry_after: None,
                message: "overloaded".into()
            }),
            MODEL_UNAVAILABLE
        );
        assert_eq!(p(QuotaExhausted("x".into())), QUOTA_EXHAUSTED);
        assert!(QUOTA_EXHAUSTED.contains("quota has been used up"));
        assert_eq!(p(Auth("x".into())), PROVIDER_MISCONFIGURED);
        assert_eq!(p(Other("x".into())), RUN_FAILED);

        let r = |r| result_text(&r, T);
        assert_eq!(
            r(RunResult::Refused {
                text: String::new()
            }),
            REFUSED
        );
        assert!(r(RunResult::StepLimit { model_calls: 7 }).contains("step limit (7 model calls)"));
        assert_eq!(
            r(RunResult::Reply {
                text: "partial".into(),
                incomplete: true
            }),
            format!("partial\n\n{INCOMPLETE_NOTE}")
        );
        assert_eq!(r(RunResult::EmptyReply), EMPTY_REPLY);
        assert_eq!(
            r(RunResult::SandboxUnavailable("x".into())),
            SANDBOX_UNAVAILABLE
        );
        assert!(r(RunResult::TimedOut).contains("timed out after 10m"));
        assert_eq!(r(RunResult::Cancelled), CANCELLED);
        assert_eq!(r(RunResult::Stopped), STOPPED);
        assert_eq!(
            r(RunResult::QuotaExhausted { text: " ".into() }),
            TENANT_QUOTA_EXHAUSTED
        );
        assert_eq!(
            r(RunResult::QuotaExhausted {
                text: "half done".into()
            }),
            format!("half done\n\n{TENANT_QUOTA_STOPPED_NOTE}")
        );
        let unavailable = r(RunResult::ModelUnavailable {
            model: "claude-opus-9".into(),
        });
        assert_eq!(unavailable, MODEL_NOT_AVAILABLE);
        assert!(!unavailable.contains("claude-opus-9"));
        assert_ne!(TENANT_QUOTA_EXHAUSTED, QUOTA_EXHAUSTED);
        assert_eq!(r(RunResult::Internal("x".into())), RUN_FAILED);
        assert_eq!(
            r(RunResult::Reply {
                text: "hi".into(),
                incomplete: false
            }),
            "hi"
        );
    }

    #[test]
    fn failure_detail_is_empty_for_successes_and_descriptive_otherwise() {
        for result in all_results() {
            let detail = failure_detail(&result);
            assert_eq!(detail.is_empty(), result.is_success(), "{result:?}");
        }
    }

    #[test]
    fn fixed_texts_are_not_empty() {
        for t in [
            CONTEXT_LOST_NOTE,
            INCOMPLETE_NOTE,
            EMPTY_REPLY,
            RUN_FAILED,
            NOT_BOUND,
        ] {
            assert!(!t.trim().is_empty());
        }
        let line = line_not_bound(Some("https://x.example/console/w/t/line"), "小花");
        assert!(line.contains("LINE group is not bound"), "{line}");
        assert!(line.contains("\"小花 \""), "{line}");
        assert!(line.ends_with("\nhttps://x.example/console/w/t/line"));
        assert!(!line.contains("/agent bind"));
        assert!(!line_not_bound(None, "oma").contains('\n'));
        let id = AgentId::new("ops").unwrap();
        assert!(agent_disabled(&id).contains("`ops` is disabled"));
        assert!(agent_unknown(&id).contains("`ops`"));
    }

    #[test]
    fn human_duration_formats() {
        assert_eq!(human_duration(Duration::from_secs(0)), "0s");
        assert_eq!(human_duration(Duration::from_secs(90)), "1m 30s");
        assert_eq!(human_duration(Duration::from_secs(3600)), "1h");
    }
}
