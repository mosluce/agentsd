//! Persistent platform state in SQLite, scoped by tenant (multi-tenancy
//! design D2/D3).
//!
//! # Access layers
//!
//! [`Store`] itself exposes no tenant data. It hands out three scoped views:
//!
//! * [`OperatorStore`] (`store.operator()`): the only cross-tenant API —
//!   creating, listing, suspending and deleting tenants, invite codes,
//!   console login lookups, cross-tenant usage and the tenant event log.
//!   Only the operator CLI and the console login flow use it.
//! * [`ConsoleStore`] (`store.console()`): console sign-in state —
//!   sessions, OAuth states, user display names, invite lockout. No tenant
//!   data.
//! * [`TenantStore`] (`store.tenant(tenant_id)`): everything one tenant
//!   owns — members, bot, guilds, admin roles, agent definitions, channel
//!   bindings, schedules and usage. Every statement carries
//!   `WHERE tenant_id = ?`.
//! * [`AgentStore`] (`tenant_store.agent(agent_key).await?`): data of one
//!   agent — conversations, messages, Drive credential and files. Obtaining
//!   it verifies that the agent belongs to the tenant; otherwise
//!   [`StoreError::NotFound`]. Every statement carries both `tenant_id` and
//!   `agent_key`.
//!
//! There is no unscoped API for tenant data, so forgetting the tenant
//! condition is a compile error rather than a data leak. In the schema,
//! composite foreign keys to `agents (tenant_id, agent_key)` additionally
//! make it impossible to attach a row of one tenant to another tenant's
//! agent.
//!
//! # Schema
//!
//! | table                | key                                                   | owner  |
//! |----------------------|-------------------------------------------------------|--------|
//! | `tenants`            | `id`                                                  | operator |
//! | `tenant_members`     | `(tenant_id, user_id)`                                | tenant |
//! | `invites`            | `id`, `code_hash` (SHA-256 only)                      | operator |
//! | `web_sessions`       | `id_hash` (SHA-256 only)                              | console |
//! | `oauth_states`       | `state_hash`                                          | console |
//! | `console_users`      | `user_id`; frozen since 0027 (see `persons`)          | console |
//! | `persons`            | `id` (= Discord id for pre-0027 users, else `p_…`)    | accounts |
//! | `identities`         | `(kind, ext_id)` → `person_id`, one per kind/person   | accounts |
//! | `person_dm_workspace`| `person_id` → `tenant_id` (DM routing)                | accounts |
//! | `invite_attempts`    | `user_id` (invite lockout)                            | console |
//! | `person_totp`        | `person_id` (secret encrypted; 2FA, see [`mfa`])      | accounts |
//! | `person_recovery_codes` | `(person_id, code_hash)` (SHA-256 only)            | accounts |
//! | `person_mfa_failures`| `person_id` (2FA lockout)                             | accounts |
//! | `mfa_challenges`     | `id_hash` (SHA-256 only), sign-in second step         | console |
//! | `platform_operators` | `person_id` (operator role, granted by the CLI)       | operator |
//! | `agents`             | `agent_key`, unique `(tenant_id, slug)`               | tenant |
//! | `tenant_bots`        | `tenant_id`, unique `bot_user_id` (token encrypted)   | tenant |
//! | `tenant_guilds`      | `(tenant_id, guild_id)`                               | tenant |
//! | `tenant_admin_roles` | `(tenant_id, guild_id, role_id)`                      | tenant |
//! | `tenant_events`      | `id` (cursor)                                         | operator |
//! | `channel_bindings`   | `(tenant_id, channel_kind, channel_key)` → `agent_key`| tenant |
//! | `schedules`          | `id`, with `(tenant_id, agent_key)`                   | agent  |
//! | `schedule_runs`      | `id`, FK `(schedule_id, tenant_id, agent_key)`        | agent  |
//! | `schedule_proposals` | `id`, with `(tenant_id, agent_key)`                   | agent  |
//! | `agent_skills`       | `id`, unique `(tenant_id, agent_key, name_key)`       | agent  |
//! | `skill_revisions`    | `id` (increasing), with `(tenant_id, agent_key)`      | agent  |
//! | `skill_proposals`    | `id`, with `(tenant_id, agent_key)`; unused since 0019 | agent |
//! | `drive_credentials`  | `agent_key` (refresh token encrypted)                 | agent  |
//! | `drive_files`        | `(agent_key, file_id)`                                | agent  |
//! | `calendar_credentials` | `agent_key` (refresh token encrypted)               | agent  |
//! | `agent_calendars`    | `(agent_key, calendar_id)`, one `is_default`          | agent  |
//! | `github_connections` | `agent_key` (user refresh token encrypted)            | agent  |
//! | `agent_github_repos` | `(agent_key, repo_id)`, kept across disconnects       | agent  |
//! | `console_threads`    | `id` (`s_…` session / `d_…` DM), FK agent            | agent  |
//! | `console_entries`    | `(thread_id, seq)`, the console chat transcript       | agent  |
//! | `conversations`      | `id`, one active per `(agent_key, kind, key)`         | agent  |
//! | `messages`           | `(conversation_id, seq)`, append-only                 | agent  |
//! | `runs`               | `run_id`, `(tenant_id, agent_key)`, slug snapshot, no FK | tenant |
//! | `model_usage`        | `id`, `(tenant_id, agent_key)`, slug snapshot, no FK  | tenant |
//! | `tenant_quota_ledger`| `id`, `(tenant_id)`; frozen since 0036 (see `billing_quota_ledger`) | tenant |
//! | `billing_accounts`   | `id`, unique `owner_person_id` (payer of tenants)     | billing |
//! | `billing_cycles`     | `(account_id, starts_at)`, quota cycles               | billing |
//! | `billing_quota_ledger` | `id`, `(account_id)`, one native settlement per cycle | billing |
//! | `data_upgrades`      | `name` (one-time data upgrades)                       | billing |
//! | `security_events`    | `id`, nullable `tenant_id`, no FK, no secrets         | operator |
//! | `shared_guild_claims`| `guild_id` (one tenant per guild)                     | tenant |
//! | `user_dm_workspace`  | `discord_user_id`; frozen since 0027                  | operator |
//! | `shared_guild_departures` | `guild_id` (written by a trigger on claim delete) | operator |
//!
//! Migrations live in `crates/store/migrations` and are embedded at compile
//! time; [`Store::open`] applies them.
//!
//! # Deletion
//!
//! Deleting a tenant ([`TenantStore::delete_tenant`]) or an agent
//! ([`TenantStore::delete_agent`]) removes everything it owns through
//! `ON DELETE CASCADE`, except `model_usage` and `tenant_quota_ledger`, which
//! have no foreign keys and no content columns so the operator can still
//! reconcile usage and top-ups. Deleting a
//! tenant also deletes its `security_events` rows (no foreign key, so
//! `delete_tenant` removes them explicitly in the same transaction).
//!
//! # Encryption at rest
//!
//! Drive refresh tokens and Discord bot tokens are only ever persisted as
//! AES-256-GCM ciphertext under the platform [`MasterKey`] (see [`crypto`]),
//! with associated data naming the owning tenant (and agent), so a blob
//! copied into another row fails to decrypt. [`Store::check_encrypted_values`]
//! counts, per kind, which stored values decrypt with a given key.

mod accounts;
mod agents;
pub mod billing;
mod bindings;
mod calendar;
mod compactions;
mod console;
mod console_chat;
mod conversations;
mod credentials;
pub mod crypto;
mod default_agent;
mod discord_connections;
mod drive;
mod encryption_check;
mod github;
mod images;
mod inbound_events;
mod line;
mod line_events;
pub mod mfa;
mod model_keys;
mod operator;
mod operators;
mod proposals;
mod quota_ledger;
mod runs;
mod schedules;
pub mod security_events;
mod shared_bot;
mod skill_revisions;
mod skills;
mod tenant;
pub mod usage;

#[cfg(feature = "testing")]
pub mod testing;

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use agents_core::{AgentId, AgentKey, TenantId};
use chrono::{DateTime, SubsecRound, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

pub use accounts::{
    AccountStore, BindOutcome, Identity, IdentityKind, IdentityProfile, Person, PersonId, SignIn,
    TEST_PERSON_PREFIX, UnbindOutcome, is_test_person,
};
pub use agents::{AgentDefinition, AgentRecord, AgentRef, AgentStore};
pub use billing::{
    AccountTenantSpend, BillingAccount, BillingCycle, BillingLedgerEntry, BillingStore, Payer,
    PayerError, UpgradeReport, last_reset, next_reset,
};
pub use bindings::ChannelBinding;
pub use calendar::{
    AgentCalendar, CalendarCredential, CalendarInsert, CalendarRename, MAX_AGENT_CALENDARS,
};
pub use compactions::{
    CompactionKind, CompactionRecord, CompactionTrigger, KeptToolResults, NewCompaction,
};
pub use console::{
    ConsoleStore, INVITE_LOCKOUT, INVITE_MAX_FAILURES, InviteFailure, OAuthFlow, OAuthIntent,
    PendingOAuth, WebSession,
};
pub use console_chat::{
    CONSOLE_CHANNEL_KIND, CONSOLE_DM_PREFIX, CONSOLE_SESSION_PREFIX, ConsoleEntry,
    ConsoleEntryKind, ConsoleEntryStatus, ConsoleThread, ConsoleThreadKind,
    MAX_CONSOLE_SESSION_NAME_CHARS, NewConsoleEntry,
};
pub use conversations::{Conversation, ConversationId, MessageRole, StoredMessage};
pub use credentials::DriveCredential;
pub use crypto::{CryptoError, MasterKey, SecretString};
pub use discord_connections::{
    ConnectionGuild, ConnectionStatus, DiscordConnection, DiscordConnectionStore,
    SHARED_CONNECTION, own_connection,
};
pub use drive::{
    DriveFile, DriveFileFilter, DriveFileQuery, DriveFileSource, DriveKindFilter, DriveSort,
};
pub use encryption_check::{DecryptCount, DecryptReport, EncryptedKind};
pub use github::{
    AgentGithubRepo, GithubConnection, GithubConnectionInfo, GithubOwnerType, GithubRepoInsert,
    MAX_AGENT_GITHUB_REPOS, RepoVisibility,
};
pub use images::{NewImage, StoredImage};
pub use inbound_events::{
    ClaimedInboundEvent, InboundEventStore, InboundOutcome, InboundSource, NewInboundEvent,
    PrunedInboundEvents, SkippedInboundEvents,
};
pub use line::{
    CreatedLineCode, DEFAULT_LINE_KEYWORD, GroupRedeem, KeywordError, LINE_CODE_ALPHABET,
    LINE_CODE_LEN, LINE_CODE_LOCKOUT, LINE_CODE_MAX_FAILURES, LINE_CODE_TTL,
    LINE_KEYWORD_MAX_CHARS, LineCodeKind, LineGroupClaim, LineIdentity, LinePushReason,
    LinePushSummary, LineTargetKind, NewLinePush, SkillEditMode, normalize_line_code,
    validate_line_keyword,
};
pub use line_events::{
    LineEventStore, NewLineEvent, PendingLineEvent, PrunedLineEvents, SkippedLineEvents,
};
pub use mfa::{
    CodeInput, ConfirmSetup, DisableBlocker, Guarded, MFA_CHALLENGE_TTL, MFA_LOCKOUT,
    MFA_MAX_FAILURES, MFA_SETUP_TTL, MfaChallenge, MfaStatus, MfaStore, RECOVERY_CODE_COUNT,
    ResetReport, Via,
};
pub use model_keys::{
    CredentialSource, KEY_REASON_AUTH_FAILED, KEY_REASON_QUOTA_EXHAUSTED, KeyCallOutcome,
    KeyProvider, KeyStatus, ModelKeyInfo, ModelKeySecret, NewModelKey, SourcedAgentUsage,
    UsageMeta, key_status_after,
};
pub use operator::{
    CreatedInvite, Invite, Membership, OperatorStore, Tenant, TenantEvent, TenantEventKind,
};
pub use operator::{INVITE_CREATOR_CLI, MAX_INVITE_NOTE_CHARS};
pub use operators::{GrantOutcome, OperatorAccessStore, PlatformOperator};
pub use proposals::{
    Decision, NewProposal, ProposalApply, ProposalFailure, ProposalId, ProposalKind,
    ProposalOrigin, ProposalPayload, ProposalStatus, ScheduleDraft, ScheduleProposal,
    ScheduleSnapshot,
};
pub use quota_ledger::{
    MAX_QUOTA_NOTE_CHARS, QuotaEntryKind, QuotaLedgerEntry, TopupBalance, month_label,
};
pub use runs::{
    NewRun, RUNS_PAGE_SIZE, RunRecord, RunResultKind, RunUsageRow, RunUsageTotals, RunWithUsage,
    RunsPage, TriggerKind,
};
pub use schedules::{
    ChangedBy, CheckFailure, DeliveryStatus, NewSchedule, RunStatus, Schedule, ScheduleAudit,
    ScheduleChecks, ScheduleId, ScheduleRun, ScheduleRunId, ScheduleUpdate,
};
pub use security_events::{
    EventDetail, GithubRefusal, GoogleService, LoginFailure, MemberRoleName, NewSecurityEvent,
    RateLimitScope, RevokeReason, SecurityEvent, SecurityEventFilter, SecurityEventKind,
    SecurityEventStore, SecurityLog,
};
pub use shared_bot::{BotMode, ClaimOutcome, DmWorkspaceError, GuildClaim};
pub use skill_revisions::{
    SKILL_REVISIONS_PAGE_SIZE, SkillChangeActor, SkillChangeVia, SkillChatSource, SkillRevision,
    SkillRevisionAction, SkillRevisionActor, SkillRevisionFilter, SkillRevisionId,
    SkillRevisionPage,
};
pub use skills::{
    MAX_SKILL_BODY_CHARS, MAX_SKILL_DESCRIPTION_CHARS, MAX_SKILL_NAME_CHARS,
    MAX_SKILL_REVISIONS_PER_SKILL, MAX_SKILL_SOURCE_EXCERPT_CHARS, MAX_SKILLS_PER_AGENT, Skill,
    SkillDraft, SkillError, SkillId, SkillIndexEntry, SkillWrite, skill_name_key,
    validate_skill_draft,
};
pub use tenant::{AdminRole, BotInfo, BotStatus, DeletedTenant, Member, NewBot, TenantStore};
pub use usage::{
    AgentUsage, CallKind, ImageTokens, TokenCounts, UnitPrices, UsageRecord, UsageSummary,
};

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("database migration failed: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    /// A stored value could not be interpreted (e.g. an invalid agent id).
    #[error("corrupt stored data: {0}")]
    Corrupt(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// The referenced row does not exist in the caller's scope (or is no
    /// longer usable, e.g. a superseded conversation). Rows of other tenants
    /// are reported exactly like missing ones.
    #[error("not found: {0}")]
    NotFound(String),
    /// The write would violate a uniqueness rule (e.g. a second active
    /// conversation for the same key).
    #[error("conflict: {0}")]
    Conflict(String),
    /// Another agent of the same tenant already uses this slug.
    #[error("an agent with id `{0}` already exists")]
    SlugTaken(AgentId),
    /// The bot is already registered, in this or another tenant. The error
    /// deliberately does not say which tenant.
    #[error("this Discord bot is already registered")]
    BotAlreadyRegistered,
    /// The change would leave the tenant without an owner.
    #[error("a tenant must keep at least one owner")]
    LastOwner,
    /// The member's billing account pays for the tenant: another owner must
    /// take over paying before it can be removed or demoted
    /// (billing-accounts).
    #[error("this member pays for the workspace; another owner must take over paying first")]
    PayingMember,
    /// The invite code is unknown, already used or expired (deliberately
    /// indistinguishable).
    #[error("the invite code is invalid, already used or expired")]
    InvalidInvite,
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    /// [`Store::open_existing`]: the database lacks migrations this binary
    /// needs.
    #[error("database schema is at migration {found}, need at least {required}")]
    SchemaTooOld { found: i64, required: i64 },
}

/// The oldest migration [`Store::open_existing`] accepts: the one that
/// created `inbound_events` and `discord_connections`.
pub const REQUIRED_MIGRATION: i64 = 31;

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

/// Starts a write transaction with `BEGIN IMMEDIATE` (store-write-locks).
///
/// Every transaction in this crate goes through here. A plain
/// `pool.begin()` is DEFERRED: its first read takes only a read lock, and the
/// later upgrade to a write lock fails at once with SQLITE_BUSY ("database is
/// locked") when another connection committed in between; `busy_timeout`
/// does not apply to that upgrade. IMMEDIATE takes the write lock at the
/// start, so a busy database is waited for (up to `busy_timeout`) instead.
///
/// Do not query the pool on another connection while the returned
/// transaction is open: under `open_in_memory` (one connection) that waits
/// for the pool's acquire timeout, and on a file database a second writer
/// would wait for this one. `tests/no_deferred_transactions.rs` keeps
/// `.begin()` out of the crate.
pub(crate) async fn begin_write(
    pool: &SqlitePool,
) -> std::result::Result<sqlx::Transaction<'static, sqlx::Sqlite>, sqlx::Error> {
    pool.begin_with("BEGIN IMMEDIATE").await
}

/// Handle to the platform database. Cheap to clone.
///
/// Holds no tenant scope: use [`Store::tenant`] for tenant data and
/// [`Store::operator`] for cross-tenant operations.
#[derive(Debug, Clone)]
pub struct Store {
    pool: SqlitePool,
}

impl Store {
    /// Opens (creating if missing) the database file at `path`, enables WAL
    /// and foreign keys, and applies pending migrations.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new().connect_with(options).await?;
        Self::init(pool).await
    }

    /// Opens an existing database without applying migrations (the
    /// ingress, inbound-ingress-split D10). Fails with
    /// [`StoreError::SchemaTooOld`] when the newest applied migration is
    /// older than [`REQUIRED_MIGRATION`]; the caller retries later (the
    /// worker applies migrations).
    pub async fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(false)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new().connect_with(options).await?;
        let found = applied_migration(&pool).await?;
        if found < REQUIRED_MIGRATION {
            pool.close().await;
            return Err(StoreError::SchemaTooOld {
                found,
                required: REQUIRED_MIGRATION,
            });
        }
        Ok(Self { pool })
    }

    /// Opens a fresh private in-memory database (for tests).
    pub async fn open_in_memory() -> Result<Self> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")?.foreign_keys(true);
        // Each in-memory connection is its own database, so keep exactly one
        // connection alive for the lifetime of the pool.
        let pool = SqlitePoolOptions::new()
            .min_connections(1)
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(options)
            .await?;
        Self::init(pool).await
    }

    async fn init(pool: SqlitePool) -> Result<Self> {
        MIGRATOR.run(&pool).await?;
        Ok(Self { pool })
    }

    /// The data of one tenant. Creating the view does not touch the
    /// database; reads of an unknown tenant are empty and writes fail.
    pub fn tenant(&self, tenant_id: TenantId) -> TenantStore {
        TenantStore::new(self.pool.clone(), tenant_id)
    }

    /// Cross-tenant operations for the operator CLI and console login only.
    pub fn operator(&self) -> OperatorStore {
        OperatorStore::new(self.pool.clone())
    }

    /// Console sign-in state (sessions, OAuth states, invite lockout).
    pub fn console(&self) -> ConsoleStore {
        ConsoleStore::new(self.pool.clone())
    }

    /// Accounts (persons) and their Discord and LINE identities.
    pub fn accounts(&self) -> AccountStore {
        AccountStore::new(self.pool.clone())
    }

    /// Billing accounts: payers, cycles and top-ups (billing-accounts).
    pub fn billing(&self) -> BillingStore {
        BillingStore::new(self.pool.clone())
    }

    /// Console two-factor authentication of persons (console-totp-2fa).
    pub fn mfa(&self) -> MfaStore {
        MfaStore::new(self.pool.clone())
    }

    /// Platform operators (console-operator-tools).
    pub fn operators(&self) -> OperatorAccessStore {
        OperatorAccessStore::new(self.pool.clone())
    }

    /// Security event log (security-hardening D6).
    pub fn security_events(&self) -> SecurityEventStore {
        SecurityEventStore::new(self.pool.clone())
    }

    /// Underlying pool, for crate-internal tests that inspect raw rows.
    #[cfg(test)]
    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}

/// The newest successfully applied migration version, 0 when none (or the
/// migrations table does not exist yet).
async fn applied_migration(pool: &SqlitePool) -> Result<i64> {
    let has_table: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_one(pool)
    .await?;
    if has_table == 0 {
        return Ok(0);
    }
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations WHERE success = 1",
    )
    .fetch_one(pool)
    .await?)
}

/// Normalizes a timestamp before storing or comparing it: whole seconds in
/// UTC give a fixed-width text encoding whose string order is time order.
pub(crate) fn ts(t: DateTime<Utc>) -> DateTime<Utc> {
    t.trunc_subsecs(0)
}

pub(crate) fn now() -> DateTime<Utc> {
    ts(Utc::now())
}

pub(crate) fn parse_agent_id(raw: String) -> Result<AgentId> {
    AgentId::new(raw).map_err(|e| StoreError::Corrupt(e.to_string()))
}

pub(crate) fn parse_agent_key(raw: &str) -> Result<AgentKey> {
    raw.parse()
        .map_err(|e: agents_core::InvalidUuidId| StoreError::Corrupt(e.to_string()))
}

pub(crate) fn parse_tenant_id(raw: &str) -> Result<TenantId> {
    raw.parse()
        .map_err(|e: agents_core::InvalidUuidId| StoreError::Corrupt(e.to_string()))
}

pub(crate) fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.is_unique_violation())
}

pub(crate) fn is_foreign_key_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.is_foreign_key_violation())
}

/// Whether a unique violation was raised by a constraint on `column`
/// (SQLite reports e.g. `UNIQUE constraint failed: agents.tenant_id, agents.slug`).
pub(crate) fn unique_violation_on(err: &sqlx::Error, column: &str) -> bool {
    match err {
        sqlx::Error::Database(db) if db.is_unique_violation() => db.message().contains(column),
        _ => false,
    }
}

#[cfg(test)]
pub(crate) mod test_util {
    /// The embedded migrations up to and including `version`, to build a
    /// database as an older binary left it.
    pub(crate) fn migrator_up_to(version: i64) -> sqlx::migrate::Migrator {
        sqlx::migrate::Migrator {
            migrations: std::borrow::Cow::Owned(
                super::MIGRATOR
                    .migrations
                    .iter()
                    .filter(|m| m.version <= version)
                    .cloned()
                    .collect(),
            ),
            ..sqlx::migrate::Migrator::DEFAULT
        }
    }

    use agents_core::agent::Effort;
    use agents_core::sandbox::NetworkMode;

    use super::*;

    pub(crate) fn definition(slug: &str) -> AgentDefinition {
        AgentDefinition {
            slug: AgentId::new(slug).unwrap(),
            name: slug.to_owned(),
            model: "claude-test".into(),
            effort: Effort::default(),
            network: NetworkMode::default(),
            instructions: String::new(),
            connectors: vec![],
            resources: None,
            disabled: false,
        }
    }

    /// A fresh store with one tenant (owner `owner`) and one agent `slug`.
    pub(crate) async fn agent(slug: &str) -> (Store, AgentStore) {
        let store = Store::open_in_memory().await.unwrap();
        let tenant = store.operator().create_tenant("t", "owner").await.unwrap();
        let ts = store.tenant(tenant.id);
        let record = ts.create_agent(definition(slug)).await.unwrap();
        let agent = ts.agent(record.key).await.unwrap();
        (store, agent)
    }
}

#[cfg(test)]
mod tests {
    use super::test_util::migrator_up_to;
    use super::*;

    #[tokio::test]
    async fn migrations_apply_on_empty_in_memory_db() {
        let store = Store::open_in_memory().await.unwrap();
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name NOT LIKE '\\_%' ESCAPE '\\' AND name NOT LIKE 'sqlite%' ORDER BY name",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(
            tables,
            [
                "agent_calendars",
                "agent_github_repos",
                "agent_skills",
                "agents",
                "billing_accounts",
                "billing_cycles",
                "billing_quota_ledger",
                "calendar_credentials",
                "channel_bindings",
                "console_entries",
                "console_threads",
                "console_users",
                "conversation_compactions",
                "conversations",
                "data_upgrades",
                "discord_connections",
                "drive_credentials",
                "drive_files",
                "github_connections",
                "identities",
                "inbound_events",
                "invite_attempts",
                "invites",
                "line_code_attempts",
                "line_codes",
                "line_group_claims",
                "line_group_departures",
                "line_identities",
                "line_push_usage",
                "line_tenant_settings",
                "line_webhook_events",
                "message_images",
                "messages",
                "mfa_challenges",
                "model_usage",
                "oauth_states",
                "person_dm_workspace",
                "person_mfa_failures",
                "person_recovery_codes",
                "person_totp",
                "persons",
                "platform_operators",
                "runs",
                "schedule_proposals",
                "schedule_runs",
                "schedules",
                "security_events",
                "shared_guild_claims",
                "shared_guild_departures",
                "skill_proposals",
                "skill_revisions",
                "tenant_admin_roles",
                "tenant_bots",
                "tenant_events",
                "tenant_guilds",
                "tenant_members",
                "tenant_model_keys",
                "tenant_quota_ledger",
                "tenants",
                "user_dm_workspace",
                "web_sessions",
            ]
        );
    }

    #[tokio::test]
    async fn open_creates_file_with_wal_and_is_reopenable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.db");
        let store = Store::open(&path).await.unwrap();
        assert!(path.exists());
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(fk, 1);
        drop(store);
        // Re-applying migrations on an up-to-date database is a no-op.
        Store::open(&path).await.unwrap();
    }

    #[tokio::test]
    async fn open_existing_requires_migrated_database() {
        let dir = tempfile::tempdir().unwrap();

        // Missing file: not created.
        let missing = dir.path().join("missing.db");
        assert!(Store::open_existing(&missing).await.is_err());
        assert!(!missing.exists());

        // An existing but never migrated database.
        let empty = dir.path().join("empty.db");
        let options = SqliteConnectOptions::new()
            .filename(&empty)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .connect_with(options)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE unrelated (x INTEGER)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        match Store::open_existing(&empty).await {
            Err(StoreError::SchemaTooOld { found, required }) => {
                assert_eq!(found, 0);
                assert_eq!(required, REQUIRED_MIGRATION);
            }
            other => panic!("expected SchemaTooOld, got {other:?}"),
        }
        // Nothing was migrated by the attempt.
        let pool = SqlitePoolOptions::new()
            .connect_with(SqliteConnectOptions::new().filename(&empty))
            .await
            .unwrap();
        let tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('_sqlx_migrations', 'tenants')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(tables, 0);
        pool.close().await;

        // Migrated only up to 29.
        let old = dir.path().join("old.db");
        let pool = SqlitePoolOptions::new()
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&old)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        migrator_up_to(REQUIRED_MIGRATION - 1)
            .run(&pool)
            .await
            .unwrap();
        pool.close().await;
        match Store::open_existing(&old).await {
            Err(StoreError::SchemaTooOld { found, required }) => {
                // The newest migration before it (version numbers may skip).
                assert!(found > 0 && found < REQUIRED_MIGRATION);
                assert_eq!(required, REQUIRED_MIGRATION);
            }
            other => panic!("expected SchemaTooOld, got {other:?}"),
        }

        // Once the worker migrated it, it opens (WAL, foreign keys).
        drop(Store::open(&old).await.unwrap());
        let store = Store::open_existing(&old).await.unwrap();
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(fk, 1);
        store.inbound_events();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM inbound_events")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn every_tenant_owned_table_has_tenant_id() {
        let store = Store::open_in_memory().await.unwrap();
        let not_null = |table: &'static str, column: &'static str| {
            let pool = store.pool().clone();
            async move {
                let n: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM pragma_table_info(?) WHERE name = ? AND \"notnull\" = 1",
                )
                .bind(table)
                .bind(column)
                .fetch_one(&pool)
                .await
                .unwrap();
                n == 1
            }
        };
        for table in [
            "tenant_members",
            "agents",
            "tenant_bots",
            "tenant_guilds",
            "tenant_admin_roles",
            "tenant_events",
            "channel_bindings",
            "schedules",
            "schedule_runs",
            "schedule_proposals",
            "agent_skills",
            "skill_proposals",
            "skill_revisions",
            "drive_credentials",
            "drive_files",
            "calendar_credentials",
            "agent_calendars",
            "github_connections",
            "agent_github_repos",
            "conversations",
            "messages",
            "model_usage",
            "line_group_claims",
            "line_identities",
            "line_codes",
            "line_push_usage",
        ] {
            assert!(
                not_null(table, "tenant_id").await,
                "{table} must have a NOT NULL tenant_id"
            );
        }
        for table in [
            "channel_bindings",
            "schedules",
            "schedule_runs",
            "schedule_proposals",
            "agent_skills",
            "skill_proposals",
            "skill_revisions",
            "drive_credentials",
            "drive_files",
            "calendar_credentials",
            "agent_calendars",
            "github_connections",
            "agent_github_repos",
            "conversations",
            "messages",
            "model_usage",
        ] {
            assert!(
                not_null(table, "agent_key").await,
                "{table} must have a NOT NULL agent_key"
            );
        }
    }

    #[tokio::test]
    async fn model_usage_has_no_foreign_keys_and_no_content_columns() {
        let store = Store::open_in_memory().await.unwrap();
        let fks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_list(?)")
            .bind("model_usage")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(fks, 0);
        let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
            .bind("model_usage")
            .fetch_all(store.pool())
            .await
            .unwrap();
        assert_eq!(
            columns,
            [
                "id",
                "created_at",
                "tenant_id",
                "agent_key",
                "conversation_id",
                "run_id",
                "provider",
                "model",
                "input_tokens",
                "output_tokens",
                "cache_creation_tokens",
                "cache_read_tokens",
                "cost_micros",
                // Identifier snapshot (design D13), not content.
                "agent_slug",
                // Credential source and priced flag (tenant-byok-providers D7).
                "credential_source",
                "priced",
                // Ordinary turn vs. compaction call (conversation-compaction D4).
                "call_kind",
                // Image token breakdown (image-generation D7), counts only.
                "image_input_tokens",
                "image_output_tokens",
                // The paying billing account (billing-accounts D5).
                "billing_account_id",
            ]
        );
    }
}
