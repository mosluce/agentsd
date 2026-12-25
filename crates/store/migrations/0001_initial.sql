-- Initial schema. Every agent-owned table carries `agent_id`; the Rust access
-- layer always filters on it. Timestamps are RFC 3339 UTC text truncated to
-- whole seconds, so lexicographic order equals chronological order.

-- A channel (e.g. a Discord text channel) is bound to at most one agent.
CREATE TABLE channel_bindings (
    channel_kind TEXT NOT NULL,
    channel_key  TEXT NOT NULL,
    agent_id     TEXT NOT NULL,
    bound_by     TEXT NOT NULL,
    bound_at     TEXT NOT NULL,
    PRIMARY KEY (channel_kind, channel_key)
);
CREATE INDEX channel_bindings_agent ON channel_bindings (agent_id);

-- Maps a conversation (e.g. a Discord thread) to the CLI session id.
CREATE TABLE sessions (
    agent_id         TEXT NOT NULL,
    channel_kind     TEXT NOT NULL,
    conversation_key TEXT NOT NULL,
    session_id       BLOB NOT NULL,
    updated_at       TEXT NOT NULL,
    PRIMARY KEY (agent_id, channel_kind, conversation_key)
);

CREATE TABLE schedules (
    id           BLOB    NOT NULL PRIMARY KEY,
    agent_id     TEXT    NOT NULL,
    cron         TEXT    NOT NULL,
    timezone     TEXT    NOT NULL,
    prompt       TEXT    NOT NULL,
    channel_kind TEXT    NOT NULL,
    channel_key  TEXT    NOT NULL,
    paused       INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0, 1)),
    next_run_at  TEXT    NOT NULL,
    created_by   TEXT    NOT NULL,
    created_at   TEXT    NOT NULL,
    -- Lets schedule_runs reference (id, agent_id) so a run can never point at
    -- another agent's schedule.
    UNIQUE (id, agent_id)
);
CREATE INDEX schedules_agent_due ON schedules (agent_id, paused, next_run_at);

CREATE TABLE schedule_runs (
    id          BLOB NOT NULL PRIMARY KEY,
    schedule_id BLOB NOT NULL,
    agent_id    TEXT NOT NULL,
    started_at  TEXT NOT NULL,
    finished_at TEXT,
    status      TEXT NOT NULL CHECK (status IN ('running', 'succeeded', 'failed', 'skipped')),
    detail      TEXT NOT NULL DEFAULT '',
    FOREIGN KEY (schedule_id, agent_id) REFERENCES schedules (id, agent_id) ON DELETE CASCADE
);
CREATE INDEX schedule_runs_schedule ON schedule_runs (agent_id, schedule_id, finished_at);

-- Google Drive OAuth credential. The refresh token is only ever stored as
-- AES-256-GCM ciphertext (nonce || ciphertext || tag).
CREATE TABLE drive_credentials (
    agent_id                TEXT NOT NULL PRIMARY KEY,
    encrypted_refresh_token BLOB NOT NULL,
    scopes                  TEXT NOT NULL,
    created_at              TEXT NOT NULL,
    updated_at              TEXT NOT NULL
);

-- Drive files an agent may access (picked by a user or created by the agent).
CREATE TABLE drive_files (
    agent_id  TEXT NOT NULL,
    file_id   TEXT NOT NULL,
    name      TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    source    TEXT NOT NULL CHECK (source IN ('picked', 'created')),
    added_at  TEXT NOT NULL,
    PRIMARY KEY (agent_id, file_id)
);
