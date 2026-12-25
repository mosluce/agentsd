//! Retry policy for transient provider errors.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Exponential backoff for [`crate::ProviderError::Transient`] errors only.
///
/// Delay before retry `n` (0-based) is `base_delay * 2^n`, capped at
/// `max_delay`; with `jitter` the delay is drawn from `[d/2, d]`. When the
/// provider suggests a wait (`retry-after`), that wait is used instead —
/// and never shortened by the cap, because the spec requires honouring it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Retries after the first attempt (so at most `max_retries + 1` calls).
    pub max_retries: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
    /// Randomise delays to spread out retries; disable for deterministic
    /// tests.
    pub jitter: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
            jitter: true,
        }
    }
}

impl RetryPolicy {
    /// No retries at all.
    pub fn none() -> Self {
        Self {
            max_retries: 0,
            ..Self::default()
        }
    }

    /// Deterministic policy (no jitter) with the given delays; for tests.
    pub fn deterministic(max_retries: u32, base_delay: Duration, max_delay: Duration) -> Self {
        Self {
            max_retries,
            base_delay,
            max_delay,
            jitter: false,
        }
    }

    /// Delay before retry number `retry` (0-based).
    pub fn delay(&self, retry: u32, retry_after: Option<Duration>) -> Duration {
        if let Some(ra) = retry_after {
            return ra;
        }
        let factor = 2u32.saturating_pow(retry.min(31));
        let d = self.base_delay.saturating_mul(factor).min(self.max_delay);
        if !self.jitter || d.is_zero() {
            return d;
        }
        // Cheap jitter without an RNG dependency: sub-second clock noise.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|t| t.subsec_nanos())
            .unwrap_or(0);
        let half = d / 2;
        let span = half.as_nanos().max(1);
        half + Duration::from_nanos((u128::from(nanos) % span) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let p = RetryPolicy::default();
        assert_eq!(p.max_retries, 3);
        assert!(p.jitter);
    }

    #[test]
    fn exponential_and_capped() {
        let p =
            RetryPolicy::deterministic(5, Duration::from_millis(100), Duration::from_millis(500));
        assert_eq!(p.delay(0, None), Duration::from_millis(100));
        assert_eq!(p.delay(1, None), Duration::from_millis(200));
        assert_eq!(p.delay(2, None), Duration::from_millis(400));
        assert_eq!(p.delay(3, None), Duration::from_millis(500));
        assert_eq!(p.delay(40, None), Duration::from_millis(500));
    }

    #[test]
    fn retry_after_wins_even_above_cap() {
        let p = RetryPolicy::deterministic(3, Duration::from_millis(1), Duration::from_millis(10));
        assert_eq!(
            p.delay(0, Some(Duration::from_secs(2))),
            Duration::from_secs(2)
        );
    }

    #[test]
    fn jitter_stays_in_range() {
        let p = RetryPolicy {
            jitter: true,
            ..RetryPolicy::deterministic(3, Duration::from_millis(100), Duration::from_secs(1))
        };
        for i in 0..4 {
            let full = Duration::from_millis(100 * 2u64.pow(i));
            let d = p.delay(i, None);
            assert!(d >= full / 2 && d <= full, "{d:?}");
        }
    }
}
