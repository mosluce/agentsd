-- Hosted multi-tenancy (multi-tenancy design D2).
--
-- BREAKING: existing data is development data only, so the single-tenant
-- tables are dropped instead of migrated (including the legacy CLI
-- `sessions` table). Every tenant-owned table now carries `tenant_id NOT
-- NULL`; agent-owned tables also carry `agent_key`, and composite foreign
-- keys to `agents (tenant_id, agent_key)` make it impossible to attach a row
-- of one tenant to another tenant's agent. Deleting a tenant or an agent
-- cascades to everything it owns except `model_usage`, which deliberately
-- has no foreign keys so usage history survives deletion.
--
-- Ids are lowercase hyphenated UUID text unless noted. Timestamps are
-- RFC 3339 UTC text truncated to whole seconds, so lexicographic order
-- equals chronological order.

DROP TABLE IF EXISTS messages;
DROP TABLE IF EXISTS conversations;
DROP TABLE IF EXISTS schedule_runs;
DROP TABLE IF EXISTS schedules;
DROP TABLE IF EXISTS drive_files;
DROP TABLE IF EXISTS drive_credentials;
DROP TABLE IF EXISTS channel_bindings;
DROP TABLE IF EXISTS sessions;
DROP TABLE IF EXISTS model_usage;

-- ---------------------------------------------------------------------------
-- Tenants and console access
-- ---------------------------------------------------------------------------

CREATE TABLE tenants (
    id                   TEXT    NOT NULL PRIMARY KEY,
    name                 TEXT    NOT NULL,
    status               TEXT    NOT NULL DEFAULT 'active'
                                 CHECK (status IN ('active', 'suspended', 'deleting')),
    -- NULL: the platform default applies.
    monthly_quota_micros INTEGER CHECK (monthly_quota_micros >= 0),
    -- NULL: the platform default applies.
    max_concurrent_runs  INTEGER CHECK (max_concurrent_runs >= 1),
    created_at           TEXT    NOT NULL,
    updated_at           TEXT    NOT NULL
);

-- Console members, identified by Discord user id.
CREATE TABLE tenant_members (
    tenant_id  TEXT NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    user_id    TEXT NOT NULL,
    role       TEXT NOT NULL CHECK (role IN ('owner', 'admin')),
    created_at TEXT NOT NULL,
    PRIMARY KEY (tenant_id, user_id)
);
CREATE INDEX tenant_members_user ON tenant_members (user_id);

-- One-time invite codes. Only the SHA-256 of the code is stored; the
-- plaintext is shown to the operator once.
CREATE TABLE invites (
    id         INTEGER NOT NULL PRIMARY KEY,
    code_hash  BLOB    NOT NULL UNIQUE,
    created_at TEXT    NOT NULL,
    expires_at TEXT,
    used_at    TEXT,
    used_by    TEXT,
    -- The tenant created with the invite. No foreign key: the record of the
    -- redemption outlives the tenant.
    tenant_id  TEXT
);

-- Console sessions. Only the SHA-256 of the session id (the cookie value)
-- is stored.
CREATE TABLE web_sessions (
    id_hash      BLOB NOT NULL PRIMARY KEY,
    user_id      TEXT NOT NULL,
    csrf_token   TEXT NOT NULL,
    created_at   TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    expires_at   TEXT NOT NULL
);
CREATE INDEX web_sessions_user ON web_sessions (user_id);

-- Pending Discord OAuth logins: single-use state (hashed) bound to a
-- short-lived pre-session cookie (hashed).
CREATE TABLE oauth_states (
    state_hash   BLOB NOT NULL PRIMARY KEY,
    binding_hash BLOB NOT NULL,
    created_at   TEXT NOT NULL,
    expires_at   TEXT NOT NULL
);

-- ---------------------------------------------------------------------------
-- Tenant configuration
-- ---------------------------------------------------------------------------

-- Agent definitions. `agent_key` is the internal identity (directory name,
-- foreign key); `slug` is the tenant-local id users see.
CREATE TABLE agents (
    agent_key    TEXT    NOT NULL PRIMARY KEY,
    tenant_id    TEXT    NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    slug         TEXT    NOT NULL,
    name         TEXT    NOT NULL,
    model        TEXT    NOT NULL,
    effort       TEXT    NOT NULL,
    network      TEXT    NOT NULL,
    instructions TEXT    NOT NULL,
    connectors   TEXT    NOT NULL DEFAULT '[]', -- JSON array of connector ids
    resources    TEXT,                          -- JSON; NULL = platform default
    disabled     INTEGER NOT NULL DEFAULT 0 CHECK (disabled IN (0, 1)),
    created_at   TEXT    NOT NULL,
    updated_at   TEXT    NOT NULL,
    UNIQUE (tenant_id, slug),
    -- Target of the composite foreign keys below.
    UNIQUE (tenant_id, agent_key)
);

-- The tenant's own Discord bot. The token is AES-256-GCM ciphertext under
-- the platform master key; a bot can be registered in one tenant only.
CREATE TABLE tenant_bots (
    tenant_id       TEXT NOT NULL PRIMARY KEY REFERENCES tenants (id) ON DELETE CASCADE,
    application_id  TEXT NOT NULL,
    bot_user_id     TEXT NOT NULL UNIQUE,
    bot_name        TEXT NOT NULL,
    encrypted_token BLOB NOT NULL,
    -- Last four characters of the token, for the masked display only.
    token_last4     TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'invalid')),
    updated_at      TEXT NOT NULL
);

-- Discord guilds the tenant's bot serves.
CREATE TABLE tenant_guilds (
    tenant_id TEXT NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    guild_id  TEXT NOT NULL,
    added_at  TEXT NOT NULL,
    PRIMARY KEY (tenant_id, guild_id)
);

-- Discord roles whose members may run the management commands.
CREATE TABLE tenant_admin_roles (
    tenant_id TEXT NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    guild_id  TEXT NOT NULL,
    role_id   TEXT NOT NULL,
    added_at  TEXT NOT NULL,
    PRIMARY KEY (tenant_id, guild_id, role_id)
);

-- Change notifications from the operator CLI to the running daemon (design
-- D8), read by cursor (`id`). No foreign key: `deleted` events outlive the
-- tenant.
CREATE TABLE tenant_events (
    id         INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    tenant_id  TEXT    NOT NULL,
    kind       TEXT    NOT NULL,
    created_at TEXT    NOT NULL
);

-- ---------------------------------------------------------------------------
-- Tenant- and agent-owned data
-- ---------------------------------------------------------------------------

-- A channel is bound to at most one agent per tenant (two tenants' bots may
-- share a channel).
CREATE TABLE channel_bindings (
    tenant_id    TEXT NOT NULL,
    channel_kind TEXT NOT NULL,
    channel_key  TEXT NOT NULL,
    agent_key    TEXT NOT NULL,
    bound_by     TEXT NOT NULL,
    bound_at     TEXT NOT NULL,
    PRIMARY KEY (tenant_id, channel_kind, channel_key),
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);
CREATE INDEX channel_bindings_agent ON channel_bindings (tenant_id, agent_key);

CREATE TABLE schedules (
    id           BLOB    NOT NULL PRIMARY KEY,
    tenant_id    TEXT    NOT NULL,
    agent_key    TEXT    NOT NULL,
    cron         TEXT    NOT NULL,
    timezone     TEXT    NOT NULL,
    prompt       TEXT    NOT NULL,
    channel_kind TEXT    NOT NULL,
    channel_key  TEXT    NOT NULL,
    paused       INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0, 1)),
    next_run_at  TEXT    NOT NULL,
    created_by   TEXT    NOT NULL,
    created_at   TEXT    NOT NULL,
    UNIQUE (id, tenant_id, agent_key),
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);
CREATE INDEX schedules_agent_due ON schedules (tenant_id, agent_key, paused, next_run_at);

CREATE TABLE schedule_runs (
    id          BLOB NOT NULL PRIMARY KEY,
    schedule_id BLOB NOT NULL,
    tenant_id   TEXT NOT NULL,
    agent_key   TEXT NOT NULL,
    started_at  TEXT NOT NULL,
    finished_at TEXT,
    status      TEXT NOT NULL CHECK (status IN ('running', 'succeeded', 'failed', 'skipped')),
    detail      TEXT NOT NULL DEFAULT '',
    FOREIGN KEY (schedule_id, tenant_id, agent_key)
        REFERENCES schedules (id, tenant_id, agent_key) ON DELETE CASCADE
);
CREATE INDEX schedule_runs_schedule ON schedule_runs (tenant_id, agent_key, schedule_id, finished_at);

-- Google Drive OAuth credential of an agent; the refresh token is only ever
-- stored as AES-256-GCM ciphertext.
CREATE TABLE drive_credentials (
    agent_key               TEXT NOT NULL PRIMARY KEY,
    tenant_id               TEXT NOT NULL,
    encrypted_refresh_token BLOB NOT NULL,
    scopes                  TEXT NOT NULL,
    created_at              TEXT NOT NULL,
    updated_at              TEXT NOT NULL,
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);

-- Drive files an agent may access.
CREATE TABLE drive_files (
    tenant_id TEXT NOT NULL,
    agent_key TEXT NOT NULL,
    file_id   TEXT NOT NULL,
    name      TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    source    TEXT NOT NULL CHECK (source IN ('picked', 'created')),
    added_at  TEXT NOT NULL,
    PRIMARY KEY (agent_key, file_id),
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);

-- At most one active conversation per (agent, channel kind, conversation
-- key); superseded ones are kept until the agent is deleted.
CREATE TABLE conversations (
    id               TEXT NOT NULL PRIMARY KEY,
    tenant_id        TEXT NOT NULL,
    agent_key        TEXT NOT NULL,
    channel_kind     TEXT NOT NULL,
    conversation_key TEXT NOT NULL,
    created_at       TEXT NOT NULL,
    superseded_at    TEXT,
    UNIQUE (id, tenant_id, agent_key),
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);
CREATE UNIQUE INDEX conversations_active
    ON conversations (agent_key, channel_kind, conversation_key)
    WHERE superseded_at IS NULL;

-- Append-only message history (the access layer only INSERTs).
CREATE TABLE messages (
    conversation_id TEXT    NOT NULL,
    tenant_id       TEXT    NOT NULL,
    agent_key       TEXT    NOT NULL,
    seq             INTEGER NOT NULL CHECK (seq >= 1),
    role            TEXT    NOT NULL CHECK (role IN ('user', 'assistant')),
    content_json    TEXT    NOT NULL,
    created_at      TEXT    NOT NULL,
    PRIMARY KEY (conversation_id, seq),
    FOREIGN KEY (conversation_id, tenant_id, agent_key)
        REFERENCES conversations (id, tenant_id, agent_key) ON DELETE CASCADE
);

-- One row per model call. Metering fields only: no prompt, reply or tool
-- content, and no foreign keys, so the history survives deleting the agent
-- or the tenant (the operator still reconciles it).
CREATE TABLE model_usage (
    id                    INTEGER NOT NULL PRIMARY KEY,
    created_at            TEXT    NOT NULL,
    tenant_id             TEXT    NOT NULL,
    agent_key             TEXT    NOT NULL,
    conversation_id       TEXT,
    run_id                TEXT    NOT NULL,
    provider              TEXT    NOT NULL,
    model                 TEXT    NOT NULL,
    input_tokens          INTEGER NOT NULL CHECK (input_tokens >= 0),
    output_tokens         INTEGER NOT NULL CHECK (output_tokens >= 0),
    cache_creation_tokens INTEGER NOT NULL CHECK (cache_creation_tokens >= 0),
    cache_read_tokens     INTEGER NOT NULL CHECK (cache_read_tokens >= 0),
    cost_micros           INTEGER NOT NULL CHECK (cost_micros >= 0)
);
CREATE INDEX model_usage_tenant_time ON model_usage (tenant_id, created_at);
CREATE INDEX model_usage_agent_time ON model_usage (tenant_id, agent_key, created_at);
