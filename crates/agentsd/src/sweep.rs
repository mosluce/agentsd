//! Periodic orphan cleanup (gvisor-sandbox design D5), security event
//! prune (security-hardening D6) and run trace prune (run-cost-trace D5).
//! The skill proposal expiry pass was removed with skill proposals
//! (skill-direct-apply D6).
//!
//! A run removes its container when it ends, but the engine can finish a
//! create request after the run gave up on it (the start was abandoned, or
//! [`agents_core::tool::LazySandbox::stop`] hit its bound). Such a container
//! must not live until the next platform start: every
//! `[sandbox] orphan_sweep_secs` the daemon removes this instance's
//! containers that belong to no active run of the [`AgentRunner`] and were
//! created at least [`ORPHAN_MIN_AGE`] ago (so a run whose container is
//! being created right now is never raced). Containers of other instances
//! are never considered.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDate;

use tokio::time::MissedTickBehavior;

use crate::runner::AgentRunner;

/// Containers younger than this are left alone by the sweep.
pub const ORPHAN_MIN_AGE: Duration = Duration::from_secs(120);

/// Timing of the sweep; injectable so tests do not wait minutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SweepSettings {
    /// Time between two sweeps; the first one runs one interval after start
    /// (the startup cleanup already removed every container of the instance).
    pub interval: Duration,
    /// Minimum container age; see [`ORPHAN_MIN_AGE`].
    pub min_age: Duration,
}

impl SweepSettings {
    /// The production settings from `[sandbox]`.
    pub fn from_config(config: &agents_core::config::SandboxSettings) -> Self {
        Self {
            interval: config.orphan_sweep_interval(),
            min_age: ORPHAN_MIN_AGE,
        }
    }
}

/// Sweeps every `settings.interval` until `stop` resolves. Failures are
/// logged and retried at the next tick.
pub async fn run_orphan_sweep(
    runner: Arc<AgentRunner>,
    settings: SweepSettings,
    stop: impl Future<Output = ()>,
) {
    let start = tokio::time::Instant::now() + settings.interval;
    let mut ticks = tokio::time::interval_at(start, settings.interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut stop = std::pin::pin!(stop);
    loop {
        tokio::select! {
            biased;
            () = &mut stop => return,
            _ = ticks.tick() => {}
        }
        match runner.sweep_orphans(settings.min_age).await {
            Ok(0) => tracing::debug!("orphan sweep: nothing to remove"),
            Ok(n) => {
                tracing::warn!(
                    count = n,
                    "orphan sweep removed tool containers no active run owns"
                )
            }
            Err(e) => tracing::warn!(error = %e, "orphan sweep failed; retrying at the next tick"),
        }
    }
}

/// Timing of the security event prune (security-hardening D6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditPruneSettings {
    /// Delay before the first prune after start.
    pub first_after: Duration,
    /// Time between two prunes.
    pub interval: Duration,
    /// Events older than this are deleted (`[security] audit_retention_days`).
    pub retention: Duration,
}

impl AuditPruneSettings {
    /// Time between two prunes in production.
    pub const INTERVAL: Duration = Duration::from_secs(6 * 3600);
    /// Delay of the first prune in production (not right at start, while
    /// the platform is busy coming up).
    pub const FIRST_AFTER: Duration = Duration::from_secs(60);

    /// The production settings from `[security]`.
    pub fn from_config(config: &agents_core::config::SecurityConfig) -> Self {
        Self {
            first_after: Self::FIRST_AFTER,
            interval: Self::INTERVAL,
            retention: config.audit_retention(),
        }
    }
}

/// Deletes security events older than the retention, and expired console
/// 2FA challenges and lapsed 2FA setups: first after
/// `settings.first_after`, then every `settings.interval`, until `stop`
/// resolves. Failures are logged and retried at the next tick.
pub async fn run_audit_prune(
    store: agents_store::Store,
    clock: Arc<dyn agents_scheduler::Clock>,
    settings: AuditPruneSettings,
    stop: impl Future<Output = ()>,
) {
    let start = tokio::time::Instant::now() + settings.first_after;
    let mut ticks = tokio::time::interval_at(start, settings.interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut stop = std::pin::pin!(stop);
    let retention = chrono::Duration::from_std(settings.retention).unwrap_or(chrono::Duration::MAX);
    loop {
        tokio::select! {
            biased;
            () = &mut stop => return,
            _ = ticks.tick() => {}
        }
        // Expired console 2FA sign-in challenges and lapsed setups
        // (console-totp-2fa D1): unusable already, deleted here.
        match store.mfa().purge(clock.now()).await {
            Ok(0) => {}
            Ok(n) => tracing::debug!(count = n, "deleted expired 2FA challenges and setups"),
            Err(e) => tracing::warn!(error = %e, "2FA purge failed; retrying at the next tick"),
        }
        let Some(before) = clock.now().checked_sub_signed(retention) else {
            continue;
        };
        match store.security_events().prune(before).await {
            Ok(0) => tracing::debug!("security event prune: nothing to delete"),
            Ok(n) => tracing::info!(count = n, "deleted security events past the retention"),
            Err(e) => {
                tracing::warn!(error = %e, "security event prune failed; retrying at the next tick")
            }
        }
    }
}

/// Timing and retention of the run trace prune (run-cost-trace D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TracePruneSettings {
    /// Delay before the first prune after start.
    pub first_after: Duration,
    /// Time between two prunes.
    pub interval: Duration,
    /// Date directories more than this many days before today (UTC) are
    /// deleted (`[trace] retention_days`).
    pub retention_days: u32,
}

impl TracePruneSettings {
    /// The production settings from `[trace]`: the same timing as the
    /// security event prune.
    pub fn from_config(config: &agents_core::config::TraceConfig) -> Self {
        Self {
            first_after: AuditPruneSettings::FIRST_AFTER,
            interval: AuditPruneSettings::INTERVAL,
            retention_days: config.retention_days,
        }
    }
}

/// Deletes run trace date directories past the retention under
/// `<data_dir>/runs/` ([`prune_trace_dirs`]): first after
/// `settings.first_after`, then every `settings.interval`, until `stop`
/// resolves. Run records and usage are never touched. Failures are logged
/// and retried at the next tick.
pub async fn run_trace_prune(
    data_dir: PathBuf,
    clock: Arc<dyn agents_scheduler::Clock>,
    settings: TracePruneSettings,
    stop: impl Future<Output = ()>,
) {
    let start = tokio::time::Instant::now() + settings.first_after;
    let mut ticks = tokio::time::interval_at(start, settings.interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut stop = std::pin::pin!(stop);
    let root = data_dir.join(agents_agent_loop::trace::TRACE_DIR);
    loop {
        tokio::select! {
            biased;
            () = &mut stop => return,
            _ = ticks.tick() => {}
        }
        let Some(before) = clock
            .now()
            .date_naive()
            .checked_sub_days(chrono::Days::new(u64::from(settings.retention_days)))
        else {
            continue;
        };
        let dir = root.clone();
        match tokio::task::spawn_blocking(move || prune_trace_dirs(&dir, before)).await {
            Ok(Ok(0)) => tracing::debug!("run trace prune: nothing to delete"),
            Ok(Ok(n)) => tracing::info!(days = n, "deleted run traces past the retention"),
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "run trace prune failed; retrying at the next tick")
            }
            Err(e) => {
                tracing::warn!(error = %e, "run trace prune failed; retrying at the next tick")
            }
        }
    }
}

/// Deletes every date directory `<root>/<tenant>/<agent>/<YYYY-MM-DD>`
/// dated before `before` (by its name, not file times), then the agent
/// and tenant directories that became empty; `root` itself stays. Entries
/// that are not real directories (symlinks included) and names that are
/// not dates are left alone. Returns how many date directories were
/// deleted. A missing `root` is nothing to do.
pub fn prune_trace_dirs(root: &Path, before: NaiveDate) -> io::Result<usize> {
    let mut deleted = 0;
    for tenant in real_dirs(root)? {
        for agent in real_dirs(&tenant)? {
            for day in real_dirs(&agent)? {
                let expired = day
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| NaiveDate::parse_from_str(n, "%Y-%m-%d").ok())
                    .is_some_and(|date| date < before);
                if !expired {
                    continue;
                }
                match std::fs::remove_dir_all(&day) {
                    Ok(()) => deleted += 1,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        tracing::warn!(dir = %day.display(), error = %e, "cannot delete a run trace directory");
                    }
                }
            }
            remove_if_empty(&agent);
        }
        remove_if_empty(&tenant);
    }
    Ok(deleted)
}

/// The real (not symlinked) subdirectories of `dir`; none when `dir` does
/// not exist.
fn real_dirs(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

/// Removes `dir` when it is empty (a run may have just created something
/// in it: then it stays).
fn remove_if_empty(dir: &Path) {
    let empty = std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none());
    if empty && let Err(e) = std::fs::remove_dir(dir) {
        tracing::debug!(dir = %dir.display(), error = %e, "cannot remove an empty run trace directory");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_scheduler::ManualClock;
    use agents_store::{NewSecurityEvent, SecurityEventFilter, SecurityEventKind, Store};
    use chrono::{TimeZone, Utc};

    #[tokio::test]
    async fn prune_deletes_events_past_the_retention_and_keeps_recent_ones() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let now = Utc.with_ymd_and_hms(2026, 11, 7, 12, 0, 0).unwrap();
        let events = store.security_events();
        for (days, subject) in [(181, "old"), (179, "recent"), (0, "today")] {
            events
                .record(
                    &NewSecurityEvent::new(SecurityEventKind::Logout).subject(subject),
                    now - chrono::Duration::days(days),
                )
                .await
                .unwrap();
        }
        // An expired 2FA sign-in challenge and a live one.
        let person = agents_store::PersonId::from_stored("p_x");
        let kind = agents_store::IdentityKind::Discord;
        let mfa = store.mfa();
        // (Live first: creating a challenge deletes the expired ones.)
        mfa.create_challenge(b"live", &person, "c", kind, now)
            .await
            .unwrap();
        mfa.create_challenge(
            b"old",
            &person,
            "c",
            kind,
            now - chrono::Duration::minutes(6),
        )
        .await
        .unwrap();
        assert!(mfa.challenge(b"old").await.unwrap().is_some());
        let clock = Arc::new(ManualClock::new(now));
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run_audit_prune(
            store.clone(),
            clock,
            AuditPruneSettings {
                first_after: Duration::from_millis(1),
                interval: Duration::from_secs(3600),
                retention: Duration::from_secs(180 * 86_400),
            },
            async move {
                let _ = stop_rx.wait_for(|s| *s).await;
            },
        ));
        let mut left = Vec::new();
        for _ in 0..500 {
            left = events
                .query(&SecurityEventFilter::default())
                .await
                .unwrap()
                .into_iter()
                .filter_map(|e| e.subject)
                .collect::<Vec<_>>();
            if left.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(left, vec!["today".to_owned(), "recent".to_owned()]);
        assert!(mfa.challenge(b"old").await.unwrap().is_none());
        assert!(mfa.challenge(b"live").await.unwrap().is_some());
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the prune task stops on shutdown")
            .unwrap();
    }

    /// run-cost-trace 4.4: only date directories past the retention go,
    /// with the agent and tenant directories they leave empty; the `runs`
    /// rows stay.
    #[tokio::test]
    async fn trace_prune_deletes_expired_days_and_empty_parents_only() {
        use agents_core::{AgentKey, RunId, TenantId};
        use agents_store::{NewRun, TriggerKind};

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_path_buf();
        let store = Store::open(data.join("agents.db")).await.unwrap();
        let now = Utc.with_ymd_and_hms(2026, 11, 19, 12, 0, 0).unwrap();
        let root = data.join("runs");
        let day = |days: i64| {
            (now - chrono::Duration::days(days))
                .format("%Y-%m-%d")
                .to_string()
        };
        let tenant = TenantId::random();
        let old_only = AgentKey::random();
        let mixed = AgentKey::random();
        let gone_tenant = TenantId::random();
        let gone_agent = AgentKey::random();
        let file = |t: TenantId, a: AgentKey, d: &str| -> std::path::PathBuf {
            let p = root
                .join(t.to_string())
                .join(a.to_string())
                .join(d)
                .join("run.jsonl");
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "{}\n").unwrap();
            p
        };
        let old_a = file(tenant, old_only, &day(91));
        let old_b = file(tenant, mixed, &day(120));
        let edge = file(tenant, mixed, &day(90));
        let fresh = file(tenant, mixed, &day(0));
        let old_c = file(gone_tenant, gone_agent, &day(200));
        // Not a date: left alone.
        let odd = root
            .join(tenant.to_string())
            .join(mixed.to_string())
            .join("notes");
        std::fs::create_dir_all(&odd).unwrap();

        let run_id = RunId::new();
        store
            .tenant(tenant)
            .start_agent_run(&NewRun {
                run_id,
                agent_key: old_only,
                conversation_id: None,
                channel_kind: None,
                trigger: TriggerKind::Message,
                schedule_id: None,
                trace_path: Some(old_a.strip_prefix(&data).unwrap().display().to_string()),
            })
            .await
            .unwrap();

        let clock = Arc::new(ManualClock::new(now));
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run_trace_prune(
            data.clone(),
            clock,
            TracePruneSettings {
                first_after: Duration::from_millis(1),
                interval: Duration::from_secs(3600),
                retention_days: 90,
            },
            async move {
                let _ = stop_rx.wait_for(|s| *s).await;
            },
        ));
        for _ in 0..500 {
            if !old_c.exists() && !old_a.exists() && !old_b.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the prune task stops on shutdown")
            .unwrap();

        assert!(!old_a.exists() && !old_b.exists() && !old_c.exists());
        assert!(edge.exists(), "exactly the retention is kept");
        assert!(fresh.exists());
        assert!(odd.is_dir());
        // Emptied parents are removed, the root stays.
        assert!(
            !root
                .join(tenant.to_string())
                .join(old_only.to_string())
                .exists()
        );
        assert!(!root.join(gone_tenant.to_string()).exists());
        assert!(
            root.join(tenant.to_string())
                .join(mixed.to_string())
                .is_dir()
        );
        assert!(root.is_dir());
        // The run record is untouched.
        let record = store
            .operator()
            .get_run(&run_id.to_string())
            .await
            .unwrap()
            .expect("run records outlive their trace");
        assert!(record.trace_path.is_some());
    }

    #[test]
    fn trace_prune_without_a_runs_dir_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let before = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        assert_eq!(
            prune_trace_dirs(&dir.path().join("runs"), before).unwrap(),
            0
        );
    }

    #[test]
    fn trace_prune_settings_come_from_the_config() {
        let s = TracePruneSettings::from_config(&agents_core::config::TraceConfig {
            enabled: true,
            retention_days: 30,
        });
        assert_eq!(s.interval, Duration::from_secs(21_600));
        assert_eq!(s.first_after, Duration::from_secs(60));
        assert_eq!(s.retention_days, 30);
    }

    #[test]
    fn production_settings_prune_every_six_hours() {
        let s = AuditPruneSettings::from_config(&agents_core::config::SecurityConfig {
            audit_retention_days: 30,
        });
        assert_eq!(s.interval, Duration::from_secs(21_600));
        assert_eq!(s.retention, Duration::from_secs(30 * 86_400));
    }
}
