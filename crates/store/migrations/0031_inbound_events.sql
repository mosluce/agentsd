-- inbound-ingress-split (design D2, D8): the ingress saves every Discord
-- message, Discord interaction and LINE event here before acknowledging it;
-- the worker claims events per chat (`chat_key`) and handles each at most
-- once. Not tenant scoped: the tenant is only known at dispatch time.
-- `payload` is the normalized event JSON (format `payload_v`) and is set to
-- NULL once the event is finished ('done') or skipped ('skipped').
CREATE TABLE inbound_events (
    id          TEXT    PRIMARY KEY,   -- 'discord:msg:<id>' | 'discord:ix:<id>' | 'line:<webhookEventId>'
    source      TEXT    NOT NULL CHECK (source IN ('discord', 'line')),
    kind        TEXT    NOT NULL,
    connection  TEXT    NOT NULL,      -- 'own:<tenant id>' | 'shared' | 'line'
    chat_key    TEXT    NOT NULL,
    event_ts_ms INTEGER NOT NULL,
    received_at TEXT    NOT NULL,
    payload_v   INTEGER NOT NULL,
    payload     TEXT,
    state       TEXT    NOT NULL CHECK (state IN ('pending', 'claimed', 'done', 'skipped')),
    claimed_by  TEXT,
    lease_until TEXT,
    finished_at TEXT
);

CREATE INDEX inbound_events_by_chat ON inbound_events (state, chat_key, received_at);
CREATE INDEX inbound_events_by_received ON inbound_events (state, received_at);

-- LINE events saved by the previous version and not handled yet move to the
-- new table (payload format 1 = the single event's raw LINE JSON). The old
-- table is kept (read by nothing any more) and dropped by a later change.
INSERT INTO inbound_events
    (id, source, kind, connection, chat_key, event_ts_ms, received_at,
     payload_v, payload, state)
SELECT
    'line:' || webhook_event_id,
    'line',
    COALESCE(json_extract(payload, '$.type'), 'unknown'),
    'line',
    CASE json_extract(payload, '$.source.type')
        WHEN 'group' THEN 'line:group:' || json_extract(payload, '$.source.groupId')
        WHEN 'room'  THEN 'line:room:'  || json_extract(payload, '$.source.roomId')
        WHEN 'user'  THEN 'line:user:'  || json_extract(payload, '$.source.userId')
        ELSE 'line:unknown'
    END,
    event_ts_ms,
    received_at,
    1,
    payload,
    'pending'
FROM line_webhook_events
WHERE state = 'pending' AND payload IS NOT NULL AND json_valid(payload);

-- Discord gateway connection state reported by the ingress (design D8), read
-- by the console. `updated_at` is refreshed by a heartbeat; a stale row means
-- the ingress is not running.
CREATE TABLE discord_connections (
    connection TEXT NOT NULL PRIMARY KEY,  -- 'own:<tenant id>' | 'shared'
    status     TEXT NOT NULL,
    guilds     TEXT NOT NULL,              -- JSON [{"id": ..., "name": ...}]
    updated_at TEXT NOT NULL
);
