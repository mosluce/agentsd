//! Cron expressions evaluated in an IANA time zone.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use croner::Cron;
use croner::parser::{CronParser, Seconds, Year};

use crate::ScheduleError;

/// A parsed cron expression bound to the time zone it is evaluated in.
#[derive(Debug, Clone)]
pub struct CronSchedule {
    cron: Cron,
    tz: Tz,
}

impl CronSchedule {
    /// Parses a standard five-field cron expression (`min hour dom month dow`)
    /// and an IANA time zone name such as `Asia/Taipei`.
    pub fn parse(expr: &str, timezone: &str) -> Result<Self, ScheduleError> {
        let cron = CronParser::builder()
            .seconds(Seconds::Disallowed)
            .year(Year::Disallowed)
            .build()
            .parse(expr.trim())
            .map_err(|e| ScheduleError::InvalidCron {
                expr: expr.to_owned(),
                reason: e.to_string(),
            })?;
        let tz = timezone
            .trim()
            .parse::<Tz>()
            .map_err(|_| ScheduleError::UnknownTimeZone(timezone.to_owned()))?;
        Ok(Self { cron, tz })
    }

    pub fn timezone(&self) -> Tz {
        self.tz
    }

    /// First fire time strictly after `t`.
    pub fn next_after(&self, t: DateTime<Utc>) -> Option<DateTime<Tz>> {
        self.cron
            .find_next_occurrence(&t.with_timezone(&self.tz), false)
            .ok()
    }

    /// Latest fire time at or before `t`.
    pub fn last_at_or_before(&self, t: DateTime<Utc>) -> Option<DateTime<Tz>> {
        self.cron
            .find_previous_occurrence(&t.with_timezone(&self.tz), true)
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    #[test]
    fn next_fire_time_is_computed_in_the_schedule_time_zone() {
        let s = CronSchedule::parse("0 9 * * 1-5", "Asia/Taipei").unwrap();
        // Friday 2026-01-02 02:00 UTC = 10:00 Taipei → next is Monday 09:00 Taipei.
        let now = Utc.with_ymd_and_hms(2026, 1, 2, 2, 0, 0).unwrap();
        let next = s.next_after(now).unwrap();
        assert_eq!(next.to_rfc3339(), "2026-01-05T09:00:00+08:00");
        assert_eq!(
            next.with_timezone(&Utc),
            Utc.with_ymd_and_hms(2026, 1, 5, 1, 0, 0).unwrap()
        );
    }

    #[test]
    fn last_fire_time_is_inclusive() {
        let s = CronSchedule::parse("0 * * * *", "UTC").unwrap();
        let t = Utc.with_ymd_and_hms(2026, 1, 1, 9, 0, 0).unwrap();
        assert_eq!(s.last_at_or_before(t).unwrap().with_timezone(&Utc), t);
        let later = t + chrono::Duration::minutes(59);
        assert_eq!(s.last_at_or_before(later).unwrap().with_timezone(&Utc), t);
    }

    #[test]
    fn rejects_seconds_field_and_garbage() {
        for expr in ["", "* * * *", "0 0 9 * * 1-5", "61 * * * *", "every day"] {
            assert!(
                matches!(
                    CronSchedule::parse(expr, "UTC"),
                    Err(ScheduleError::InvalidCron { .. })
                ),
                "{expr:?}"
            );
        }
    }

    #[test]
    fn rejects_unknown_time_zone() {
        assert!(matches!(
            CronSchedule::parse("0 9 * * *", "Mars/Olympus"),
            Err(ScheduleError::UnknownTimeZone(_))
        ));
    }
}
