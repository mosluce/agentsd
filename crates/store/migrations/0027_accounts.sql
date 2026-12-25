-- console-line-login D1/D2: accounts (persons) with Discord and LINE
-- identities. Membership, sessions and the security log keep their
-- `user_id`-style columns; those now hold person ids. Existing users become
-- persons whose id IS their Discord user id, so no existing row is rewritten
-- and an older binary keeps working for them. New persons get `p_` ids.
--
-- The old identity tables (console_users, line_identities,
-- user_dm_workspace) are left in place, frozen: nothing reads or writes them
-- after this migration. A later cleanup change drops them.

CREATE TABLE persons (
    id              TEXT PRIMARY KEY,
    display_name    TEXT NOT NULL,
    created_at      TEXT NOT NULL,
    last_login_at   TEXT,
    last_login_kind TEXT CHECK (last_login_kind IN ('discord', 'line'))
);

-- At most one identity per kind per person; an identity belongs to at most
-- one person.
CREATE TABLE identities (
    kind         TEXT NOT NULL CHECK (kind IN ('discord', 'line')),
    ext_id       TEXT NOT NULL,
    person_id    TEXT NOT NULL REFERENCES persons (id) ON DELETE CASCADE,
    display_name TEXT NOT NULL,
    username     TEXT NOT NULL DEFAULT '',
    bound_at     TEXT NOT NULL,
    PRIMARY KEY (kind, ext_id),
    UNIQUE (person_id, kind)
);

-- The workspace a person's direct messages go to (Discord shared bot and
-- LINE 1:1 share it). Cleared when the tenant is deleted. No foreign key on
-- the person, like tenant_members.user_id: persons are never deleted.
CREATE TABLE person_dm_workspace (
    person_id  TEXT PRIMARY KEY,
    tenant_id  TEXT NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    updated_at TEXT NOT NULL
);

-- Pending OAuth flows: which provider, sign-in or binding an identity to
-- the signed-in person (then bound to that session), and the LINE nonce.
ALTER TABLE oauth_states ADD COLUMN provider TEXT NOT NULL DEFAULT 'discord';
ALTER TABLE oauth_states ADD COLUMN intent TEXT NOT NULL DEFAULT 'login';
ALTER TABLE oauth_states ADD COLUMN nonce_hash BLOB;
ALTER TABLE oauth_states ADD COLUMN session_hash BLOB;

-- ----- data -----------------------------------------------------------------

-- Every Discord user the platform knows becomes a person with id = Discord id.
INSERT INTO persons (id, display_name, created_at, last_login_at, last_login_kind)
SELECT u.id,
       COALESCE((SELECT c.display_name FROM console_users c WHERE c.user_id = u.id), u.id),
       COALESCE((SELECT c.last_login_at FROM console_users c WHERE c.user_id = u.id),
                strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now')),
       (SELECT c.last_login_at FROM console_users c WHERE c.user_id = u.id),
       CASE WHEN EXISTS (SELECT 1 FROM console_users c WHERE c.user_id = u.id)
            THEN 'discord' END
FROM (SELECT user_id AS id FROM console_users
      UNION SELECT user_id FROM tenant_members
      UNION SELECT discord_user_id FROM user_dm_workspace
      UNION SELECT discord_user_id FROM line_identities) u;

INSERT INTO identities (kind, ext_id, person_id, display_name, username, bound_at)
SELECT 'discord', p.id, p.id,
       COALESCE((SELECT c.display_name FROM console_users c WHERE c.user_id = p.id), p.id),
       COALESCE((SELECT c.username FROM console_users c WHERE c.user_id = p.id), ''),
       p.created_at
FROM persons p;

-- LINE links become the owner's LINE identity; one per person (the latest).
INSERT INTO identities (kind, ext_id, person_id, display_name, username, bound_at)
SELECT 'line', l.line_user_id, l.discord_user_id, l.display_name, '', l.linked_at
FROM line_identities l
WHERE l.linked_at = (SELECT MAX(l2.linked_at) FROM line_identities l2
                     WHERE l2.discord_user_id = l.discord_user_id)
  AND l.rowid = (SELECT MAX(l3.rowid) FROM line_identities l3
                 WHERE l3.discord_user_id = l.discord_user_id
                   AND l3.linked_at = l.linked_at);

-- DM workspace: the shared-bot choice, else the tenant of the kept LINE link.
INSERT INTO person_dm_workspace (person_id, tenant_id, updated_at)
SELECT discord_user_id, tenant_id, updated_at FROM user_dm_workspace;

INSERT INTO person_dm_workspace (person_id, tenant_id, updated_at)
SELECT l.discord_user_id, l.tenant_id, l.linked_at
FROM line_identities l
JOIN identities i ON i.kind = 'line' AND i.ext_id = l.line_user_id
WHERE NOT EXISTS (SELECT 1 FROM person_dm_workspace d WHERE d.person_id = l.discord_user_id);

-- LINE 1:1 link codes are retired.
DELETE FROM line_codes WHERE kind = 'link';
DELETE FROM line_code_attempts WHERE subject LIKE 'user:%';
