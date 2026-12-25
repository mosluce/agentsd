-- Google Calendar connector: per-agent OAuth credential (refresh token only
-- ever stored as AES-256-GCM ciphertext) and the agent's dedicated calendar.
-- The calendar row outlives a credential disconnect so that reconnecting
-- reuses the same calendar.
CREATE TABLE calendar_credentials (
    agent_key               TEXT NOT NULL PRIMARY KEY,
    tenant_id               TEXT NOT NULL,
    encrypted_refresh_token BLOB NOT NULL,
    created_at              TEXT NOT NULL,
    updated_at              TEXT NOT NULL,
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);

CREATE TABLE agent_calendars (
    agent_key   TEXT NOT NULL PRIMARY KEY,
    tenant_id   TEXT NOT NULL,
    calendar_id TEXT NOT NULL,
    summary     TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL,
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);
