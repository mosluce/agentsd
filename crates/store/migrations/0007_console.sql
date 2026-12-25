-- Web console state (multi-tenancy design D7, D13).
--
-- * `web_sessions.flash`: the one-time message shown after a POST/redirect
--   (JSON: message key, arguments and tone; never secrets).
-- * `console_users`: the Discord display name of everyone who signed in, so
--   member lists can show names. Members added by id who never signed in
--   have no row.
-- * `invite_attempts`: failed invite redemptions per Discord user, for the
--   lockout after 5 consecutive failures (15 minutes).
--
-- `web_sessions.expires_at` is the absolute expiry (7 days after sign-in);
-- the idle timeout is derived from `last_seen_at`.

ALTER TABLE web_sessions ADD COLUMN flash TEXT;

CREATE TABLE console_users (
    user_id       TEXT NOT NULL PRIMARY KEY,
    display_name  TEXT NOT NULL,
    username      TEXT NOT NULL,
    last_login_at TEXT NOT NULL
);

CREATE TABLE invite_attempts (
    user_id      TEXT    NOT NULL PRIMARY KEY,
    failures     INTEGER NOT NULL DEFAULT 0 CHECK (failures >= 0),
    locked_until TEXT
);

CREATE INDEX oauth_states_expiry ON oauth_states (expires_at);
CREATE INDEX web_sessions_expiry ON web_sessions (expires_at);
