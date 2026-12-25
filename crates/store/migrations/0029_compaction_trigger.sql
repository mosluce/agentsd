-- idle-warm-compaction (design D4): how a compaction was triggered.
-- `threshold`: right after a run whose prompt reached the trigger (every row
-- before this migration). `idle`: a background pre-compaction of a quiet
-- conversation before the provider cache expired. `prefix_read_at` is when an
-- idle summary's request started (it refreshed the conversation's cache); an
-- idle summary is only used once `idle_apply_after` has passed since then.
ALTER TABLE conversation_compactions
    ADD COLUMN trigger TEXT NOT NULL DEFAULT 'threshold' CHECK (trigger IN ('threshold', 'idle'));
ALTER TABLE conversation_compactions ADD COLUMN prefix_read_at TEXT;
