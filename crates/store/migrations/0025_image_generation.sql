-- image-generation (design D7).
--
-- * `agents.image_generation_enabled`: the agent's image generation toggle;
--   off for every existing agent.
-- * `model_usage` gains the `image_generation` call kind and the image token
--   breakdown. The `call_kind` CHECK cannot be altered in SQLite, so the
--   table is rebuilt (it has no foreign keys and no triggers); every row and
--   both indexes are kept. Existing rows get 0 image tokens.

ALTER TABLE agents ADD COLUMN image_generation_enabled INTEGER NOT NULL DEFAULT 0
    CHECK (image_generation_enabled IN (0, 1));

CREATE TABLE model_usage_new (
    id                    INTEGER NOT NULL PRIMARY KEY,
    created_at            TEXT    NOT NULL,
    tenant_id             TEXT    NOT NULL,
    agent_key             TEXT    NOT NULL,
    conversation_id       TEXT,
    run_id                TEXT    NOT NULL,
    provider              TEXT    NOT NULL,
    model                 TEXT    NOT NULL,
    input_tokens          INTEGER NOT NULL CHECK (input_tokens >= 0),
    output_tokens         INTEGER NOT NULL CHECK (output_tokens >= 0),
    cache_creation_tokens INTEGER NOT NULL CHECK (cache_creation_tokens >= 0),
    cache_read_tokens     INTEGER NOT NULL CHECK (cache_read_tokens >= 0),
    cost_micros           INTEGER NOT NULL CHECK (cost_micros >= 0),
    agent_slug            TEXT,
    credential_source     TEXT    NOT NULL DEFAULT 'platform'
                                  CHECK (credential_source IN ('platform', 'tenant')),
    priced                INTEGER NOT NULL DEFAULT 1 CHECK (priced IN (0, 1)),
    call_kind             TEXT    NOT NULL DEFAULT 'turn'
                                  CHECK (call_kind IN ('turn', 'compaction', 'image_generation')),
    image_input_tokens    INTEGER NOT NULL DEFAULT 0 CHECK (image_input_tokens >= 0),
    image_output_tokens   INTEGER NOT NULL DEFAULT 0 CHECK (image_output_tokens >= 0)
);

INSERT INTO model_usage_new
    (id, created_at, tenant_id, agent_key, conversation_id, run_id, provider, model,
     input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, cost_micros,
     agent_slug, credential_source, priced, call_kind)
SELECT id, created_at, tenant_id, agent_key, conversation_id, run_id, provider, model,
       input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, cost_micros,
       agent_slug, credential_source, priced, call_kind
FROM model_usage;

DROP TABLE model_usage;
ALTER TABLE model_usage_new RENAME TO model_usage;

CREATE INDEX model_usage_tenant_time ON model_usage (tenant_id, created_at);
CREATE INDEX model_usage_agent_time ON model_usage (tenant_id, agent_key, created_at);
