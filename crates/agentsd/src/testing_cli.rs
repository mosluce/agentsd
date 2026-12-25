//! `agentsd testing …` (staging-e2e-session D3): test accounts and
//! CLI-issued console sessions, for automated end-to-end checks of a
//! staging platform. Every subcommand refuses unless the configuration has
//! `[testing] cli_sessions = true`, before the database is opened.
//!
//! Output is `KEY=value` lines (shell-sourceable). Session cookies go to
//! stdout only — never to logs or the security log.

use std::path::Path;

use agents_core::TenantStatus;
use agents_core::config::{Config, MAX_TEST_SESSION_TTL_SECS};
use agents_core::{TenantId, TenantRole};
use agents_store::{NewSecurityEvent, PersonId, SecurityEventKind, Store};
use agents_web::console::security::{random_token, sha256};
use anyhow::{Context, bail};
use chrono::{DateTime, Utc};

use crate::account_cli::CLI_ACTOR;
use crate::admin::open_existing;

/// The test workspace's owner.
pub const TEST_OWNER: &str = "t_e2e_owner";
/// An admin of the test workspace.
pub const TEST_ADMIN: &str = "t_e2e_admin";
/// A test account that is a member of no workspace.
pub const TEST_OUTSIDER: &str = "t_e2e_outsider";
/// Name of the test workspace.
pub const TEST_WORKSPACE_NAME: &str = "E2E Testing";
/// Default monthly quota of the test workspace, in USD.
pub const DEFAULT_TEST_QUOTA_USD: f64 = 1.0;

const TEST_ACCOUNTS: [(&str, &str); 3] = [
    (TEST_OWNER, "E2E Owner"),
    (TEST_ADMIN, "E2E Admin"),
    (TEST_OUTSIDER, "E2E Outsider"),
];

/// The configuration, if `[testing] cli_sessions` is on.
fn enabled_config(config: &Path) -> anyhow::Result<Config> {
    let cfg = Config::load(config).with_context(|| format!("cannot load {}", config.display()))?;
    if !cfg.testing.cli_sessions {
        bail!(
            "test sessions are disabled: `agentsd testing` needs `[testing] cli_sessions = true` \
             in {} (staging only; never enable it in production)",
            config.display()
        );
    }
    Ok(cfg)
}

/// The workspaces the test owner owns that are not being deleted.
async fn test_workspaces(store: &Store) -> anyhow::Result<Vec<TenantId>> {
    Ok(store
        .operator()
        .tenants_of_user(TEST_OWNER)
        .await?
        .into_iter()
        .filter(|m| m.role == TenantRole::Owner && m.tenant.status != TenantStatus::Deleting)
        .map(|m| m.tenant.id)
        .collect())
}

/// `agentsd testing setup [--quota-usd N]`.
pub async fn setup(config: &Path, quota_usd: f64) -> anyhow::Result<String> {
    enabled_config(config)?;
    if !(quota_usd.is_finite() && quota_usd >= 0.0) {
        bail!("--quota-usd must be a non-negative number");
    }
    let store = open_existing(config).await?;
    let accounts = store.accounts();
    for (id, name) in TEST_ACCOUNTS {
        accounts
            .ensure_test_person(&PersonId::from_stored(id), name)
            .await?;
    }
    let tenant = match test_workspaces(&store).await?.first() {
        Some(id) => *id,
        None => {
            store
                .operator()
                .create_tenant(TEST_WORKSPACE_NAME, TEST_OWNER)
                .await?
                .id
        }
    };
    let ts = store.tenant(tenant);
    if ts.member(TEST_ADMIN).await?.is_none() {
        ts.add_member(TEST_ADMIN, TenantRole::Admin).await?;
    }
    // Micro-USD, rounded down.
    let micros = (quota_usd * 1_000_000.0) as u64;
    if !store
        .operator()
        .set_monthly_quota(tenant, Some(micros))
        .await?
    {
        bail!("the test workspace {tenant} has no billing account");
    }
    Ok(format!("E2E_WORKSPACE={tenant}\n"))
}

/// The environment variable name of a test account's cookie:
/// `t_e2e_owner` → `E2E_COOKIE_OWNER`.
pub fn cookie_var(person: &str) -> String {
    let tail = person
        .strip_prefix("t_e2e_")
        .or_else(|| person.strip_prefix("t_"))
        .unwrap_or(person);
    format!("E2E_COOKIE_{}", tail.to_ascii_uppercase().replace('-', "_"))
}

/// `agentsd testing session --as <test account> [--ttl-secs N]`.
pub async fn session(
    config: &Path,
    who: &str,
    ttl_secs: Option<u64>,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let cfg = enabled_config(config)?;
    let person = PersonId::from_stored(who);
    if !person.is_test() {
        bail!("`{who}` is not a test account: sessions can only be issued for `t_…` accounts");
    }
    let ttl = ttl_secs.unwrap_or(cfg.testing.session_ttl_secs);
    if !(1..=MAX_TEST_SESSION_TTL_SECS).contains(&ttl) {
        bail!("--ttl-secs must be between 1 and {MAX_TEST_SESSION_TTL_SECS}");
    }
    let store = open_existing(config).await?;
    if store.accounts().person(&person).await?.is_none() {
        bail!("no test account `{who}`; run `agentsd testing setup` first");
    }
    let value = random_token();
    let csrf = random_token();
    let ttl = chrono::Duration::seconds(i64::try_from(ttl)?);
    store
        .console()
        .create_session(&sha256(value.as_bytes()), who, &csrf, now, now + ttl)
        .await?;
    store.accounts().record_test_sign_in(&person, now).await?;
    store
        .security_events()
        .record(
            &NewSecurityEvent::new(SecurityEventKind::TestSessionIssued)
                .actor(CLI_ACTOR)
                .subject(who),
            now,
        )
        .await?;
    let mut out = format!("{}={value}\n", cookie_var(who));
    if let Some(ws) = test_workspaces(&store).await?.first() {
        out.push_str(&format!("E2E_WORKSPACE={ws}\n"));
    }
    Ok(out)
}

async fn revoke_sessions(store: &Store, now: DateTime<Utc>) -> anyhow::Result<u64> {
    let n = store.console().delete_test_sessions().await?;
    store
        .security_events()
        .record(
            &NewSecurityEvent::new(SecurityEventKind::TestSessionsRevoked).actor(CLI_ACTOR),
            now,
        )
        .await?;
    Ok(n)
}

/// `agentsd testing revoke`.
pub async fn revoke(config: &Path, now: DateTime<Utc>) -> anyhow::Result<String> {
    enabled_config(config)?;
    let store = open_existing(config).await?;
    let n = revoke_sessions(&store, now).await?;
    Ok(format!("revoked {n} test session(s)\n"))
}

/// `agentsd testing teardown`: deletes the test workspace and ends every
/// test session. Test accounts stay (they own nothing any more).
pub async fn teardown(config: &Path, now: DateTime<Utc>) -> anyhow::Result<String> {
    let cfg = enabled_config(config)?;
    let store = open_existing(config).await?;
    let mut out = String::new();
    for tenant in test_workspaces(&store).await? {
        store.operator().mark_deleting(tenant).await?;
        store.tenant(tenant).delete_tenant().await?;
        let dir = agents_tenancy::tenant_dir(&cfg.data_dir, tenant);
        if let Err(e) = std::fs::remove_dir_all(&dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            out.push_str(&format!("warning: cannot remove {}: {e}\n", dir.display()));
        }
        out.push_str(&format!("deleted test workspace {tenant}\n"));
    }
    store
        .security_events()
        .record(
            &NewSecurityEvent::new(SecurityEventKind::TestEnvironmentRemoved).actor(CLI_ACTOR),
            now,
        )
        .await?;
    let n = revoke_sessions(&store, now).await?;
    out.push_str(&format!("revoked {n} test session(s)\n"));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_variables() {
        assert_eq!(cookie_var(TEST_OWNER), "E2E_COOKIE_OWNER");
        assert_eq!(cookie_var(TEST_ADMIN), "E2E_COOKIE_ADMIN");
        assert_eq!(cookie_var(TEST_OUTSIDER), "E2E_COOKIE_OUTSIDER");
        assert_eq!(cookie_var("t_other"), "E2E_COOKIE_OTHER");
    }
}
