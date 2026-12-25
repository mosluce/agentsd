-- line-durable-webhook-events (design D1): every LINE webhook event is saved
-- before the webhook answers 200, so events survive a restart and redelivery
-- is deduplicated durably. Not tenant scoped (the tenant is only known at
-- dispatch time). `payload` is the single event's raw JSON and is set to NULL
-- once the event is processed ('done') or skipped ('skipped').
CREATE TABLE line_webhook_events (
    webhook_event_id TEXT    PRIMARY KEY,
    event_ts_ms      INTEGER NOT NULL,
    received_at      TEXT    NOT NULL,
    payload          TEXT,
    state            TEXT    NOT NULL CHECK (state IN ('pending', 'done', 'skipped')),
    finished_at      TEXT
);

CREATE INDEX line_webhook_events_by_state ON line_webhook_events (state, event_ts_ms);
