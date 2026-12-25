-- security-hardening D6: append-only security event log. No foreign keys:
-- rows without a tenant (failed sign-ins, rate limits) are legal, and
-- `TenantStore::delete_tenant` deletes a tenant's rows explicitly in the same
-- transaction. Rows hold identifiers only, never secrets or content.
CREATE TABLE security_events (
    id            INTEGER PRIMARY KEY,
    at            TEXT NOT NULL,
    kind          TEXT NOT NULL,
    tenant_id     TEXT,
    actor_user_id TEXT,
    subject       TEXT,
    client_ip     TEXT,
    detail        TEXT
);
CREATE INDEX idx_security_events_tenant_at ON security_events (tenant_id, at);
CREATE INDEX idx_security_events_at ON security_events (at);
CREATE INDEX idx_security_events_ip_at ON security_events (client_ip, at);
