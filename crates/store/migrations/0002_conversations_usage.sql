-- Platform tool loop: conversation history and model usage metering.
-- Additive only: the legacy `sessions` table is kept but no longer read by the
-- tool loop (CLI sessions cannot be converted into message history).

-- A conversation (e.g. a Discord thread) of one agent. At most one
-- conversation per (agent_id, channel_kind, conversation_key) is active; a
-- superseded one (context lost, channel rebound) is kept for audit only.
CREATE TABLE conversations (
    id               TEXT NOT NULL PRIMARY KEY, -- hyphenated UUID
    agent_id         TEXT NOT NULL,
    channel_kind     TEXT NOT NULL,
    conversation_key TEXT NOT NULL,
    created_at       TEXT NOT NULL,
    superseded_at    TEXT,
    -- Lets messages reference (id, agent_id) so a message can never point at
    -- another agent's conversation.
    UNIQUE (id, agent_id)
);
CREATE UNIQUE INDEX conversations_active
    ON conversations (agent_id, channel_kind, conversation_key)
    WHERE superseded_at IS NULL;

-- Append-only message history. The access layer only ever INSERTs; rows are
-- never updated or deleted. `content_json` is the exact serialized Messages
-- API content (including thinking blocks and their signatures).
CREATE TABLE messages (
    conversation_id TEXT    NOT NULL REFERENCES conversations (id),
    seq             INTEGER NOT NULL CHECK (seq >= 1),
    role            TEXT    NOT NULL CHECK (role IN ('user', 'assistant')),
    content_json    TEXT    NOT NULL,
    created_at      TEXT    NOT NULL,
    PRIMARY KEY (conversation_id, seq)
);

-- One row per model call that produced a response. Metering fields only:
-- there are deliberately no prompt, reply or tool-result columns.
CREATE TABLE model_usage (
    id                    INTEGER NOT NULL PRIMARY KEY,
    created_at            TEXT    NOT NULL,
    agent_id              TEXT    NOT NULL,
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
CREATE INDEX model_usage_agent_time ON model_usage (agent_id, created_at);
