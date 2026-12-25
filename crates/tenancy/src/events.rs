//! [`TenantEvent`]: what changed about a tenant (design D6, D8).
//!
//! Changes made in another process (the operator CLI) reach the running
//! daemon through the store's `tenant_events` log, which the daemon polls;
//! [`TenantEvent::from_store`] maps a log entry to the event the runtime
//! components act on. In-process writers (the console) can dispatch events
//! directly.

use agents_core::{AgentKey, TenantId};
use agents_store::TenantEventKind;

/// A change the runtime components react to.
///
/// | event            | Discord bots (`BotSupervisor`) | runner / directory / quota            |
/// |------------------|--------------------------------|---------------------------------------|
/// | `BotChanged`     | restart the tenant's client    | —                                     |
/// | `Suspended`      | stop the client                | refuse new runs, cancel in-flight runs |
/// | `Resumed`        | start the client               | accept runs again                     |
/// | `Deleted`        | stop the client                | cancel runs, drop caches and files    |
/// | `LimitsChanged`  | —                              | reload quota and concurrency limit    |
/// | `AgentChanged`   | —                              | reload the agent definition           |
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TenantEvent {
    /// The tenant's bot token was registered, replaced or removed.
    BotChanged {
        tenant_id: TenantId,
    },
    Suspended {
        tenant_id: TenantId,
    },
    Resumed {
        tenant_id: TenantId,
    },
    Deleted {
        tenant_id: TenantId,
    },
    /// The monthly quota or the concurrency limit changed.
    LimitsChanged {
        tenant_id: TenantId,
    },
    /// The tenant's allowed guilds (own bot) changed (inbound-ingress-split
    /// D8): the ingress re-syncs the bot's guild commands.
    GuildsChanged {
        tenant_id: TenantId,
    },
    /// The tenant's shared-bot guild claims changed (inbound-ingress-split
    /// D8): the ingress re-syncs the shared bot.
    SharedGuildsChanged {
        tenant_id: TenantId,
    },
    /// An agent definition was created, changed or deleted outside the
    /// directory of this process.
    AgentChanged {
        tenant_id: TenantId,
        key: AgentKey,
    },
}

impl TenantEvent {
    pub fn tenant_id(&self) -> TenantId {
        match *self {
            Self::BotChanged { tenant_id }
            | Self::Suspended { tenant_id }
            | Self::Resumed { tenant_id }
            | Self::Deleted { tenant_id }
            | Self::LimitsChanged { tenant_id }
            | Self::GuildsChanged { tenant_id }
            | Self::SharedGuildsChanged { tenant_id }
            | Self::AgentChanged { tenant_id, .. } => tenant_id,
        }
    }

    /// The event for a `tenant_events` log entry, or `None` for kinds the
    /// runtime does not act on (a newly created tenant has no bot, agents
    /// or runs yet).
    pub fn from_kind(tenant_id: TenantId, kind: TenantEventKind) -> Option<Self> {
        Some(match kind {
            TenantEventKind::Created => return None,
            TenantEventKind::Suspended => Self::Suspended { tenant_id },
            TenantEventKind::Resumed => Self::Resumed { tenant_id },
            TenantEventKind::QuotaChanged | TenantEventKind::ConcurrencyChanged => {
                Self::LimitsChanged { tenant_id }
            }
            TenantEventKind::BotChanged => Self::BotChanged { tenant_id },
            TenantEventKind::Deleted => Self::Deleted { tenant_id },
            TenantEventKind::GuildsChanged => Self::GuildsChanged { tenant_id },
            TenantEventKind::SharedGuildsChanged => Self::SharedGuildsChanged { tenant_id },
        })
    }

    /// Like [`TenantEvent::from_kind`], for a stored event.
    pub fn from_store(event: &agents_store::TenantEvent) -> Option<Self> {
        Self::from_kind(event.tenant_id, event.kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_kinds_map_to_runtime_events() {
        let t = TenantId::random();
        let cases = [
            (TenantEventKind::Created, None),
            (
                TenantEventKind::Suspended,
                Some(TenantEvent::Suspended { tenant_id: t }),
            ),
            (
                TenantEventKind::Resumed,
                Some(TenantEvent::Resumed { tenant_id: t }),
            ),
            (
                TenantEventKind::QuotaChanged,
                Some(TenantEvent::LimitsChanged { tenant_id: t }),
            ),
            (
                TenantEventKind::ConcurrencyChanged,
                Some(TenantEvent::LimitsChanged { tenant_id: t }),
            ),
            (
                TenantEventKind::BotChanged,
                Some(TenantEvent::BotChanged { tenant_id: t }),
            ),
            (
                TenantEventKind::Deleted,
                Some(TenantEvent::Deleted { tenant_id: t }),
            ),
        ];
        for (kind, expected) in cases {
            assert_eq!(TenantEvent::from_kind(t, kind), expected, "{kind:?}");
            if let Some(e) = expected {
                assert_eq!(e.tenant_id(), t);
            }
        }
        let key = AgentKey::random();
        assert_eq!(
            TenantEvent::AgentChanged { tenant_id: t, key }.tenant_id(),
            t
        );
    }
}
