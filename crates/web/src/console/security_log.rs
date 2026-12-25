//! Security log page (security-hardening D7): `GET /console/w/{ws}/security`
//! lists the newest events of this workspace for its owners. Admins get the
//! owner-only refusal (403) without any event. Only rows whose tenant is
//! this workspace are read ([`agents_store::SecurityEventStore::list_for_tenant`]),
//! so tenant-less rows (failed sign-ins, IP rate limits) never show here.

use agents_store::{
    GithubRefusal, GoogleService, MemberRoleName, SecurityEvent, SecurityEventKind, StoreError,
};
use askama::Template;
use axum::http::StatusCode;
use axum::response::Response;

use super::view::{FormErrors, Shell, render};
use super::workspace::Ws;
use super::{Message, Tr};

/// Events shown (no paging, D7).
pub const SHOWN_EVENTS: u32 = 200;

pub struct EventRow {
    /// UTC, `YYYY-MM-DD HH:MM:SS`.
    pub at: String,
    /// ISO 8601 for the `<time>` element.
    pub at_iso: String,
    pub kind: String,
    /// Display name of the actor, or the user id when unknown.
    pub actor: Option<String>,
    /// The actor's user id when `actor` is a resolved name.
    pub actor_id: Option<String>,
    pub subject: Option<String>,
    /// Translated detail (Google service, new role).
    pub detail: Option<String>,
    pub ip: Option<String>,
}

#[derive(Template)]
#[template(path = "console/security.html")]
pub struct SecurityPage {
    pub shell: Shell,
    pub owner: bool,
    pub rows: Vec<EventRow>,
    pub errors: FormErrors,
}

/// Message id of an event kind's label.
pub fn kind_key(kind: SecurityEventKind) -> &'static str {
    use SecurityEventKind as K;
    match kind {
        K::LoginSucceeded => "security-kind-login-succeeded",
        K::LoginFailed => "security-kind-login-failed",
        K::Logout => "security-kind-logout",
        K::BotRegistered => "security-kind-bot-registered",
        K::BotRemoved => "security-kind-bot-removed",
        K::MemberAdded => "security-kind-member-added",
        K::MemberRemoved => "security-kind-member-removed",
        K::MemberRoleChanged => "security-kind-member-role-changed",
        K::GuildAdded => "security-kind-guild-added",
        K::GuildRemoved => "security-kind-guild-removed",
        K::AdminRoleAdded => "security-kind-admin-role-added",
        K::AdminRoleRemoved => "security-kind-admin-role-removed",
        K::GoogleConnected => "security-kind-google-connected",
        K::GoogleDisconnected => "security-kind-google-disconnected",
        K::InviteLocked => "security-kind-invite-locked",
        K::RateLimited => "security-kind-rate-limited",
        K::SkillProposalApproved => "security-kind-skill-proposal-approved",
        K::SkillProposalRejected => "security-kind-skill-proposal-rejected",
        K::SkillCreated => "security-kind-skill-created",
        K::SkillUpdated => "security-kind-skill-updated",
        K::SkillDeleted => "security-kind-skill-deleted",
        K::SkillRestored => "security-kind-skill-restored",
        K::LineGroupSkillEditsChanged => "security-kind-line-group-skill-edits-changed",
        K::GoogleCalendarRemoved => "security-kind-google-calendar-removed",
        K::DriveLinkSharingDefaultChanged => "security-kind-drive-link-sharing-default-changed",
        K::DriveFileLinkShared => "security-kind-drive-file-link-shared",
        K::DriveFileLinkUnshared => "security-kind-drive-file-link-unshared",
        K::IdentityBound => "security-kind-identity-bound",
        K::IdentityBindRefused => "security-kind-identity-bind-refused",
        K::IdentityUnbound => "security-kind-identity-unbound",
        K::MfaEnabled => "security-kind-mfa-enabled",
        K::MfaDisabled => "security-kind-mfa-disabled",
        K::MfaChallengeIssued => "security-kind-mfa-challenge-issued",
        K::MfaFailed => "security-kind-mfa-failed",
        K::MfaLocked => "security-kind-mfa-locked",
        K::MfaRecoveryCodeUsed => "security-kind-mfa-recovery-code-used",
        K::MfaRecoveryCodesRegenerated => "security-kind-mfa-recovery-codes-regenerated",
        K::MfaReset => "security-kind-mfa-reset",
        K::OperatorGranted => "security-kind-operator-granted",
        K::OperatorRevoked => "security-kind-operator-revoked",
        K::InviteCreated => "security-kind-invite-created",
        K::QuotaTopup => "security-kind-quota-topup",
        K::TestSessionIssued => "security-kind-test-session-issued",
        K::TestSessionsRevoked => "security-kind-test-sessions-revoked",
        K::TestEnvironmentRemoved => "security-kind-test-environment-removed",
        K::GithubConnected => "security-kind-github-connected",
        K::GithubConnectRefused => "security-kind-github-connect-refused",
        K::GithubDisconnected => "security-kind-github-disconnected",
    }
}

/// The subject column: the stored subject, or the agent slug of Google
/// events (which have no subject).
fn subject(e: &SecurityEvent) -> Option<String> {
    e.subject.clone().or_else(|| e.detail.agent.clone())
}

fn detail(e: &SecurityEvent, tr: Tr) -> Option<String> {
    let d = &e.detail;
    let mut parts = Vec::new();
    if let Some(s) = d.google_service {
        parts.push(tr.t(match s {
            GoogleService::Drive => "security-service-drive",
            GoogleService::Calendar => "security-service-calendar",
        }));
    }
    if let Some(r) = d.role {
        parts.push(tr.t(match r {
            MemberRoleName::Owner => "members-role-owner",
            MemberRoleName::Admin => "members-role-admin",
        }));
    }
    if let Some(p) = &d.path {
        parts.push(p.clone());
    }
    // LINE group skill edit mode (line-group-skill-edit-mode).
    if let Some(m) = d.skill_edits {
        parts.push(tr.t(super::line::mode_key(m)));
    }
    // Skill events (skill-direct-apply D9): where the change was made.
    if let Some(via) = d.skill_via {
        parts.push(tr.t(super::skills::via_key(via)));
    }
    if let Some(c) = &d.channel_kind {
        parts.push(super::skills::channel_label(c));
    }
    // Sign-in and identity events (console-line-login): which identity.
    if let Some(k) = d.identity_kind {
        parts.push(super::account::identity_label(k).to_owned());
    }
    // GitHub events (github-connector): owner, installation, refusal.
    if let Some(o) = &d.github_owner {
        parts.push(format!("GitHub {o}"));
    }
    if let Some(i) = d.github_installation {
        parts.push(format!("installation {i}"));
    }
    if let Some(r) = d.github_refusal {
        parts.push(tr.t(match r {
            GithubRefusal::NotAccessible => "security-github-refusal-not-accessible",
            GithubRefusal::WrongApp => "security-github-refusal-wrong-app",
            GithubRefusal::UnsupportedAccount => "security-github-refusal-unsupported-account",
        }));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

async fn rows(ws: &Ws, tr: Tr) -> Result<Vec<EventRow>, StoreError> {
    let events = ws
        .app
        .store()
        .security_events()
        .list_for_tenant(ws.tenant.id, SHOWN_EVENTS)
        .await?;
    let mut ids: Vec<String> = events
        .iter()
        .filter_map(|e| e.actor_user_id.clone())
        .collect();
    ids.sort();
    ids.dedup();
    let users = ws.app.store().accounts().persons(&ids).await?;
    Ok(events
        .into_iter()
        .map(|e| {
            // A platform operator's top-up (console-operator-tools D6):
            // the owner sees that the platform did it, not who or from where.
            if e.kind == SecurityEventKind::QuotaTopup {
                return EventRow {
                    at: e.at.format("%Y-%m-%d %H:%M:%S").to_string(),
                    at_iso: e.at.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                    kind: tr.t(kind_key(e.kind)),
                    actor: Some(tr.t("security-actor-platform-operator")),
                    actor_id: None,
                    subject: None,
                    detail: None,
                    ip: None,
                };
            }
            let user = e.actor_user_id.as_ref().and_then(|id| users.get(id));
            EventRow {
                at: e.at.format("%Y-%m-%d %H:%M:%S").to_string(),
                at_iso: e.at.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                kind: tr.t(kind_key(e.kind)),
                actor: user
                    .map(|u| u.display_name.clone())
                    .or_else(|| e.actor_user_id.clone()),
                actor_id: user.and(e.actor_user_id.clone()),
                subject: subject(&e),
                detail: detail(&e, tr),
                ip: e.client_ip.map(|ip| ip.to_string()),
            }
        })
        .collect())
}

/// `GET /console/w/{ws}/security` (owner only).
pub(crate) async fn page(ws: Ws) -> Response {
    let tr = ws.tr();
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let shell = ws.shell("security", &st).await;
    if !ws.is_owner() {
        let mut errors = FormErrors::default();
        errors.add("security-h", Message::new("common-error-owner-only"));
        return render(
            StatusCode::FORBIDDEN,
            &SecurityPage {
                shell,
                owner: false,
                rows: Vec::new(),
                errors,
            },
        );
    }
    let rows = match rows(&ws, tr).await {
        Ok(r) => r,
        Err(e) => return ws.internal_error(&e).await,
    };
    render(
        StatusCode::OK,
        &SecurityPage {
            shell,
            owner: true,
            rows,
            errors: FormErrors::default(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_has_its_own_label() {
        let keys: std::collections::HashSet<_> =
            SecurityEventKind::ALL.into_iter().map(kind_key).collect();
        assert_eq!(keys.len(), SecurityEventKind::ALL.len());
        for k in SecurityEventKind::ALL {
            assert_eq!(
                kind_key(k),
                format!("security-kind-{}", k.as_str().replace('_', "-"))
            );
        }
    }
}
