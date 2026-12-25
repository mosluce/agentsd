//! `agentsd account show | reset-2fa` (console-totp-2fa D7): find a console
//! account by its Discord or LINE user id (or its account id), show its
//! sign-in methods and two-step verification state, and reset 2FA for a
//! person who lost both their authenticator and their recovery codes.
//!
//! `agentsd operator grant | revoke | list` (console-operator-tools D3):
//! the platform operator role, which needs 2FA and is revoked with a 2FA
//! reset.
//!
//! Works directly against the database like the rest of the operator CLI;
//! access to the host is the trust anchor. Never prints a secret or a
//! recovery code (the CLI has neither: it does not read the master key).

use std::fmt::Write as _;
use std::path::Path;

use agents_store::{
    EventDetail, GrantOutcome, IdentityKind, MfaStatus, NewSecurityEvent, Person, PersonId,
    RevokeReason, SecurityEventKind, Store,
};
use anyhow::bail;
use chrono::{DateTime, Utc};

use crate::admin::open_existing;

/// The actor of security events written by the operator CLI.
pub const CLI_ACTOR: &str = "cli";

/// How the operator names an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountRef {
    Discord(String),
    Line(String),
    Account(String),
}

impl std::fmt::Display for AccountRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Discord(id) => write!(f, "Discord user id {id}"),
            Self::Line(id) => write!(f, "LINE user id {id}"),
            Self::Account(id) => write!(f, "account id {id}"),
        }
    }
}

async fn find(store: &Store, who: &AccountRef) -> anyhow::Result<Person> {
    let accounts = store.accounts();
    let id = match who {
        AccountRef::Discord(ext) => {
            accounts
                .person_by_identity(IdentityKind::Discord, ext.trim())
                .await?
        }
        AccountRef::Line(ext) => {
            accounts
                .person_by_identity(IdentityKind::Line, ext.trim())
                .await?
        }
        AccountRef::Account(id) => Some(PersonId::from_stored(id.trim())),
    };
    let person = match id {
        Some(id) => accounts.person(&id).await?,
        None => None,
    };
    match person {
        Some(p) => Ok(p),
        None => bail!("no account with {who}"),
    }
}

fn when(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M UTC").to_string()
}

fn describe(status: &MfaStatus) -> String {
    match status {
        MfaStatus::Off => "off".to_owned(),
        MfaStatus::Pending { since } => format!("being set up (started {})", when(*since)),
        MfaStatus::On {
            enabled_at,
            recovery_codes_left,
        } => format!(
            "on since {}, {recovery_codes_left} recovery codes left",
            when(*enabled_at)
        ),
    }
}

/// `agentsd account show (--discord | --line | --account)`.
pub async fn account_show(
    config: &Path,
    who: &AccountRef,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let store = open_existing(config).await?;
    let person = find(&store, who).await?;
    let identities = store.accounts().identities_of(&person.id).await?;
    let status = store.mfa().status(&person.id, now).await?;
    let mut out = String::new();
    writeln!(out, "account:    {}", person.id)?;
    writeln!(out, "name:       {}", person.display_name)?;
    for i in &identities {
        writeln!(
            out,
            "{:<11} {} ({}, bound {})",
            format!("{}:", i.kind.as_str()),
            i.ext_id,
            i.display_name,
            when(i.bound_at)
        )?;
    }
    if identities.is_empty() {
        writeln!(out, "identities: none")?;
    }
    writeln!(out, "2fa:        {}", describe(&status))?;
    match store.operators().operator(&person.id).await? {
        Some(op) => writeln!(out, "operator:   yes (since {})", when(op.granted_at))?,
        None => writeln!(out, "operator:   no")?,
    }
    Ok(out)
}

/// `agentsd account reset-2fa (--discord | --line | --account) [--yes]`:
/// without `--yes` only shows what would be reset.
pub async fn account_reset_2fa(
    config: &Path,
    who: &AccountRef,
    yes: bool,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let store = open_existing(config).await?;
    let person = find(&store, who).await?;
    let status = store.mfa().status(&person.id, now).await?;
    let label = format!("account {} ({})", person.id, person.display_name);
    if status == MfaStatus::Off {
        return Ok(format!(
            "{label} has no two-step verification; nothing to reset\n"
        ));
    }
    if !yes {
        let operator = if store.operators().is_operator(&person.id).await? {
            "This account is a platform operator: the reset also revokes the operator role.\n"
        } else {
            ""
        };
        return Ok(format!(
            "{label}\n2fa: {}\n{operator}\
             dry run, nothing changed. Run again with --yes to remove this account's \
             two-step verification and end all of its console sessions.\n",
            describe(&status)
        ));
    }
    let report = store.mfa().reset(&person.id).await?;
    let events = store.security_events();
    events
        .record(
            &NewSecurityEvent::new(SecurityEventKind::MfaReset)
                .actor(CLI_ACTOR)
                .subject(person.id.as_str()),
            now,
        )
        .await?;
    let mut out = format!(
        "two-step verification of {label} reset; {} console sessions ended.\n\
         They can sign in with Discord or LINE alone and turn it on again on the account page.\n",
        report.sessions
    );
    if report.was_operator {
        events
            .record(
                &NewSecurityEvent::new(SecurityEventKind::OperatorRevoked)
                    .actor(CLI_ACTOR)
                    .subject(person.id.as_str())
                    .detail(EventDetail {
                        revoke_reason: Some(RevokeReason::MfaReset),
                        ..EventDetail::default()
                    }),
                now,
            )
            .await?;
        out.push_str(
            "The platform operator role was revoked with it. After they turn two-step \
             verification on again, grant it again with `agentsd operator grant`.\n",
        );
    }
    Ok(out)
}

/// `agentsd operator grant (--discord | --line | --account)`.
pub async fn operator_grant(
    config: &Path,
    who: &AccountRef,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let store = open_existing(config).await?;
    let person = find(&store, who).await?;
    let label = format!("account {} ({})", person.id, person.display_name);
    // staging-e2e-session D5: test accounts are never operators.
    if person.id.is_test() {
        bail!("{label} is a test account; test accounts cannot be platform operators");
    }
    match store.operators().grant(&person.id, now).await? {
        GrantOutcome::MfaRequired => bail!(
            "{label} has no two-step verification; they must turn it on on the console \
             account page before they can be an operator"
        ),
        GrantOutcome::AlreadyOperator => Ok(format!("{label} is already a platform operator\n")),
        GrantOutcome::Granted => {
            store
                .security_events()
                .record(
                    &NewSecurityEvent::new(SecurityEventKind::OperatorGranted)
                        .actor(CLI_ACTOR)
                        .subject(person.id.as_str()),
                    now,
                )
                .await?;
            Ok(format!(
                "{label} is now a platform operator; the console's account menu shows the \
                 operator area.\n"
            ))
        }
    }
}

/// `agentsd operator revoke (--discord | --line | --account)`.
pub async fn operator_revoke(
    config: &Path,
    who: &AccountRef,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let store = open_existing(config).await?;
    let person = find(&store, who).await?;
    let label = format!("account {} ({})", person.id, person.display_name);
    if !store.operators().revoke(&person.id).await? {
        return Ok(format!("{label} is not a platform operator\n"));
    }
    store
        .security_events()
        .record(
            &NewSecurityEvent::new(SecurityEventKind::OperatorRevoked)
                .actor(CLI_ACTOR)
                .subject(person.id.as_str()),
            now,
        )
        .await?;
    Ok(format!(
        "{label} is no longer a platform operator; the operator area is closed to them from \
         their next request.\n"
    ))
}

/// `agentsd operator list`.
pub async fn operator_list(config: &Path) -> anyhow::Result<String> {
    let store = open_existing(config).await?;
    let operators = store.operators().list().await?;
    if operators.is_empty() {
        return Ok("no platform operators\n".to_owned());
    }
    let mut out = String::new();
    for op in operators {
        let name = store
            .accounts()
            .person(&op.person_id)
            .await?
            .map_or_else(|| "-".to_owned(), |p| p.display_name);
        let ids: Vec<String> = store
            .accounts()
            .identities_of(&op.person_id)
            .await?
            .into_iter()
            .map(|i| format!("{}:{}", i.kind.as_str(), i.ext_id))
            .collect();
        writeln!(
            out,
            "{}  {}  since {}  {}",
            op.person_id,
            name,
            when(op.granted_at),
            if ids.is_empty() {
                "-".to_owned()
            } else {
                ids.join(", ")
            }
        )?;
    }
    Ok(out)
}
