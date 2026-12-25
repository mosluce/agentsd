-- run-cost-trace (design D2): one row per agent run, without any content, so
-- the operator can break down what a run cost and the console can list runs.
--
-- * `runs` has no foreign keys (like `model_usage`): it outlives its agent
--   and tenant. `agent_slug` is a snapshot so a deleted agent keeps a name.
-- * `model_usage(run_id)` gets an index: the per-run aggregation and
--   `agentsd run show` both look usage up by run id.
-- * Runs recorded before this migration are backfilled from `model_usage`
--   (`result = 'unknown'`, no end time, no trace). `model_calls` counts only
--   `call_kind = 'turn'` rows; a run with only compaction or image rows gets 0.
--   The channel comes from the usage row's conversation; a conversation key
--   starting with `schedule:` marks a scheduled run.

CREATE TABLE runs (
    run_id          TEXT    NOT NULL PRIMARY KEY,
    tenant_id       TEXT    NOT NULL,
    agent_key       TEXT    NOT NULL,
    agent_slug      TEXT,
    conversation_id TEXT,
    channel_kind    TEXT,
    trigger         TEXT    NOT NULL DEFAULT 'unknown'
                            CHECK (trigger IN ('message', 'schedule', 'unknown')),
    schedule_id     TEXT,
    started_at      TEXT    NOT NULL,
    ended_at        TEXT,
    result          TEXT    NOT NULL DEFAULT 'running'
                            CHECK (result IN ('running', 'reply', 'empty', 'refused',
                                              'step_limit', 'provider_error',
                                              'sandbox_unavailable', 'timed_out',
                                              'cancelled', 'stopped', 'quota_exhausted',
                                              'model_unavailable', 'interrupted',
                                              'unknown')),
    model_calls     INTEGER NOT NULL DEFAULT 0 CHECK (model_calls >= 0),
    trace_path      TEXT
);
CREATE INDEX runs_tenant_time ON runs (tenant_id, started_at);
CREATE INDEX runs_agent_time ON runs (tenant_id, agent_key, started_at);

CREATE INDEX model_usage_run ON model_usage (run_id);

INSERT INTO runs
    (run_id, tenant_id, agent_key, agent_slug, conversation_id, channel_kind, trigger,
     schedule_id, started_at, ended_at, result, model_calls, trace_path)
SELECT u.run_id,
       u.tenant_id,
       u.agent_key,
       (SELECT s.agent_slug FROM model_usage s
         WHERE s.run_id = u.run_id AND s.agent_slug IS NOT NULL
         ORDER BY s.id DESC LIMIT 1),
       u.conversation_id,
       c.channel_kind,
       CASE
           WHEN c.conversation_key LIKE 'schedule:%' THEN 'schedule'
           WHEN c.id IS NOT NULL THEN 'message'
           ELSE 'unknown'
       END,
       CASE
           WHEN c.conversation_key LIKE 'schedule:%' THEN substr(c.conversation_key, 10)
           ELSE NULL
       END,
       u.started_at,
       NULL,
       'unknown',
       u.model_calls,
       NULL
FROM (SELECT run_id,
             MIN(tenant_id)       AS tenant_id,
             MIN(agent_key)       AS agent_key,
             MAX(conversation_id) AS conversation_id,
             MIN(created_at)      AS started_at,
             COALESCE(SUM(call_kind = 'turn'), 0) AS model_calls
        FROM model_usage
       GROUP BY run_id) u
LEFT JOIN conversations c ON c.id = u.conversation_id;
