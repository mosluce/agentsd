use agents_core::AgentId;
use agents_store::{CheckFailure, StoreError};

/// Errors of [`crate::ScheduleService`]; the messages are meant to be shown
/// to the administrator who issued the command.
#[derive(Debug, thiserror::Error)]
pub enum ScheduleError {
    #[error(
        "invalid cron expression `{expr}`: {reason}. Use five fields: minute hour day-of-month month day-of-week, e.g. `0 9 * * 1-5`"
    )]
    InvalidCron { expr: String, reason: String },
    #[error("unknown time zone `{0}`; use an IANA name such as `Asia/Taipei` or `UTC`")]
    UnknownTimeZone(String),
    #[error("cron expression `{0}` never fires")]
    NeverFires(String),
    #[error(
        "schedule runs too often: {} between runs, the minimum interval is {}",
        human_secs(*actual_secs),
        human_secs(*min_secs)
    )]
    IntervalTooShort { min_secs: u64, actual_secs: u64 },
    #[error("the prompt must not be empty")]
    EmptyPrompt,
    #[error("results cannot be delivered to `{0}` channels")]
    UnsupportedChannel(String),
    #[error("schedule not found")]
    NotFound,
    #[error("the previous run of this schedule is still in progress")]
    AlreadyRunning,
    #[error("agent `{0}` is disabled")]
    AgentDisabled(AgentId),
    #[error("agent `{0}` is not configured")]
    UnknownAgent(AgentId),
    #[error("the run was not started: {0}")]
    Blocked(crate::SkipReason),
    #[error(
        "this agent already has the maximum of {max} schedules (pending proposals included); delete one first"
    )]
    LimitReached { max: u32 },
    #[error("results can only be delivered to a channel bound to this agent")]
    ChannelNotBound,
    #[error(
        "direct messages can only be sent to the person the schedule is for (the member creating it, or whoever asked the agent)"
    )]
    RecipientNotAllowed,
    #[error("an agent cannot do this directly; propose the change for an admin to approve")]
    AgentNotAllowed,
    #[error("only agents propose schedule changes")]
    MemberCannotPropose,
    #[error("the change does not modify anything")]
    NothingToChange,
    #[error("the schedule is not paused")]
    NotPaused,
    #[error("proposal not found")]
    ProposalNotFound,
    #[error("internal error: {0}")]
    Store(#[from] StoreError),
}

impl ScheduleError {
    pub(crate) fn from_check(failure: CheckFailure) -> Self {
        match failure {
            CheckFailure::TargetMissing => Self::NotFound,
            CheckFailure::LimitReached => Self::LimitReached {
                max: crate::MAX_SCHEDULES_PER_AGENT,
            },
            CheckFailure::ChannelNotBound => Self::ChannelNotBound,
        }
    }
}

/// `90` → `1m 30s`, `3600` → `1h`.
fn human_secs(secs: u64) -> String {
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

    #[test]
    fn human_secs_formats_units() {
        assert_eq!(human_secs(0), "0s");
        assert_eq!(human_secs(59), "59s");
        assert_eq!(human_secs(300), "5m");
        assert_eq!(human_secs(3690), "1h 1m 30s");
    }

    #[test]
    fn interval_error_names_the_minimum() {
        let e = ScheduleError::IntervalTooShort {
            min_secs: 300,
            actual_secs: 60,
        };
        assert_eq!(
            e.to_string(),
            "schedule runs too often: 1m between runs, the minimum interval is 5m"
        );
    }
}
