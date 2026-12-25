-- Agent schedules (agent-schedules design D2, D3, D4).
--
-- * `agents.schedule_tools_enabled`: whether runs of the agent get the
--   schedule tools (on by default).
-- * `schedules.changed_by` / `changed_via_run` / `changed_at`: who last
--   changed the schedule (a Discord user id: the console or `/schedule`
--   member, or the person an agent acted for, with the agent's run id).
--   NULL until the first change.
-- * `schedule_runs.delivery_status` / `delivery_error`: whether the result
--   reached its destination (a channel thread or a direct message). NULL
--   while the run is in progress and for skipped runs.
-- * `schedule_proposals`: changes requested by an agent that take effect
--   only after a workspace admin approves them. The payload is JSON with
--   the full proposed schedule (`draft`) and, for changes to an existing
--   schedule, a snapshot of it at proposal time (`before`).
--   `target_schedule_id` has no foreign key: the record of a proposal
--   outlives the schedule it was about. Proposals are deleted with their
--   agent.

ALTER TABLE agents ADD COLUMN schedule_tools_enabled INTEGER NOT NULL DEFAULT 1
    CHECK (schedule_tools_enabled IN (0, 1));

ALTER TABLE schedules ADD COLUMN changed_by TEXT;
ALTER TABLE schedules ADD COLUMN changed_via_run TEXT;
ALTER TABLE schedules ADD COLUMN changed_at TEXT;

ALTER TABLE schedule_runs ADD COLUMN delivery_status TEXT
    CHECK (delivery_status IN ('delivered', 'failed'));
ALTER TABLE schedule_runs ADD COLUMN delivery_error TEXT;

CREATE TABLE schedule_proposals (
    id                 BLOB NOT NULL PRIMARY KEY,
    tenant_id          TEXT NOT NULL,
    agent_key          TEXT NOT NULL,
    kind               TEXT NOT NULL CHECK (kind IN ('create', 'update', 'delete', 'resume')),
    target_schedule_id BLOB,
    payload            TEXT NOT NULL,
    -- Discord user id of the person the agent acted for.
    requested_by       TEXT NOT NULL,
    -- The agent run that made the proposal.
    requested_via_run  TEXT NOT NULL,
    origin_guild_id    TEXT,
    origin_channel_id  TEXT,
    origin_thread_id   TEXT,
    -- The proposal card posted in the origin thread, once sent.
    card_message_id    TEXT,
    status             TEXT NOT NULL DEFAULT 'pending'
                       CHECK (status IN ('pending', 'approved', 'rejected', 'expired', 'failed')),
    decided_by         TEXT,
    decided_at         TEXT,
    failure_reason     TEXT,
    -- The schedule created by an approved `create` proposal.
    result_schedule_id BLOB,
    created_at         TEXT NOT NULL,
    expires_at         TEXT NOT NULL,
    CHECK ((kind = 'create') = (target_schedule_id IS NULL)),
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);
CREATE INDEX schedule_proposals_agent ON schedule_proposals (tenant_id, agent_key, status, created_at);
CREATE INDEX schedule_proposals_expiry ON schedule_proposals (status, expires_at);
