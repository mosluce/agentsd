-- gcal-multi-calendar (design D1): an agent records many calendars it
-- created (calendars are created on demand, not at OAuth time), one of them
-- the default. SQLite cannot change a primary key, so `agent_calendars` is
-- rebuilt; every existing (single) dedicated calendar becomes its agent's
-- default. No other table references it.

CREATE TABLE agent_calendars_new (
    agent_key   TEXT NOT NULL,
    tenant_id   TEXT NOT NULL,
    calendar_id TEXT NOT NULL,
    summary     TEXT NOT NULL,
    is_default  INTEGER NOT NULL DEFAULT 0 CHECK (is_default IN (0, 1)),
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL,
    PRIMARY KEY (agent_key, calendar_id),
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);

INSERT INTO agent_calendars_new
    (agent_key, tenant_id, calendar_id, summary, is_default, created_at, updated_at)
SELECT agent_key, tenant_id, calendar_id, summary, 1, created_at, updated_at
FROM agent_calendars;

DROP TABLE agent_calendars;
ALTER TABLE agent_calendars_new RENAME TO agent_calendars;

-- At most one default calendar per agent.
CREATE UNIQUE INDEX agent_calendars_one_default
    ON agent_calendars (agent_key) WHERE is_default = 1;
