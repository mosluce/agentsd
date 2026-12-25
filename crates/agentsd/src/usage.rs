//! Helpers of `agentsd usage` (see [`crate::admin`]): date ranges and cost
//! formatting.

use anyhow::{Context, bail};
use chrono::{DateTime, NaiveDate, Utc};

/// `[from 00:00, to + 1 day 00:00)` in UTC: `to` is inclusive.
pub fn date_range(
    from: NaiveDate,
    to: NaiveDate,
) -> anyhow::Result<(DateTime<Utc>, DateTime<Utc>)> {
    if to < from {
        bail!("--to ({to}) is before --from ({from})");
    }
    let end = to
        .succ_opt()
        .context("--to is out of range")?
        .and_hms_opt(0, 0, 0)
        .context("invalid --to")?
        .and_utc();
    let start = from
        .and_hms_opt(0, 0, 0)
        .context("invalid --from")?
        .and_utc();
    Ok((start, end))
}

/// micro-USD → `12.345678`.
pub fn format_usd(micros: u64) -> String {
    format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    #[test]
    fn range_is_utc_days_with_inclusive_end() {
        let (a, b) = date_range(d("2026-11-01"), d("2026-11-30")).unwrap();
        assert_eq!(a.to_rfc3339(), "2026-11-01T00:00:00+00:00");
        assert_eq!(b.to_rfc3339(), "2026-12-01T00:00:00+00:00");
        let (a, b) = date_range(d("2026-11-01"), d("2026-11-01")).unwrap();
        assert_eq!((b - a).num_hours(), 24);
        assert!(date_range(d("2026-11-02"), d("2026-11-01")).is_err());
    }

    #[test]
    fn usd_has_six_decimals() {
        assert_eq!(format_usd(0), "0.000000");
        assert_eq!(format_usd(14_000), "0.014000");
        assert_eq!(format_usd(12_345_678), "12.345678");
    }
}
