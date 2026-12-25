//! Where a schedule's results go (agent-schedules design D2).
//!
//! A schedule stores its destination as `channel_kind` + `channel_key`:
//!
//! | `channel_kind`         | `channel_key`         | delivered as                                  |
//! |------------------------|-----------------------|-----------------------------------------------|
//! | `<adapter>` (`discord`) | bound channel id      | a new thread in the channel                   |
//! | `<adapter>_dm` (`discord_dm`) | recipient user id | a direct message from the tenant's bot      |
//!
//! Channel destinations keep the adapter kind itself (existing schedules
//! and the channel bindings use `discord`), so no data migration is needed.

use agents_core::channel::OutboundTarget;

/// Suffix of the stored `channel_kind` of direct-message destinations.
pub const DIRECT_MESSAGE_SUFFIX: &str = "_dm";

/// A schedule's destination.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ScheduleDelivery {
    /// A new thread in `channel_id`, which must be bound to the schedule's
    /// agent.
    Channel {
        /// Adapter kind, e.g. `discord`.
        channel_kind: String,
        channel_id: String,
    },
    /// A direct message to `user_id`, who must be the person the schedule
    /// was created for (the console or `/schedule` member, or whoever asked
    /// the agent to propose it).
    DirectMessage {
        /// Adapter kind, e.g. `discord`.
        channel_kind: String,
        user_id: String,
    },
}

impl ScheduleDelivery {
    /// A channel destination on `channel_kind`'s adapter.
    pub fn channel(channel_kind: impl Into<String>, channel_id: impl Into<String>) -> Self {
        Self::Channel {
            channel_kind: channel_kind.into(),
            channel_id: channel_id.into(),
        }
    }

    /// A direct message through `channel_kind`'s adapter.
    pub fn direct_message(channel_kind: impl Into<String>, user_id: impl Into<String>) -> Self {
        Self::DirectMessage {
            channel_kind: channel_kind.into(),
            user_id: user_id.into(),
        }
    }

    /// Interprets a stored `channel_kind` / `channel_key` pair.
    pub fn from_stored(channel_kind: &str, channel_key: &str) -> Self {
        match channel_kind.strip_suffix(DIRECT_MESSAGE_SUFFIX) {
            Some(adapter) if !adapter.is_empty() => Self::direct_message(adapter, channel_key),
            _ => Self::channel(channel_kind, channel_key),
        }
    }

    /// The `channel_kind` stored for this destination.
    pub fn stored_kind(&self) -> String {
        match self {
            Self::Channel { channel_kind, .. } => channel_kind.clone(),
            Self::DirectMessage { channel_kind, .. } => {
                format!("{channel_kind}{DIRECT_MESSAGE_SUFFIX}")
            }
        }
    }

    /// The `channel_key` stored for this destination.
    pub fn stored_key(&self) -> &str {
        match self {
            Self::Channel { channel_id, .. } => channel_id,
            Self::DirectMessage { user_id, .. } => user_id,
        }
    }

    /// The adapter results are sent through.
    pub fn adapter_kind(&self) -> &str {
        match self {
            Self::Channel { channel_kind, .. } | Self::DirectMessage { channel_kind, .. } => {
                channel_kind
            }
        }
    }

    pub fn is_direct_message(&self) -> bool {
        matches!(self, Self::DirectMessage { .. })
    }

    /// Where to send a run's result.
    pub(crate) fn target(&self, title: String) -> OutboundTarget {
        match self {
            Self::Channel {
                channel_kind,
                channel_id,
            } => OutboundTarget::NewConversation {
                channel_kind: channel_kind.clone(),
                channel_key: channel_id.clone(),
                title,
            },
            Self::DirectMessage {
                channel_kind,
                user_id,
            } => OutboundTarget::DirectMessage {
                channel_kind: channel_kind.clone(),
                user_id: user_id.clone(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_form_round_trips() {
        for d in [
            ScheduleDelivery::channel("discord", "123"),
            ScheduleDelivery::direct_message("discord", "42"),
        ] {
            assert_eq!(
                ScheduleDelivery::from_stored(&d.stored_kind(), d.stored_key()),
                d
            );
        }
        assert_eq!(
            ScheduleDelivery::direct_message("discord", "42").stored_kind(),
            "discord_dm"
        );
        assert_eq!(
            ScheduleDelivery::from_stored("discord", "1"),
            ScheduleDelivery::channel("discord", "1")
        );
        // A bare suffix is not a direct message to an empty adapter.
        assert_eq!(
            ScheduleDelivery::from_stored("_dm", "1"),
            ScheduleDelivery::channel("_dm", "1")
        );
    }
}
