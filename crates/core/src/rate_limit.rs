//! In-process keyed rate limiters (security-hardening D3, D9).
//!
//! * [`Gcra`]: generic cell rate algorithm with a burst, one `Instant` per
//!   key. Used for HTTP requests (per client IP, per console session).
//! * [`SlidingWindow`]: at most `limit` accepted events in any `window`,
//!   exact. Used for Discord messages per user, where "the 21st message
//!   within 10 minutes" must be refused regardless of spacing.
//!
//! Both report [`Decision::Limited::first_in_window`] so callers can log or
//! reply once per window instead of once per refused request. Both cap the
//! number of tracked keys at `max_keys`: when full, keys that no longer
//! carry state are dropped first; if none can be dropped, *new* keys are
//! refused (known keys keep working). Time is always passed in, so tests
//! need no sleeping.
//!
//! State lives in memory only and is lost on restart; that is deliberate
//! (writing every request to the database would turn an attack into
//! database load).

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Outcome of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allowed,
    Limited {
        /// How long until a request with this key will be accepted again.
        retry_after: Duration,
        /// True for the first refusal of this key in the current reporting
        /// window (callers log / reply only then).
        first_in_window: bool,
    },
}

impl Decision {
    pub fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }
}

/// [`Decision::Limited`] for a key refused because the limiter is full.
fn overflow() -> Decision {
    Decision::Limited {
        retry_after: Duration::from_secs(1),
        first_in_window: false,
    }
}

/// Whole seconds for a `Retry-After` header, at least 1.
pub fn retry_after_secs(d: Duration) -> u64 {
    let secs = d.as_secs() + u64::from(d.subsec_nanos() > 0);
    secs.max(1)
}

#[derive(Debug, Clone, Copy)]
struct GcraState {
    /// Theoretical arrival time.
    tat: Instant,
    /// Start of the reporting window of the last reported refusal.
    reported_at: Option<Instant>,
}

/// Generic cell rate algorithm: `per_minute` sustained, `burst` at once.
pub struct Gcra<K> {
    /// Emission interval: time one request "costs".
    interval: Duration,
    /// Tolerance: how far ahead of now the TAT may run (burst − 1 intervals).
    tolerance: Duration,
    /// Refusals are reported at most once per this period per key.
    report_window: Duration,
    max_keys: usize,
    state: Mutex<HashMap<K, GcraState>>,
}

impl<K: Hash + Eq + Clone> Gcra<K> {
    /// `per_minute` and `burst` must be ≥ 1 (validated by the config).
    pub fn new(per_minute: u32, burst: u32, max_keys: usize) -> Self {
        let per_minute = per_minute.max(1);
        let burst = burst.max(1);
        let interval = Duration::from_secs(60) / per_minute;
        Self {
            interval,
            tolerance: interval * (burst - 1),
            report_window: Duration::from_secs(60),
            max_keys: max_keys.max(1),
            state: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, key: &K, now: Instant) -> Decision {
        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(key) && map.len() >= self.max_keys {
            // Entries whose TAT has passed carry no state; drop them.
            map.retain(|_, s| s.tat > now);
            if map.len() >= self.max_keys {
                return overflow();
            }
        }
        let entry = map.entry(key.clone()).or_insert(GcraState {
            tat: now,
            reported_at: None,
        });
        let tat = entry.tat.max(now);
        let allow_at = tat.checked_sub(self.tolerance).unwrap_or(now);
        if allow_at > now {
            let first_in_window = match entry.reported_at {
                Some(at) if now.saturating_duration_since(at) < self.report_window => false,
                _ => {
                    entry.reported_at = Some(now);
                    true
                }
            };
            return Decision::Limited {
                retry_after: allow_at - now,
                first_in_window,
            };
        }
        entry.tat = tat + self.interval;
        Decision::Allowed
    }

    /// Number of tracked keys (tests, metrics).
    pub fn len(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug, Default)]
struct WindowState {
    /// Times of accepted events within the window, oldest first.
    accepted: VecDeque<Instant>,
    /// A refusal was already reported until this time (the end of the
    /// window that was full when it was reported).
    reported_until: Option<Instant>,
}

/// At most `limit` accepted events per key in any `window`.
pub struct SlidingWindow<K> {
    limit: usize,
    window: Duration,
    max_keys: usize,
    state: Mutex<HashMap<K, WindowState>>,
}

impl<K: Hash + Eq + Clone> SlidingWindow<K> {
    /// `limit` ≥ 1 and `window` > 0 (a limit of 0 means "disabled" and is
    /// handled by the caller).
    pub fn new(limit: u32, window: Duration, max_keys: usize) -> Self {
        Self {
            limit: (limit as usize).max(1),
            window: window.max(Duration::from_millis(1)),
            max_keys: max_keys.max(1),
            state: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, key: &K, now: Instant) -> Decision {
        let window = self.window;
        let expire = |s: &mut WindowState| {
            while s
                .accepted
                .front()
                .is_some_and(|t| now.saturating_duration_since(*t) >= window)
            {
                s.accepted.pop_front();
            }
        };
        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(key) && map.len() >= self.max_keys {
            map.retain(|_, s| {
                expire(s);
                !s.accepted.is_empty() || s.reported_until.is_some_and(|u| u > now)
            });
            if map.len() >= self.max_keys {
                return overflow();
            }
        }
        let entry = map.entry(key.clone()).or_default();
        expire(entry);
        if entry.accepted.len() < self.limit {
            entry.accepted.push_back(now);
            return Decision::Allowed;
        }
        // Full: the oldest accepted event leaves the window first.
        let free_at = entry.accepted.front().copied().unwrap_or(now) + window;
        let first_in_window = match entry.reported_until {
            Some(until) if until > now => false,
            _ => {
                entry.reported_until = Some(free_at);
                true
            }
        };
        Decision::Limited {
            retry_after: free_at.saturating_duration_since(now),
            first_in_window,
        }
    }

    pub fn len(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Rate-limit key of a client address: IPv4 as is, IPv6 by its /64 so a
/// client cannot dodge the limit by rotating addresses within its prefix.
/// IPv4-mapped IPv6 addresses are treated as IPv4.
pub fn ip_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return IpAddr::V4(v4);
            }
            let seg = v6.segments();
            IpAddr::V6(std::net::Ipv6Addr::new(
                seg[0], seg[1], seg[2], seg[3], 0, 0, 0, 0,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn gcra_allows_burst_then_limits() {
        let l = Gcra::new(30, 10, 1000);
        let t0 = Instant::now();
        for i in 0..10 {
            assert!(l.check(&"a", t0).is_allowed(), "request {i}");
        }
        match l.check(&"a", t0) {
            Decision::Limited {
                retry_after,
                first_in_window,
            } => {
                assert!(first_in_window);
                assert_eq!(retry_after, secs(2)); // 60s / 30
            }
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn gcra_recovers_after_retry_after() {
        let l = Gcra::new(30, 1, 1000);
        let t0 = Instant::now();
        assert!(l.check(&"a", t0).is_allowed());
        let Decision::Limited { retry_after, .. } = l.check(&"a", t0) else {
            panic!("expected limit")
        };
        assert!(
            !l.check(&"a", t0 + retry_after - Duration::from_millis(1))
                .is_allowed()
        );
        assert!(l.check(&"a", t0 + retry_after).is_allowed());
    }

    #[test]
    fn gcra_sustained_rate() {
        let l = Gcra::new(60, 1, 1000);
        let t0 = Instant::now();
        for i in 0..100 {
            assert!(l.check(&"a", t0 + secs(i)).is_allowed(), "tick {i}");
        }
    }

    #[test]
    fn gcra_keys_are_independent() {
        let l = Gcra::new(30, 1, 1000);
        let t0 = Instant::now();
        assert!(l.check(&"a", t0).is_allowed());
        assert!(!l.check(&"a", t0).is_allowed());
        assert!(l.check(&"b", t0).is_allowed());
    }

    #[test]
    fn gcra_reports_first_refusal_once_per_minute() {
        let l = Gcra::new(1, 1, 1000);
        let t0 = Instant::now();
        assert!(l.check(&"a", t0).is_allowed());
        let mut firsts = 0;
        for i in 0..1000 {
            if let Decision::Limited {
                first_in_window: true,
                ..
            } = l.check(&"a", t0 + Duration::from_millis(i))
            {
                firsts += 1;
            }
        }
        assert_eq!(firsts, 1);
        // Still limited 59s in (rate 1/min), but a new reporting window
        // starts after 60s from the first report.
        assert!(matches!(
            l.check(&"a", t0 + secs(59)),
            Decision::Limited {
                first_in_window: false,
                ..
            }
        ));
    }

    #[test]
    fn gcra_full_limiter_drops_idle_keys_then_refuses_new_ones() {
        let l = Gcra::new(60, 1, 2);
        let t0 = Instant::now();
        assert!(l.check(&1, t0).is_allowed());
        assert!(l.check(&2, t0).is_allowed());
        // Full, nothing idle yet: a new key is refused, known keys work.
        assert!(!l.check(&3, t0).is_allowed());
        assert!(l.check(&1, t0 + secs(1)).is_allowed());
        // Key 2's TAT has passed after 1s: it is dropped for key 3.
        assert!(l.check(&3, t0 + secs(2)).is_allowed());
        assert!(l.len() <= 2);
    }

    #[test]
    fn window_refuses_21st_regardless_of_spacing() {
        let l = SlidingWindow::new(20, secs(600), 1000);
        let t0 = Instant::now();
        for i in 0..20 {
            assert!(l.check(&"u", t0 + secs(i * 25)).is_allowed(), "msg {i}");
        }
        // 20 messages spread over 475s; the 21st at 590s is refused.
        match l.check(&"u", t0 + secs(590)) {
            Decision::Limited {
                retry_after,
                first_in_window,
            } => {
                assert!(first_in_window);
                assert_eq!(retry_after, secs(10)); // first one leaves at 600s
            }
            d => panic!("{d:?}"),
        }
        assert!(l.check(&"u", t0 + secs(600)).is_allowed());
    }

    #[test]
    fn window_reports_once_per_full_window() {
        let l = SlidingWindow::new(2, secs(600), 1000);
        let t0 = Instant::now();
        assert!(l.check(&"u", t0).is_allowed());
        assert!(l.check(&"u", t0).is_allowed());
        let firsts: usize = (1..=6)
            .filter(|i| {
                matches!(
                    l.check(&"u", t0 + secs(*i)),
                    Decision::Limited {
                        first_in_window: true,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(firsts, 1);
        // Recovers after the window, and a later overflow is reported again.
        assert!(l.check(&"u", t0 + secs(600)).is_allowed());
        assert!(l.check(&"u", t0 + secs(601)).is_allowed());
        assert!(matches!(
            l.check(&"u", t0 + secs(602)),
            Decision::Limited {
                first_in_window: true,
                ..
            }
        ));
    }

    #[test]
    fn window_keys_are_independent() {
        let l = SlidingWindow::new(1, secs(60), 1000);
        let t0 = Instant::now();
        assert!(l.check(&("t1", "a"), t0).is_allowed());
        assert!(!l.check(&("t1", "a"), t0).is_allowed());
        assert!(l.check(&("t1", "b"), t0).is_allowed());
        assert!(l.check(&("t2", "a"), t0).is_allowed());
    }

    #[test]
    fn window_full_limiter_drops_expired_keys() {
        let l = SlidingWindow::new(1, secs(60), 1);
        let t0 = Instant::now();
        assert!(l.check(&"a", t0).is_allowed());
        assert!(!l.check(&"b", t0).is_allowed());
        assert!(l.check(&"b", t0 + secs(60)).is_allowed());
        assert_eq!(l.len(), 1);
    }

    #[test]
    fn retry_after_rounds_up() {
        assert_eq!(retry_after_secs(Duration::ZERO), 1);
        assert_eq!(retry_after_secs(Duration::from_millis(1500)), 2);
        assert_eq!(retry_after_secs(secs(3)), 3);
    }

    #[test]
    fn ipv6_keys_by_64_prefix() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:bbbb::9".parse().unwrap();
        let c: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(ip_key(a), ip_key(b));
        assert_ne!(ip_key(a), ip_key(c));
        let v4: IpAddr = "203.0.113.7".parse().unwrap();
        assert_eq!(ip_key(v4), v4);
        let mapped: IpAddr = "::ffff:203.0.113.7".parse().unwrap();
        assert_eq!(ip_key(mapped), v4);
    }
}
