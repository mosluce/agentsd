-- console-totp-2fa D1/D2: optional TOTP second factor of persons.
--
-- Purely additive. An older binary ignores these tables: persons with 2FA
-- sign in with OAuth alone again (protection lapses) and pending sign-in
-- challenges are invisible to it, so a rollback never turns a challenge
-- into a session.

-- A person's TOTP secret (MasterKey ciphertext, AAD "totp:" || person_id).
-- `enabled_at` NULL: a setup in progress, usable for 15 minutes from
-- `pending_since`. `last_used_step`: the last accepted time step, so a code
-- is never accepted twice. No foreign key: persons are never deleted.
CREATE TABLE person_totp (
    person_id        TEXT PRIMARY KEY,
    encrypted_secret BLOB NOT NULL,
    enabled_at       TEXT,
    pending_since    TEXT NOT NULL,
    last_used_step   INTEGER
);

-- Single-use recovery codes, SHA-256 only (salted with the person id).
CREATE TABLE person_recovery_codes (
    person_id TEXT NOT NULL,
    code_hash BLOB NOT NULL,
    used_at   TEXT,
    PRIMARY KEY (person_id, code_hash)
);

-- Consecutive failed code checks; five lock the person's 2FA for 15 minutes.
CREATE TABLE person_mfa_failures (
    person_id    TEXT PRIMARY KEY,
    failures     INTEGER NOT NULL,
    locked_until TEXT
);

-- Sign-ins between OAuth and the second step, keyed by the SHA-256 of their
-- own cookie (never a web_sessions row). Five minutes, never extended.
CREATE TABLE mfa_challenges (
    id_hash    BLOB PRIMARY KEY,
    person_id  TEXT NOT NULL,
    csrf_token TEXT NOT NULL,
    login_kind TEXT NOT NULL CHECK (login_kind IN ('discord', 'line')),
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);
CREATE INDEX mfa_challenges_person ON mfa_challenges (person_id);
CREATE INDEX mfa_challenges_expiry ON mfa_challenges (expires_at);
