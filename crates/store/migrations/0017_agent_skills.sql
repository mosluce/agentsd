-- Agent skills (agent-skills design D1).
--
-- * `agents.skill_proposals_enabled`: whether chat runs of the agent get the
--   `skill_propose` tool (on by default, also for existing agents).
-- * `agent_skills`: rules and procedures an agent applies in every one of
--   its conversations and scheduled runs. `name_key` is the normalized name
--   (trimmed, lowercase): names are unique per agent, ignoring case.
--   `updated_by` is the Discord user id of whoever last changed the skill
--   (an owner, directly or by approving a proposal).
-- * `skill_proposals`: changes to an agent's skills requested from a chat,
--   which take effect only once a tenant owner approves them. The payload
--   is JSON with the proposed skill (`draft`), for update and delete a
--   snapshot of the target at proposal time (`before`), and the owner's
--   edited version if the owner changed it before approving (`edited`).
--   `target_skill_id` has no foreign key: the record of a proposal outlives
--   the skill it was about. `source_excerpt` is the start of the message
--   that triggered the proposal (tenant data; never copied to the security
--   log).
--
-- Both tables are deleted with their agent (and so with their tenant).

ALTER TABLE agents ADD COLUMN skill_proposals_enabled INTEGER NOT NULL DEFAULT 1
    CHECK (skill_proposals_enabled IN (0, 1));

CREATE TABLE agent_skills (
    id          BLOB NOT NULL PRIMARY KEY,
    tenant_id   TEXT NOT NULL,
    agent_key   TEXT NOT NULL,
    name        TEXT NOT NULL,
    name_key    TEXT NOT NULL,
    description TEXT NOT NULL,
    body        TEXT NOT NULL,
    updated_by  TEXT NOT NULL,
    updated_at  TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    UNIQUE (tenant_id, agent_key, name_key),
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);

CREATE TABLE skill_proposals (
    id                  BLOB NOT NULL PRIMARY KEY,
    tenant_id           TEXT NOT NULL,
    agent_key           TEXT NOT NULL,
    kind                TEXT NOT NULL CHECK (kind IN ('create', 'update', 'delete')),
    target_skill_id     BLOB,
    payload             TEXT NOT NULL,
    -- Who the agent acted for: a Discord user id, or the channel's own user
    -- id (e.g. a LINE user) for people without a linked account.
    requested_by        TEXT NOT NULL,
    -- Display name of the requester at proposal time, when known.
    requested_by_name   TEXT,
    -- The agent run that made the proposal.
    requested_via_run   TEXT NOT NULL,
    -- `discord` or `line`.
    origin_channel_kind TEXT NOT NULL,
    origin_guild_id     TEXT,
    origin_channel_id   TEXT,
    origin_thread_id    TEXT,
    source_excerpt      TEXT,
    status              TEXT NOT NULL DEFAULT 'pending'
                        CHECK (status IN ('pending', 'approved', 'rejected', 'expired', 'failed')),
    decided_by          TEXT,
    decided_at          TEXT,
    edited_by_owner     INTEGER NOT NULL DEFAULT 0 CHECK (edited_by_owner IN (0, 1)),
    failure_reason      TEXT,
    created_at          TEXT NOT NULL,
    expires_at          TEXT NOT NULL,
    CHECK ((kind = 'create') = (target_skill_id IS NULL)),
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);
CREATE INDEX skill_proposals_agent ON skill_proposals (tenant_id, agent_key, status, created_at);
CREATE INDEX skill_proposals_expiry ON skill_proposals (status, expires_at);
