//! Security event log (security-hardening D6): one row per security-relevant
//! action — sign-ins, bot token and member changes, Google connections,
//! rate-limit hits — for later investigation.
//!
//! # What may be stored
//!
//! Rows hold identifiers only: Discord user / guild / role / application
//! ids, agent slugs, client IPs and fixed-vocabulary reasons. They MUST NOT
//! hold secrets (bot tokens, OAuth codes or tokens, API keys, session or
//! CSRF tokens, cookies, TOTP secrets, entered 2FA or recovery codes) or
//! content (agent instructions, messages). The API
//! is typed so callers cannot pass free text: [`EventDetail`] only has
//! closed enums and identifier fields.
//!
//! # Access
//!
//! * [`SecurityEventStore::list_for_tenant`] is what the console shows a
//!   tenant owner: only rows whose `tenant_id` is that tenant.
//! * [`SecurityEventStore::query`] is the operator CLI's cross-tenant view,
//!   including rows without a tenant (failed sign-ins, rate limits).
//! * Deleting a tenant deletes its rows ([`crate::TenantStore::delete_tenant`]).
//!
//! # Writing
//!
//! Callers do not await writes on the request path: [`SecurityLog::record`]
//! spawns the insert with a timeout and only logs a warning if it fails, so
//! a broken log never blocks the action being logged.

use std::net::IpAddr;
use std::time::Duration;

use agents_core::TenantId;
use chrono::{DateTime, Utc};
use sqlx::sqlite::SqlitePool;

use crate::SkillEditMode;
use crate::skill_revisions::{SkillChangeActor, SkillChangeVia};
use crate::{Result, Store, ts};

/// Kind of a security event. Stored as its [`SecurityEventKind::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecurityEventKind {
    LoginSucceeded,
    LoginFailed,
    Logout,
    BotRegistered,
    BotRemoved,
    MemberAdded,
    MemberRemoved,
    MemberRoleChanged,
    GuildAdded,
    GuildRemoved,
    AdminRoleAdded,
    AdminRoleRemoved,
    GoogleConnected,
    GoogleDisconnected,
    InviteLocked,
    RateLimited,
    /// An owner approved a skill proposal (agent-skills). No longer
    /// written since skill-direct-apply; kept so older rows still read.
    SkillProposalApproved,
    /// An owner rejected a skill proposal. No longer written; kept so
    /// older rows still read.
    SkillProposalRejected,
    /// A member added a skill, in the console or through chat (see
    /// [`EventDetail::skill_via`]).
    SkillCreated,
    /// A member changed a skill, in the console or through chat.
    SkillUpdated,
    /// A member deleted a skill, in the console or through chat.
    SkillDeleted,
    /// A member restored a skill to an earlier revision, in the console or
    /// through chat (skill-direct-apply D9).
    SkillRestored,
    /// An owner or admin changed a LINE group's skill edit mode
    /// (line-group-skill-edit-mode D7); subject is the group name, detail
    /// the new mode.
    LineGroupSkillEditsChanged,
    /// A member removed a calendar from an agent in the console
    /// (gcal-multi-calendar D7): the agent loses access to it, the calendar
    /// stays in Google.
    GoogleCalendarRemoved,
    /// An owner or admin changed an agent's Drive link-sharing default in
    /// the console (gdrive-share-link D6); subject is the agent slug,
    /// detail the new value.
    DriveLinkSharingDefaultChanged,
    /// A chat actor made an agent-created Drive file viewable by link;
    /// subject is the Drive file id.
    DriveFileLinkShared,
    /// A chat actor withdrew link sharing from an agent-created Drive file;
    /// subject is the Drive file id.
    DriveFileLinkUnshared,
    /// A person bound a Discord or LINE identity on the account page
    /// (console-line-login); detail carries the identity kind.
    IdentityBound,
    /// Binding was refused because the identity belongs to another person;
    /// records nothing about that person.
    IdentityBindRefused,
    /// A person removed one of their identities.
    IdentityUnbound,
    /// A person turned console 2FA on (console-totp-2fa D8). No tenant.
    MfaEnabled,
    /// A person turned console 2FA off.
    MfaDisabled,
    /// A person with 2FA completed OAuth and was sent to the second step
    /// (no `login_succeeded` until it passes); detail carries the identity
    /// kind.
    MfaChallengeIssued,
    /// A wrong code at the second step or on the account page; detail
    /// carries the identity kind at the second step.
    MfaFailed,
    /// Consecutive failures locked the person's 2FA.
    MfaLocked,
    /// A recovery code passed the second step.
    MfaRecoveryCodeUsed,
    /// A person replaced their recovery codes.
    MfaRecoveryCodesRegenerated,
    /// The operator reset a person's 2FA with the CLI; actor `cli`, subject
    /// the person, no client IP.
    MfaReset,
    /// The CLI granted a person the platform operator role
    /// (console-operator-tools D6); actor `cli`, subject the person.
    OperatorGranted,
    /// The operator role was revoked (CLI, or with a 2FA reset: detail
    /// `revoke_reason`); actor `cli`, subject the person.
    OperatorRevoked,
    /// An invite was created (console operator area or CLI); subject the
    /// invite's row id, never the code.
    InviteCreated,
    /// An operator added a top-up in the console; tenant set, subject the
    /// ledger entry id. No amount or note.
    QuotaTopup,
    /// `agentsd testing session` issued a console session for a test
    /// account (staging-e2e-session D6); actor `cli`, subject the test
    /// account. Never the cookie.
    TestSessionIssued,
    /// `agentsd testing revoke` (or `teardown`) ended every test session;
    /// actor `cli`.
    TestSessionsRevoked,
    /// `agentsd testing teardown` deleted the test workspace; actor `cli`.
    TestEnvironmentRemoved,
    /// A member connected GitHub for an agent (github-connector).
    GithubConnected,
    /// A GitHub connection was refused (installation ownership check).
    GithubConnectRefused,
    /// A member disconnected GitHub from an agent.
    GithubDisconnected,
}

impl SecurityEventKind {
    pub const ALL: [Self; 48] = [
        Self::LoginSucceeded,
        Self::LoginFailed,
        Self::Logout,
        Self::BotRegistered,
        Self::BotRemoved,
        Self::MemberAdded,
        Self::MemberRemoved,
        Self::MemberRoleChanged,
        Self::GuildAdded,
        Self::GuildRemoved,
        Self::AdminRoleAdded,
        Self::AdminRoleRemoved,
        Self::GoogleConnected,
        Self::GoogleDisconnected,
        Self::InviteLocked,
        Self::RateLimited,
        Self::SkillProposalApproved,
        Self::SkillProposalRejected,
        Self::SkillCreated,
        Self::SkillUpdated,
        Self::SkillDeleted,
        Self::SkillRestored,
        Self::LineGroupSkillEditsChanged,
        Self::GoogleCalendarRemoved,
        Self::DriveLinkSharingDefaultChanged,
        Self::DriveFileLinkShared,
        Self::DriveFileLinkUnshared,
        Self::IdentityBound,
        Self::IdentityBindRefused,
        Self::IdentityUnbound,
        Self::MfaEnabled,
        Self::MfaDisabled,
        Self::MfaChallengeIssued,
        Self::MfaFailed,
        Self::MfaLocked,
        Self::MfaRecoveryCodeUsed,
        Self::MfaRecoveryCodesRegenerated,
        Self::MfaReset,
        Self::OperatorGranted,
        Self::OperatorRevoked,
        Self::InviteCreated,
        Self::QuotaTopup,
        Self::TestSessionIssued,
        Self::TestSessionsRevoked,
        Self::TestEnvironmentRemoved,
        Self::GithubConnected,
        Self::GithubConnectRefused,
        Self::GithubDisconnected,
    ];

    /// snake_case name, e.g. `login_failed`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LoginSucceeded => "login_succeeded",
            Self::LoginFailed => "login_failed",
            Self::Logout => "logout",
            Self::BotRegistered => "bot_registered",
            Self::BotRemoved => "bot_removed",
            Self::MemberAdded => "member_added",
            Self::MemberRemoved => "member_removed",
            Self::MemberRoleChanged => "member_role_changed",
            Self::GuildAdded => "guild_added",
            Self::GuildRemoved => "guild_removed",
            Self::AdminRoleAdded => "admin_role_added",
            Self::AdminRoleRemoved => "admin_role_removed",
            Self::GoogleConnected => "google_connected",
            Self::GoogleDisconnected => "google_disconnected",
            Self::InviteLocked => "invite_locked",
            Self::RateLimited => "rate_limited",
            Self::SkillProposalApproved => "skill_proposal_approved",
            Self::SkillProposalRejected => "skill_proposal_rejected",
            Self::SkillCreated => "skill_created",
            Self::SkillUpdated => "skill_updated",
            Self::SkillDeleted => "skill_deleted",
            Self::SkillRestored => "skill_restored",
            Self::LineGroupSkillEditsChanged => "line_group_skill_edits_changed",
            Self::GoogleCalendarRemoved => "google_calendar_removed",
            Self::DriveLinkSharingDefaultChanged => "drive_link_sharing_default_changed",
            Self::DriveFileLinkShared => "drive_file_link_shared",
            Self::DriveFileLinkUnshared => "drive_file_link_unshared",
            Self::IdentityBound => "identity_bound",
            Self::IdentityBindRefused => "identity_bind_refused",
            Self::IdentityUnbound => "identity_unbound",
            Self::MfaEnabled => "mfa_enabled",
            Self::MfaDisabled => "mfa_disabled",
            Self::MfaChallengeIssued => "mfa_challenge_issued",
            Self::MfaFailed => "mfa_failed",
            Self::MfaLocked => "mfa_locked",
            Self::MfaRecoveryCodeUsed => "mfa_recovery_code_used",
            Self::MfaRecoveryCodesRegenerated => "mfa_recovery_codes_regenerated",
            Self::MfaReset => "mfa_reset",
            Self::OperatorGranted => "operator_granted",
            Self::OperatorRevoked => "operator_revoked",
            Self::InviteCreated => "invite_created",
            Self::QuotaTopup => "quota_topup",
            Self::TestSessionIssued => "test_session_issued",
            Self::TestSessionsRevoked => "test_sessions_revoked",
            Self::TestEnvironmentRemoved => "test_environment_removed",
            Self::GithubConnected => "github_connected",
            Self::GithubConnectRefused => "github_connect_refused",
            Self::GithubDisconnected => "github_disconnected",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// Why a console sign-in failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginFailure {
    /// The OAuth `state` is unknown or already used.
    StateInvalid,
    /// The state belongs to another browser.
    OtherBrowser,
    /// The state expired.
    Expired,
    /// The provider returned an error or the code exchange / user lookup
    /// failed.
    OAuthError,
    /// The LINE ID token did not verify (signature, audience, expiry or
    /// nonce).
    IdTokenInvalid,
}

impl LoginFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StateInvalid => "state_invalid",
            Self::OtherBrowser => "other_browser",
            Self::Expired => "expired",
            Self::OAuthError => "oauth_error",
            Self::IdTokenInvalid => "id_token_invalid",
        }
    }
}

/// Which Google service a connection event is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoogleService {
    Drive,
    Calendar,
}

impl GoogleService {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Drive => "drive",
            Self::Calendar => "calendar",
        }
    }
}

/// Which limiter refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitScope {
    /// Unauthenticated endpoint, per client IP.
    Unauth,
    /// State-changing console request, per session.
    ConsoleWrite,
    /// Discord message, per user and tenant.
    DiscordMessage,
}

impl RateLimitScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unauth => "unauth",
            Self::ConsoleWrite => "console_write",
            Self::DiscordMessage => "discord_message",
        }
    }
}

/// Typed, secret-free extra data of an event, stored as JSON in `detail`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventDetail {
    pub login_failure: Option<LoginFailure>,
    pub google_service: Option<GoogleService>,
    /// Agent slug (Google and skill events).
    pub agent: Option<String>,
    /// New role for `member_role_changed` / `member_added`: `owner` or `admin`.
    pub role: Option<MemberRoleName>,
    pub rate_limit_scope: Option<RateLimitScope>,
    /// Request path of an HTTP rate-limit hit, without the query string.
    pub path: Option<String>,
    /// Where a skill change was made (skill events).
    pub skill_via: Option<SkillChangeVia>,
    /// Channel kind (`discord`, `line`) of a skill change made through
    /// chat, which has no client IP (skill-direct-apply D9).
    pub channel_kind: Option<String>,
    /// New skill edit mode of a LINE group (`line_group_skill_edits_changed`).
    pub skill_edits: Option<SkillEditMode>,
    /// New Drive link-sharing default (`drive_link_sharing_default_changed`).
    pub link_sharing: Option<bool>,
    /// The kind of identity used to sign in, or bound / unbound
    /// (console-line-login).
    pub identity_kind: Option<crate::IdentityKind>,
    /// Why an operator role was revoked (`operator_revoked`).
    pub revoke_reason: Option<RevokeReason>,
    /// GitHub account or organization login of a GitHub event.
    pub github_owner: Option<String>,
    /// GitHub App installation id of a GitHub event.
    pub github_installation: Option<i64>,
    /// Why a GitHub connection was refused (`github_connect_refused`).
    pub github_refusal: Option<GithubRefusal>,
}

/// Why a GitHub connection was refused (github-connector D2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubRefusal {
    /// The authorizing GitHub user cannot access the installation.
    NotAccessible,
    /// The installation belongs to another GitHub App.
    WrongApp,
    /// The installation's account type is not supported.
    UnsupportedAccount,
}

impl GithubRefusal {
    pub const ALL: [Self; 3] = [
        Self::NotAccessible,
        Self::WrongApp,
        Self::UnsupportedAccount,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotAccessible => "not_accessible",
            Self::WrongApp => "wrong_app",
            Self::UnsupportedAccount => "unsupported_account",
        }
    }
}

/// Why the operator role was revoked other than by `agentsd operator
/// revoke` (console-operator-tools D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeReason {
    /// Revoked together with a 2FA reset.
    MfaReset,
}

impl RevokeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MfaReset => "mfa_reset",
        }
    }
}

/// Member role in an event (mirrors the tenant member roles).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberRoleName {
    Owner,
    Admin,
}

impl MemberRoleName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Admin => "admin",
        }
    }
}

/// An event to record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSecurityEvent {
    pub kind: SecurityEventKind,
    pub tenant: Option<TenantId>,
    /// Person id (see [`crate::PersonId`]) of whoever performed the action,
    /// when known; for chat actors without a member account, their channel
    /// user id such as `line:<LINE user id>`.
    pub actor_user_id: Option<String>,
    /// Identifier the action was about: a Discord user id (members), guild
    /// id, `guild_id/role_id` (admin roles), bot application id,
    /// `discord:<user id>` (Discord rate limits) or a skill name (skill
    /// events, see [`NewSecurityEvent::skill`]). Never a secret or content.
    pub subject: Option<String>,
    pub client_ip: Option<IpAddr>,
    pub detail: EventDetail,
}

impl NewSecurityEvent {
    /// An event of `kind` with every optional field empty.
    pub fn new(kind: SecurityEventKind) -> Self {
        Self {
            kind,
            tenant: None,
            actor_user_id: None,
            subject: None,
            client_ip: None,
            detail: EventDetail::default(),
        }
    }
    /// A skill event (`kind` is one of the `Skill*` kinds) about skill
    /// `skill_name` of agent `agent_slug`. Only these identifiers are
    /// recorded: a skill's description and content never reach the log.
    pub fn skill(kind: SecurityEventKind, agent_slug: &str, skill_name: &str) -> Self {
        Self::new(kind).subject(skill_name).detail(EventDetail {
            agent: Some(agent_slug.to_owned()),
            ..EventDetail::default()
        })
    }
    /// A skill event (`kind` is one of the `Skill*` kinds) about skill
    /// `skill_name` of agent `agent_slug`, made by `actor`
    /// (skill-direct-apply D9): records the actor's user id, where the
    /// change was made and, for chat, the channel kind. Never the skill's
    /// content, the triggering message or the chat's location. The caller
    /// adds the tenant and, for the console, the client IP.
    pub fn skill_change(
        kind: SecurityEventKind,
        agent_slug: &str,
        skill_name: &str,
        actor: &SkillChangeActor,
    ) -> Self {
        Self::new(kind)
            .subject(skill_name)
            .actor(actor.id.clone())
            .detail(EventDetail {
                agent: Some(agent_slug.to_owned()),
                skill_via: Some(actor.via()),
                channel_kind: actor.chat.as_ref().map(|c| c.channel_kind.clone()),
                ..EventDetail::default()
            })
    }
    /// A LINE group skill edit mode change (line-group-skill-edit-mode D7):
    /// `group_name` is the subject, `mode` the new mode. The caller adds the
    /// tenant, actor and client IP.
    pub fn line_group_skill_edits_changed(group_name: &str, mode: SkillEditMode) -> Self {
        Self::new(SecurityEventKind::LineGroupSkillEditsChanged)
            .subject(group_name)
            .detail(EventDetail {
                skill_edits: Some(mode),
                ..EventDetail::default()
            })
    }
    /// A console change of an agent's Drive link-sharing default
    /// (gdrive-share-link D6): `agent_slug` is the subject, `enabled` the
    /// new value. The caller adds the tenant, actor and client IP.
    pub fn drive_link_sharing_default_changed(agent_slug: &str, enabled: bool) -> Self {
        Self::new(SecurityEventKind::DriveLinkSharingDefaultChanged)
            .subject(agent_slug)
            .detail(EventDetail {
                agent: Some(agent_slug.to_owned()),
                link_sharing: Some(enabled),
                ..EventDetail::default()
            })
    }
    /// A chat change of one Drive file's link sharing (gdrive-share-link
    /// D6): `shared` picks `DriveFileLinkShared` or `DriveFileLinkUnshared`,
    /// `file_id` is the subject. Records the actor's user id and the channel
    /// kind, never the file's name or content. The caller adds the tenant.
    pub fn drive_file_link_sharing(
        shared: bool,
        agent_slug: &str,
        file_id: &str,
        actor: &SkillChangeActor,
    ) -> Self {
        let kind = if shared {
            SecurityEventKind::DriveFileLinkShared
        } else {
            SecurityEventKind::DriveFileLinkUnshared
        };
        Self::new(kind)
            .subject(file_id)
            .actor(actor.id.clone())
            .detail(EventDetail {
                agent: Some(agent_slug.to_owned()),
                skill_via: Some(actor.via()),
                channel_kind: actor.chat.as_ref().map(|c| c.channel_kind.clone()),
                ..EventDetail::default()
            })
    }
    pub fn tenant(mut self, t: TenantId) -> Self {
        self.tenant = Some(t);
        self
    }
    pub fn actor(mut self, user_id: impl Into<String>) -> Self {
        self.actor_user_id = Some(user_id.into());
        self
    }
    pub fn subject(mut self, s: impl Into<String>) -> Self {
        self.subject = Some(s.into());
        self
    }
    pub fn ip(mut self, ip: Option<IpAddr>) -> Self {
        self.client_ip = ip;
        self
    }
    pub fn detail(mut self, d: EventDetail) -> Self {
        self.detail = d;
        self
    }
}

/// A stored event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityEvent {
    pub id: i64,
    pub at: DateTime<Utc>,
    pub kind: SecurityEventKind,
    pub tenant: Option<TenantId>,
    pub actor_user_id: Option<String>,
    pub subject: Option<String>,
    pub client_ip: Option<IpAddr>,
    pub detail: EventDetail,
}

/// Operator query; every set field narrows the result. Newest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecurityEventFilter {
    /// Only events at or after this time.
    pub since: Option<DateTime<Utc>>,
    pub tenant: Option<TenantId>,
    pub kind: Option<SecurityEventKind>,
    pub client_ip: Option<IpAddr>,
    /// At most this many rows (default 100 when `None`).
    pub limit: Option<u32>,
}

/// Access to the `security_events` table (`store.security_events()`).
#[derive(Clone)]
pub struct SecurityEventStore {
    pool: SqlitePool,
}

type EventRow = (
    i64,
    DateTime<Utc>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

const COLUMNS: &str = "id, at, kind, tenant_id, actor_user_id, subject, client_ip, detail";

/// Serializes the set fields of `d` as a compact JSON object; `None` when
/// nothing is set.
fn detail_to_json(d: &EventDetail) -> Option<String> {
    let mut m = serde_json::Map::new();
    let mut put = |k: &str, v: &str| {
        m.insert(k.to_owned(), serde_json::Value::String(v.to_owned()));
    };
    if let Some(v) = d.login_failure {
        put("reason", v.as_str());
    }
    if let Some(v) = d.google_service {
        put("service", v.as_str());
    }
    if let Some(v) = &d.agent {
        put("agent", v);
    }
    if let Some(v) = d.role {
        put("role", v.as_str());
    }
    if let Some(v) = d.rate_limit_scope {
        put("scope", v.as_str());
    }
    if let Some(v) = &d.path {
        put("path", v);
    }
    if let Some(v) = d.skill_via {
        put("via", v.as_str());
    }
    if let Some(v) = &d.channel_kind {
        put("channel", v);
    }
    if let Some(v) = d.skill_edits {
        put("mode", v.as_str());
    }
    if let Some(v) = d.link_sharing {
        put("link_sharing", if v { "on" } else { "off" });
    }
    if let Some(v) = d.identity_kind {
        put("identity", v.as_str());
    }
    if let Some(v) = d.revoke_reason {
        put("revoke_reason", v.as_str());
    }
    if let Some(v) = &d.github_owner {
        put("github_owner", v);
    }
    if let Some(v) = d.github_installation {
        put("github_installation", &v.to_string());
    }
    if let Some(v) = d.github_refusal {
        put("github_refusal", v.as_str());
    }
    if m.is_empty() {
        None
    } else {
        serde_json::to_string(&serde_json::Value::Object(m)).ok()
    }
}

/// Best-effort inverse of [`detail_to_json`]: garbled JSON, non-objects,
/// unknown keys and unknown enum values are ignored rather than failing the
/// listing.
fn detail_from_json(raw: Option<&str>) -> EventDetail {
    let Some(serde_json::Value::Object(m)) = raw.and_then(|r| serde_json::from_str(r).ok()) else {
        return EventDetail::default();
    };
    let get = |k: &str| m.get(k).and_then(|v| v.as_str());
    EventDetail {
        login_failure: get("reason").and_then(|v| {
            [
                LoginFailure::StateInvalid,
                LoginFailure::OtherBrowser,
                LoginFailure::Expired,
                LoginFailure::OAuthError,
                LoginFailure::IdTokenInvalid,
            ]
            .into_iter()
            .find(|x| x.as_str() == v)
        }),
        google_service: get("service").and_then(|v| {
            [GoogleService::Drive, GoogleService::Calendar]
                .into_iter()
                .find(|x| x.as_str() == v)
        }),
        agent: get("agent").map(str::to_owned),
        role: get("role").and_then(|v| {
            [MemberRoleName::Owner, MemberRoleName::Admin]
                .into_iter()
                .find(|x| x.as_str() == v)
        }),
        rate_limit_scope: get("scope").and_then(|v| {
            [
                RateLimitScope::Unauth,
                RateLimitScope::ConsoleWrite,
                RateLimitScope::DiscordMessage,
            ]
            .into_iter()
            .find(|x| x.as_str() == v)
        }),
        path: get("path").map(str::to_owned),
        skill_via: get("via").and_then(SkillChangeVia::parse),
        channel_kind: get("channel").map(str::to_owned),
        skill_edits: get("mode").and_then(SkillEditMode::parse),
        link_sharing: get("link_sharing").and_then(|v| match v {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        }),
        identity_kind: get("identity").and_then(crate::IdentityKind::parse),
        revoke_reason: get("revoke_reason").and_then(|v| {
            [RevokeReason::MfaReset]
                .into_iter()
                .find(|x| x.as_str() == v)
        }),
        github_owner: get("github_owner").map(str::to_owned),
        github_installation: get("github_installation").and_then(|v| v.parse().ok()),
        github_refusal: get("github_refusal")
            .and_then(|v| GithubRefusal::ALL.into_iter().find(|x| x.as_str() == v)),
    }
}

/// Rows with an unknown `kind` (e.g. written by a newer version) or an
/// unparsable tenant id are skipped with a warning; other garbled columns
/// are mapped best-effort (bad IP -> `None`, bad detail -> empty).
fn event_from_row(r: EventRow) -> Option<SecurityEvent> {
    let (id, at, kind, tenant, actor_user_id, subject, ip, detail) = r;
    let Some(kind) = SecurityEventKind::parse(&kind) else {
        tracing::warn!(id, "skipping security event with unknown kind");
        return None;
    };
    let tenant = match tenant {
        None => None,
        Some(t) => match t.parse::<TenantId>() {
            Ok(t) => Some(t),
            Err(_) => {
                tracing::warn!(id, "skipping security event with invalid tenant id");
                return None;
            }
        },
    };
    Some(SecurityEvent {
        id,
        at,
        kind,
        tenant,
        actor_user_id,
        subject,
        client_ip: ip.and_then(|s| s.parse::<IpAddr>().ok()),
        detail: detail_from_json(detail.as_deref()),
    })
}

impl SecurityEventStore {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Insert one event at `at` (truncated to whole seconds).
    pub async fn record(&self, event: &NewSecurityEvent, at: DateTime<Utc>) -> Result<i64> {
        let done = sqlx::query(
            "INSERT INTO security_events \
             (at, kind, tenant_id, actor_user_id, subject, client_ip, detail) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(ts(at))
        .bind(event.kind.as_str())
        .bind(event.tenant.map(|t| t.to_string()))
        .bind(&event.actor_user_id)
        .bind(&event.subject)
        .bind(event.client_ip.map(|i| i.to_string()))
        .bind(detail_to_json(&event.detail))
        .execute(&self.pool)
        .await?;
        Ok(done.last_insert_rowid())
    }

    /// The newest `limit` events of `tenant` (rows with that tenant only).
    pub async fn list_for_tenant(
        &self,
        tenant: TenantId,
        limit: u32,
    ) -> Result<Vec<SecurityEvent>> {
        let rows: Vec<EventRow> = sqlx::query_as(
            "SELECT id, at, kind, tenant_id, actor_user_id, subject, client_ip, detail \
             FROM security_events WHERE tenant_id = ? ORDER BY at DESC, id DESC LIMIT ?",
        )
        .bind(tenant.to_string())
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().filter_map(event_from_row).collect())
    }

    /// Cross-tenant query for the operator (includes rows without a tenant).
    pub async fn query(&self, filter: &SecurityEventFilter) -> Result<Vec<SecurityEvent>> {
        let mut q = sqlx::QueryBuilder::<sqlx::Sqlite>::new(format!(
            "SELECT {COLUMNS} FROM security_events WHERE 1 = 1"
        ));
        if let Some(since) = filter.since {
            q.push(" AND at >= ").push_bind(ts(since));
        }
        if let Some(t) = filter.tenant {
            q.push(" AND tenant_id = ").push_bind(t.to_string());
        }
        if let Some(k) = filter.kind {
            q.push(" AND kind = ").push_bind(k.as_str());
        }
        if let Some(ip) = filter.client_ip {
            q.push(" AND client_ip = ").push_bind(ip.to_string());
        }
        q.push(" ORDER BY at DESC, id DESC LIMIT ")
            .push_bind(i64::from(filter.limit.unwrap_or(100)));
        let rows: Vec<EventRow> = q.build_query_as().fetch_all(&self.pool).await?;
        Ok(rows.into_iter().filter_map(event_from_row).collect())
    }

    /// Delete events strictly older than `before`; returns the number deleted.
    pub async fn prune(&self, before: DateTime<Utc>) -> Result<u64> {
        let done = sqlx::query("DELETE FROM security_events WHERE at < ?")
            .bind(ts(before))
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected())
    }
}

/// Fire-and-forget recorder used on request paths. Cheap to clone.
#[derive(Clone)]
pub struct SecurityLog {
    events: SecurityEventStore,
    timeout: Duration,
}

impl SecurityLog {
    /// Default time one write may take before it is abandoned.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

    pub fn new(store: &Store) -> Self {
        Self {
            events: store.security_events(),
            timeout: Self::DEFAULT_TIMEOUT,
        }
    }

    /// Record `event` now, in the background. Never fails; a failed or
    /// timed-out write is logged with `tracing::warn!`. Must be called
    /// within a Tokio runtime.
    pub fn record(&self, event: NewSecurityEvent) {
        let at = Utc::now();
        let events = self.events.clone();
        let timeout = self.timeout;
        tokio::spawn(async move { write(&events, timeout, event, at).await });
    }

    /// Like [`SecurityLog::record`] but awaits the write (tests, CLI).
    /// Still never returns an error.
    pub async fn record_now(&self, event: NewSecurityEvent) {
        write(&self.events, self.timeout, event, Utc::now()).await;
    }

    #[cfg(test)]
    fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// One bounded write; failures are logged (kind only, no event data).
async fn write(
    events: &SecurityEventStore,
    timeout: Duration,
    event: NewSecurityEvent,
    at: DateTime<Utc>,
) {
    let kind = event.kind.as_str();
    match tokio::time::timeout(timeout, events.record(&event, at)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!(kind, error = %e, "failed to record security event"),
        Err(_) => tracing::warn!(kind, "timed out recording security event"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(s: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + s, 0).unwrap()
    }

    fn full_detail() -> EventDetail {
        EventDetail {
            login_failure: Some(LoginFailure::StateInvalid),
            google_service: Some(GoogleService::Drive),
            agent: Some("writer".into()),
            role: Some(MemberRoleName::Admin),
            rate_limit_scope: Some(RateLimitScope::Unauth),
            path: Some("/console/login".into()),
            skill_via: Some(SkillChangeVia::Chat),
            channel_kind: Some("line".into()),
            skill_edits: Some(SkillEditMode::Auto),
            link_sharing: Some(true),
            identity_kind: Some(crate::IdentityKind::Line),
            revoke_reason: Some(RevokeReason::MfaReset),
            github_owner: Some("acme".into()),
            github_installation: Some(4242),
            github_refusal: Some(GithubRefusal::WrongApp),
        }
    }

    #[tokio::test]
    async fn round_trips_every_kind_and_detail_field() {
        let store = Store::open_in_memory().await.unwrap();
        let ev = store.security_events();
        let tenant = TenantId::random();
        for (i, kind) in SecurityEventKind::ALL.into_iter().enumerate() {
            let e = NewSecurityEvent::new(kind)
                .tenant(tenant)
                .actor("111")
                .subject("222")
                .ip(Some("203.0.113.9".parse().unwrap()))
                .detail(full_detail());
            ev.record(&e, t(i as i64)).await.unwrap();
        }
        let got = ev.list_for_tenant(tenant, 100).await.unwrap();
        assert_eq!(got.len(), SecurityEventKind::ALL.len());
        for (i, kind) in SecurityEventKind::ALL.into_iter().rev().enumerate() {
            let g = &got[i];
            assert_eq!(g.kind, kind);
            assert_eq!(g.tenant, Some(tenant));
            assert_eq!(g.actor_user_id.as_deref(), Some("111"));
            assert_eq!(g.subject.as_deref(), Some("222"));
            assert_eq!(g.client_ip, Some("203.0.113.9".parse().unwrap()));
            assert_eq!(g.detail, full_detail());
        }
    }

    #[tokio::test]
    async fn empty_detail_is_null_and_json_is_compact() {
        let store = Store::open_in_memory().await.unwrap();
        let ev = store.security_events();
        let a = ev
            .record(&NewSecurityEvent::new(SecurityEventKind::Logout), t(0))
            .await
            .unwrap();
        let d = EventDetail {
            login_failure: Some(LoginFailure::Expired),
            agent: Some("w".into()),
            ..Default::default()
        };
        let b = ev
            .record(
                &NewSecurityEvent::new(SecurityEventKind::LoginFailed).detail(d),
                t(1),
            )
            .await
            .unwrap();
        let raw = |id: i64| {
            let pool = store.pool().clone();
            async move {
                sqlx::query_scalar::<_, Option<String>>(
                    "SELECT detail FROM security_events WHERE id = ?",
                )
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        assert_eq!(raw(a).await, None);
        assert_eq!(
            raw(b).await.as_deref(),
            Some(r#"{"agent":"w","reason":"expired"}"#)
        );
    }

    #[tokio::test]
    async fn ip_v4_and_v6_round_trip_and_filter() {
        let store = Store::open_in_memory().await.unwrap();
        let ev = store.security_events();
        let v4: IpAddr = "198.51.100.7".parse().unwrap();
        let v6: IpAddr = "2001:db8::1".parse().unwrap();
        for (i, ip) in [v4, v6].into_iter().enumerate() {
            ev.record(
                &NewSecurityEvent::new(SecurityEventKind::RateLimited).ip(Some(ip)),
                t(i as i64),
            )
            .await
            .unwrap();
        }
        for ip in [v4, v6] {
            let got = ev
                .query(&SecurityEventFilter {
                    client_ip: Some(ip),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].client_ip, Some(ip));
        }
    }

    /// console-totp-2fa D8: 2FA events belong to a person, not a tenant, so
    /// only the operator's query shows them; `--kind` names parse.
    #[tokio::test]
    async fn mfa_events_reach_only_the_operator_query() {
        let store = Store::open_in_memory().await.unwrap();
        let ev = store.security_events();
        let tenant = TenantId::random();
        ev.record(
            &NewSecurityEvent::new(SecurityEventKind::MemberAdded).tenant(tenant),
            t(0),
        )
        .await
        .unwrap();
        let mfa = [
            ("mfa_enabled", SecurityEventKind::MfaEnabled),
            ("mfa_disabled", SecurityEventKind::MfaDisabled),
            (
                "mfa_challenge_issued",
                SecurityEventKind::MfaChallengeIssued,
            ),
            ("mfa_failed", SecurityEventKind::MfaFailed),
            ("mfa_locked", SecurityEventKind::MfaLocked),
            (
                "mfa_recovery_code_used",
                SecurityEventKind::MfaRecoveryCodeUsed,
            ),
            (
                "mfa_recovery_codes_regenerated",
                SecurityEventKind::MfaRecoveryCodesRegenerated,
            ),
            ("mfa_reset", SecurityEventKind::MfaReset),
        ];
        for (i, (name, kind)) in mfa.into_iter().enumerate() {
            assert_eq!(SecurityEventKind::parse(name), Some(kind));
            ev.record(
                &NewSecurityEvent::new(kind).actor("p_alice"),
                t(i as i64 + 1),
            )
            .await
            .unwrap();
        }
        let owner_view = ev.list_for_tenant(tenant, 100).await.unwrap();
        assert_eq!(owner_view.len(), 1);
        assert_eq!(owner_view[0].kind, SecurityEventKind::MemberAdded);
        for (_, kind) in mfa {
            let got = ev
                .query(&SecurityEventFilter {
                    kind: Some(kind),
                    ..SecurityEventFilter::default()
                })
                .await
                .unwrap();
            assert_eq!(got.len(), 1, "{kind:?}");
            assert_eq!(got[0].actor_user_id.as_deref(), Some("p_alice"));
            assert_eq!(got[0].tenant, None);
        }
    }

    #[tokio::test]
    async fn list_for_tenant_isolates_and_orders() {
        let store = Store::open_in_memory().await.unwrap();
        let ev = store.security_events();
        let (a, b) = (TenantId::random(), TenantId::random());
        let k = SecurityEventKind::MemberAdded;
        let id1 = ev
            .record(&NewSecurityEvent::new(k).tenant(a), t(5))
            .await
            .unwrap();
        let id2 = ev
            .record(&NewSecurityEvent::new(k).tenant(a), t(5))
            .await
            .unwrap();
        let id3 = ev
            .record(&NewSecurityEvent::new(k).tenant(a), t(9))
            .await
            .unwrap();
        ev.record(&NewSecurityEvent::new(k).tenant(b), t(10))
            .await
            .unwrap();
        ev.record(
            &NewSecurityEvent::new(SecurityEventKind::LoginFailed),
            t(11),
        )
        .await
        .unwrap();
        let got = ev.list_for_tenant(a, 100).await.unwrap();
        let ids: Vec<i64> = got.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![id3, id2, id1]);
        assert!(got.iter().all(|e| e.tenant == Some(a)));
        assert_eq!(ev.list_for_tenant(a, 2).await.unwrap().len(), 2);
        assert!(
            ev.list_for_tenant(TenantId::random(), 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn query_filters_combine() {
        use SecurityEventKind as K;
        let store = Store::open_in_memory().await.unwrap();
        let ev = store.security_events();
        let (a, b) = (TenantId::random(), TenantId::random());
        let ip1: IpAddr = "10.0.0.1".parse().unwrap();
        let ip2: IpAddr = "10.0.0.2".parse().unwrap();
        ev.record(&NewSecurityEvent::new(K::LoginFailed).ip(Some(ip1)), t(0))
            .await
            .unwrap();
        ev.record(
            &NewSecurityEvent::new(K::LoginFailed)
                .tenant(a)
                .ip(Some(ip1)),
            t(10),
        )
        .await
        .unwrap();
        ev.record(
            &NewSecurityEvent::new(K::Logout).tenant(a).ip(Some(ip2)),
            t(20),
        )
        .await
        .unwrap();
        ev.record(
            &NewSecurityEvent::new(K::Logout).tenant(b).ip(Some(ip1)),
            t(30),
        )
        .await
        .unwrap();
        let q = |f: SecurityEventFilter| {
            let ev = ev.clone();
            async move { ev.query(&f).await.unwrap() }
        };
        let all = q(SecurityEventFilter::default()).await;
        assert_eq!(all.len(), 4);
        assert!(all.windows(2).all(|w| w[0].at >= w[1].at));
        assert!(all.iter().any(|e| e.tenant.is_none()));
        // since is inclusive.
        let since = q(SecurityEventFilter {
            since: Some(t(10)),
            ..Default::default()
        })
        .await;
        assert_eq!(since.len(), 3);
        assert_eq!(since.last().unwrap().at, t(10));
        let ten = q(SecurityEventFilter {
            tenant: Some(a),
            ..Default::default()
        })
        .await;
        assert_eq!(ten.len(), 2);
        assert!(ten.iter().all(|e| e.tenant == Some(a)));
        let kind = q(SecurityEventFilter {
            kind: Some(K::LoginFailed),
            ..Default::default()
        })
        .await;
        assert_eq!(kind.len(), 2);
        let ip = q(SecurityEventFilter {
            client_ip: Some(ip1),
            ..Default::default()
        })
        .await;
        assert_eq!(ip.len(), 3);
        let limit = q(SecurityEventFilter {
            limit: Some(1),
            ..Default::default()
        })
        .await;
        assert_eq!(limit.len(), 1);
        assert_eq!(limit[0].at, t(30));
        let combo = q(SecurityEventFilter {
            since: Some(t(5)),
            tenant: Some(a),
            kind: Some(K::LoginFailed),
            client_ip: Some(ip1),
            limit: Some(10),
        })
        .await;
        assert_eq!(combo.len(), 1);
        assert_eq!(combo[0].at, t(10));
        let none = q(SecurityEventFilter {
            tenant: Some(b),
            kind: Some(K::LoginFailed),
            ..Default::default()
        })
        .await;
        assert!(none.is_empty());
    }

    #[tokio::test]
    async fn default_limit_is_100() {
        let store = Store::open_in_memory().await.unwrap();
        let ev = store.security_events();
        for i in 0..120 {
            ev.record(&NewSecurityEvent::new(SecurityEventKind::Logout), t(i))
                .await
                .unwrap();
        }
        let got = ev.query(&SecurityEventFilter::default()).await.unwrap();
        assert_eq!(got.len(), 100);
    }

    #[tokio::test]
    async fn timestamps_truncate_to_whole_seconds() {
        let store = Store::open_in_memory().await.unwrap();
        let ev = store.security_events();
        let at = t(0) + chrono::Duration::milliseconds(750);
        ev.record(&NewSecurityEvent::new(SecurityEventKind::Logout), at)
            .await
            .unwrap();
        let got = ev.query(&SecurityEventFilter::default()).await.unwrap();
        assert_eq!(got[0].at, t(0));
    }

    #[tokio::test]
    async fn prune_keeps_the_cutoff_row() {
        let store = Store::open_in_memory().await.unwrap();
        let ev = store.security_events();
        for s in [0, 10, 20] {
            ev.record(&NewSecurityEvent::new(SecurityEventKind::Logout), t(s))
                .await
                .unwrap();
        }
        assert_eq!(ev.prune(t(10)).await.unwrap(), 1);
        let left = ev.query(&SecurityEventFilter::default()).await.unwrap();
        assert_eq!(
            left.iter().map(|e| e.at).collect::<Vec<_>>(),
            vec![t(20), t(10)]
        );
        assert_eq!(ev.prune(t(10)).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn delete_tenant_removes_only_its_rows() {
        let store = Store::open_in_memory().await.unwrap();
        let a = store.operator().create_tenant("A", "o").await.unwrap().id;
        let b = store.operator().create_tenant("B", "o").await.unwrap().id;
        let ev = store.security_events();
        let k = SecurityEventKind::MemberAdded;
        ev.record(&NewSecurityEvent::new(k).tenant(a), t(0))
            .await
            .unwrap();
        ev.record(&NewSecurityEvent::new(k).tenant(b), t(1))
            .await
            .unwrap();
        ev.record(&NewSecurityEvent::new(SecurityEventKind::LoginFailed), t(2))
            .await
            .unwrap();
        store.tenant(a).delete_tenant().await.unwrap();
        assert!(ev.list_for_tenant(a, 10).await.unwrap().is_empty());
        assert_eq!(ev.list_for_tenant(b, 10).await.unwrap().len(), 1);
        assert_eq!(
            ev.query(&SecurityEventFilter::default())
                .await
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn test_session_events_are_operator_only() {
        let store = Store::open_in_memory().await.unwrap();
        let a = store.operator().create_tenant("A", "o").await.unwrap().id;
        let ev = store.security_events();
        for (i, k) in [
            SecurityEventKind::TestSessionIssued,
            SecurityEventKind::TestSessionsRevoked,
            SecurityEventKind::TestEnvironmentRemoved,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(SecurityEventKind::parse(k.as_str()), Some(k));
            ev.record(
                &NewSecurityEvent::new(k).actor("cli").subject("t_e2e_owner"),
                t(i as i64),
            )
            .await
            .unwrap();
        }
        assert!(ev.list_for_tenant(a, 10).await.unwrap().is_empty());
        let filter = SecurityEventFilter {
            kind: Some(SecurityEventKind::TestSessionIssued),
            ..SecurityEventFilter::default()
        };
        let found = ev.query(&filter).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].subject.as_deref(), Some("t_e2e_owner"));
    }

    #[tokio::test]
    async fn unknown_kind_and_garbled_columns_do_not_break_listing() {
        let store = Store::open_in_memory().await.unwrap();
        let ev = store.security_events();
        let tenant = TenantId::random();
        let good = ev
            .record(
                &NewSecurityEvent::new(SecurityEventKind::Logout).tenant(tenant),
                t(0),
            )
            .await
            .unwrap();
        for (kind, detail, ip) in [
            ("from_the_future", "{}", "1.1.1.1"),
            ("logout", "not json", "garbage"),
            ("logout", r#"{"reason":"zzz","extra":1}"#, "1.1.1.1"),
        ] {
            sqlx::query(
                "INSERT INTO security_events (at, kind, tenant_id, client_ip, detail) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(t(1))
            .bind(kind)
            .bind(tenant.to_string())
            .bind(ip)
            .bind(detail)
            .execute(store.pool())
            .await
            .unwrap();
        }
        let got = ev.list_for_tenant(tenant, 10).await.unwrap();
        assert_eq!(got.len(), 3);
        assert!(got.iter().any(|e| e.id == good));
        assert!(got.iter().all(|e| e.detail == EventDetail::default()));
        assert!(got.iter().any(|e| e.client_ip.is_none()));
    }

    #[tokio::test]
    async fn record_now_and_record_write_rows() {
        let store = Store::open_in_memory().await.unwrap();
        let log = SecurityLog::new(&store);
        let ev = store.security_events();
        log.record_now(NewSecurityEvent::new(SecurityEventKind::Logout))
            .await;
        log.record(NewSecurityEvent::new(SecurityEventKind::LoginSucceeded));
        for _ in 0..100 {
            if ev
                .query(&SecurityEventFilter::default())
                .await
                .unwrap()
                .len()
                == 2
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("spawned record never landed");
    }

    #[tokio::test]
    async fn failing_store_does_not_panic_or_error() {
        let store = Store::open_in_memory().await.unwrap();
        let log = SecurityLog::new(&store);
        store.pool().close().await;
        log.record_now(NewSecurityEvent::new(SecurityEventKind::Logout))
            .await;
        log.record(NewSecurityEvent::new(SecurityEventKind::Logout));
        tokio::time::sleep(Duration::from_millis(50)).await;
        // The caller carries on.
    }

    #[tokio::test]
    async fn slow_write_times_out() {
        let store = Store::open_in_memory().await.unwrap();
        let log = SecurityLog::new(&store).with_timeout(Duration::ZERO);
        log.record_now(NewSecurityEvent::new(SecurityEventKind::Logout))
            .await;
        // Either completed before the zero timeout or was abandoned; no panic.
    }
}
