-- line-shared-oa D8: the platform's shared LINE official account. Purely
-- additive; older binaries never read these tables.

-- LINE groups claimed by a tenant. `group_id` is the primary key, so the
-- database decides which tenant wins when two claim the same group.
CREATE TABLE line_group_claims (
    group_id   TEXT PRIMARY KEY,
    tenant_id  TEXT NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    group_name TEXT NOT NULL,
    -- Discord user id of the console member who generated the claim code.
    claimed_by TEXT NOT NULL,
    claimed_at TEXT NOT NULL
);
CREATE INDEX idx_line_group_claims_tenant ON line_group_claims (tenant_id);

-- A tenant owner's linked LINE account. One LINE account belongs to at most
-- one tenant; one owner links at most one LINE account per tenant.
CREATE TABLE line_identities (
    line_user_id    TEXT PRIMARY KEY,
    tenant_id       TEXT NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    discord_user_id TEXT NOT NULL,
    display_name    TEXT NOT NULL,
    linked_at       TEXT NOT NULL,
    UNIQUE (tenant_id, discord_user_id)
);

-- One-time codes: `group` claims a LINE group, `link` links an owner's LINE
-- account. Only the SHA-256 of the normalized code is stored.
CREATE TABLE line_codes (
    code_hash  BLOB PRIMARY KEY,
    kind       TEXT NOT NULL CHECK (kind IN ('group', 'link')),
    tenant_id  TEXT NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);
CREATE INDEX idx_line_codes_tenant ON line_codes (tenant_id, kind, created_by);
CREATE INDEX idx_line_codes_expiry ON line_codes (expires_at);

-- Failed code attempts per subject (`group:<groupId>` or `user:<userId>`),
-- for the lockout after 5 consecutive failures (15 minutes).
CREATE TABLE line_code_attempts (
    subject      TEXT PRIMARY KEY,
    failures     INTEGER NOT NULL DEFAULT 0 CHECK (failures >= 0),
    locked_until TEXT
);

-- One row per push request (reply is free and not recorded). No LINE ids,
-- no content. No foreign key on the tenant, like `model_usage`: the rows
-- outlive a deleted tenant for reconciliation with the LINE bill.
CREATE TABLE line_push_usage (
    id              INTEGER PRIMARY KEY,
    tenant_id       TEXT NOT NULL,
    agent_key       TEXT,
    target_kind     TEXT NOT NULL CHECK (target_kind IN ('group', 'user')),
    reason          TEXT NOT NULL CHECK (reason IN ('run_timeout', 'schedule', 'proposal', 'system')),
    message_objects INTEGER NOT NULL CHECK (message_objects BETWEEN 1 AND 5),
    group_members   INTEGER CHECK (group_members >= 0),
    created_at      TEXT NOT NULL
);
CREATE INDEX idx_line_push_usage_tenant_at ON line_push_usage (tenant_id, created_at);

-- Groups the OA must leave: every deleted claim (release, tenant deletion
-- through the cascade, removal after the OA was kicked) is recorded by the
-- trigger below. The adapter leaves each departure whose group is not
-- claimed again, then deletes the row (shared-discord-bot D5 pattern).
CREATE TABLE line_group_departures (
    group_id    TEXT PRIMARY KEY,
    released_at TEXT NOT NULL
);

CREATE TRIGGER line_group_claims_departure
AFTER DELETE ON line_group_claims
BEGIN
    INSERT INTO line_group_departures (group_id, released_at)
    VALUES (OLD.group_id, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (group_id) DO UPDATE SET released_at = excluded.released_at;
END;
