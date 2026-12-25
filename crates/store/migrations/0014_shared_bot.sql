-- shared-discord-bot D2: guild claims of the platform's shared bot and the
-- per-user direct-message workspace. Purely additive; `own`-mode tenants keep
-- using `tenant_guilds`. `guild_id` is the primary key, so the database
-- decides which tenant wins when two claim the same guild.
CREATE TABLE shared_guild_claims (
    guild_id   TEXT PRIMARY KEY,
    tenant_id  TEXT NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    guild_name TEXT NOT NULL,
    -- Discord user id of the console member who installed the bot.
    claimed_by TEXT NOT NULL,
    claimed_at TEXT NOT NULL
);
CREATE INDEX idx_shared_guild_claims_tenant ON shared_guild_claims (tenant_id);

CREATE TABLE user_dm_workspace (
    discord_user_id TEXT PRIMARY KEY,
    tenant_id       TEXT NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    updated_at      TEXT NOT NULL
);

-- shared-discord-bot D5: guilds the shared bot must leave. Every deleted
-- claim (release, `shared` to `own`, tenant deletion through the cascade,
-- removal after a kick) is recorded here by the trigger below, so leaving
-- does not depend on what the supervisor happened to hold in memory (a
-- claim made and deleted while the shared bot was offline is still left).
-- The supervisor leaves each departure whose guild is not claimed again,
-- then deletes the row.
CREATE TABLE shared_guild_departures (
    guild_id    TEXT PRIMARY KEY,
    released_at TEXT NOT NULL
);

CREATE TRIGGER shared_guild_claims_departure
AFTER DELETE ON shared_guild_claims
BEGIN
    INSERT INTO shared_guild_departures (guild_id, released_at)
    VALUES (OLD.guild_id, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    ON CONFLICT (guild_id) DO UPDATE SET released_at = excluded.released_at;
END;
