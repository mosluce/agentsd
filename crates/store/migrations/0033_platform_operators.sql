-- console-operator-tools D1: platform operators and invite provenance.
--
-- Purely additive. An older binary ignores the table and the new columns:
-- the console's operator area disappears, nothing else changes.

-- Persons granted the platform operator role with the CLI (never from the
-- console). No foreign key: persons are never deleted. Revoking deletes the
-- row; who granted or revoked it is in the security log.
CREATE TABLE platform_operators (
    person_id  TEXT PRIMARY KEY,
    granted_at TEXT NOT NULL
);

-- Who created an invite (a person id, or 'cli'; NULL for older invites) and
-- an optional operator note (who it is for).
ALTER TABLE invites ADD COLUMN created_by TEXT;
ALTER TABLE invites ADD COLUMN note TEXT;
