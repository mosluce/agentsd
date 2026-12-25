-- console-webchat D3, D10: the console chat (member DMs and shared sessions)
-- and the channel kind of schedule proposals.
--
-- Purely additive. An older binary ignores the new tables and column; the
-- `channel_bindings` rows of console sessions are then bindings of a channel
-- kind it does not support (messages and deliveries to them just fail).

-- One console conversation: a member's DM with one agent (`d_…`) or a shared
-- session bound to one agent (`s_…`). The id is also the conversation key of
-- the agent's model history (`conversations.conversation_key`, channel kind
-- `console`); a session additionally has a `channel_bindings` row keyed by
-- its id. Deleting the agent (or the tenant) deletes its threads.
CREATE TABLE console_threads (
    id         TEXT    NOT NULL PRIMARY KEY,
    tenant_id  TEXT    NOT NULL,
    agent_key  TEXT    NOT NULL,
    kind       TEXT    NOT NULL CHECK (kind IN ('dm', 'session')),
    -- The DM's member (a person id); NULL for sessions.
    person_id  TEXT,
    -- The session's name; NULL for DMs.
    name       TEXT,
    -- Person id of the member who created it.
    created_by TEXT    NOT NULL,
    created_at TEXT    NOT NULL,
    -- The seq the next entry gets.
    next_seq   INTEGER NOT NULL DEFAULT 1 CHECK (next_seq >= 1),
    CHECK ((kind = 'dm' AND person_id IS NOT NULL AND name IS NULL)
        OR (kind = 'session' AND person_id IS NULL AND name IS NOT NULL)),
    UNIQUE (id, tenant_id),
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);
CREATE UNIQUE INDEX console_threads_dm
    ON console_threads (tenant_id, person_id, agent_key) WHERE kind = 'dm';
CREATE INDEX console_threads_by_tenant ON console_threads (tenant_id, kind);

-- What the members see in a thread (the transcript), separate from the
-- agent's model history: members' messages (also those that did not
-- trigger the agent or were refused), replies, platform notices, scheduled
-- results, proposal notices and new-conversation dividers. Only ever shown
-- on the console's Chat page. `seq` is also the SSE event id.
CREATE TABLE console_entries (
    thread_id     TEXT    NOT NULL,
    tenant_id     TEXT    NOT NULL,
    seq           INTEGER NOT NULL CHECK (seq >= 1),
    kind          TEXT    NOT NULL
                  CHECK (kind IN ('human', 'reply', 'notice', 'schedule', 'proposal', 'divider')),
    -- The member who wrote a `human` entry (person id) and their display
    -- name at the time, kept when they leave the workspace.
    author_person TEXT,
    author_name   TEXT,
    text          TEXT    NOT NULL,
    -- Whether a `human` entry triggered a run.
    triggered     INTEGER NOT NULL DEFAULT 0 CHECK (triggered IN (0, 1)),
    -- Processing state of a triggering entry.
    status        TEXT    CHECK (status IS NULL OR status IN ('working', 'done', 'failed')),
    created_at    TEXT    NOT NULL,
    PRIMARY KEY (thread_id, seq),
    FOREIGN KEY (thread_id, tenant_id) REFERENCES console_threads (id, tenant_id) ON DELETE CASCADE
);
CREATE INDEX console_entries_working ON console_entries (created_at) WHERE status = 'working';

-- The channel kind of the conversation a proposal was made in. NULL for
-- proposals made before this migration: their kind is told from the ids as
-- before.
ALTER TABLE schedule_proposals ADD COLUMN origin_channel_kind TEXT;
