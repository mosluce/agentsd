-- Bot status `intent_missing` (multi-tenancy design D13): the bot's
-- application has the Message Content Intent disabled (detected from the
-- application flags at registration, or gateway close code 4014).
--
-- SQLite cannot alter a CHECK constraint, so `tenant_bots` is rebuilt with
-- the same columns. No other table references it.

CREATE TABLE tenant_bots_new (
    tenant_id       TEXT NOT NULL PRIMARY KEY REFERENCES tenants (id) ON DELETE CASCADE,
    application_id  TEXT NOT NULL,
    bot_user_id     TEXT NOT NULL UNIQUE,
    bot_name        TEXT NOT NULL,
    encrypted_token BLOB NOT NULL,
    -- Last four characters of the token, for the masked display only.
    token_last4     TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'active'
                    CHECK (status IN ('active', 'invalid', 'intent_missing')),
    updated_at      TEXT NOT NULL
);

INSERT INTO tenant_bots_new (tenant_id, application_id, bot_user_id, bot_name,
    encrypted_token, token_last4, status, updated_at)
SELECT tenant_id, application_id, bot_user_id, bot_name,
    encrypted_token, token_last4, status, updated_at
FROM tenant_bots;

DROP TABLE tenant_bots;
ALTER TABLE tenant_bots_new RENAME TO tenant_bots;
