//! OAuth flows waiting for Google's callback.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use agents_core::{AgentKey, TenantId};
use agents_store::SecretString;

/// One authorization in progress: whose it is and the PKCE verifier that
/// must accompany the code exchange (held server-side, never sent to the
/// browser).
pub struct PendingAuthorization {
    pub tenant: TenantId,
    pub agent: AgentKey,
    /// The Discord user who requested the link (for audit logging).
    pub discord_user_id: String,
    pub verifier: SecretString,
    /// Console page to return to after the callback (from the signed link;
    /// already validated by `signed_link::verify`).
    pub return_to: Option<String>,
    /// Name chosen for the agent's dedicated calendar (Calendar only).
    pub calendar_name: Option<String>,
}

struct Entry {
    pending: PendingAuthorization,
    expires: Instant,
}

/// OAuth flows waiting for Google's callback, keyed by the random `state`.
///
/// Holds at most `capacity` live entries; each expires `ttl` after it was
/// inserted and can be taken only once.
pub struct PendingAuthorizations {
    capacity: usize,
    ttl: Duration,
    map: Mutex<HashMap<String, Entry>>,
}

impl PendingAuthorizations {
    /// Default bound on concurrent authorizations.
    pub const DEFAULT_CAPACITY: usize = 256;

    pub fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity,
            ttl,
            map: Mutex::new(HashMap::new()),
        }
    }

    /// Lifetime of each entry.
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Record a new flow under `state`. Expired entries are dropped first;
    /// returns `false` (and stores nothing) when `capacity` live entries
    /// are already pending.
    pub fn insert(&self, state: String, pending: PendingAuthorization) -> bool {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        map.retain(|_, e| e.expires > now);
        if map.len() >= self.capacity {
            return false;
        }
        map.insert(
            state,
            Entry {
                pending,
                expires: now + self.ttl,
            },
        );
        true
    }

    /// Remove and return the flow for `state`, unless it has expired.
    pub fn take(&self, state: &str) -> Option<PendingAuthorization> {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(state)
            .filter(|e| e.expires > Instant::now())
            .map(|e| e.pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_core::AgentId;

    fn pending(user: &str) -> PendingAuthorization {
        let tenant = TenantId::random();
        PendingAuthorization {
            tenant,
            agent: AgentKey::derive(tenant, &AgentId::new("a").unwrap()),
            discord_user_id: user.into(),
            verifier: SecretString::new("v".to_owned()),
            return_to: None,
            calendar_name: None,
        }
    }

    #[test]
    fn take_returns_entry_once() {
        let p = PendingAuthorizations::new(4, Duration::from_secs(60));
        assert!(p.insert("s1".into(), pending("u1")));
        assert!(p.take("nope").is_none());
        let got = p.take("s1").unwrap();
        assert_eq!(got.discord_user_id, "u1");
        assert_eq!(got.verifier.expose(), "v");
        assert!(p.take("s1").is_none());
    }

    #[test]
    fn capacity_is_enforced() {
        let p = PendingAuthorizations::new(2, Duration::from_secs(60));
        assert!(p.insert("a".into(), pending("u")));
        assert!(p.insert("b".into(), pending("u")));
        assert!(!p.insert("c".into(), pending("u")));
        assert!(p.take("c").is_none());
        p.take("a").unwrap();
        assert!(p.insert("c".into(), pending("u")));
    }

    #[test]
    fn expired_entries_are_not_returned_and_free_capacity() {
        let p = PendingAuthorizations::new(1, Duration::from_millis(20));
        assert!(p.insert("a".into(), pending("u")));
        std::thread::sleep(Duration::from_millis(40));
        assert!(p.take("a").is_none());
        assert!(p.insert("b".into(), pending("u")));
        std::thread::sleep(Duration::from_millis(40));
        // The expired "b" is dropped on insert, so "c" fits.
        assert!(p.insert("c".into(), pending("u")));
    }
}
