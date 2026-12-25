-- conversation-compaction (design D4): provider-generated compaction blocks
-- that stand in for the oldest messages of a conversation. `messages` stays
-- append-only; a compaction only records which prefix (`seq <= through_seq`)
-- it covers. `block_json` is the compaction block verbatim (with signature).
-- `unusable_at` is set when the provider rejects the block, after which it is
-- never used again.
CREATE TABLE conversation_compactions (
    id                   INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id      TEXT    NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    through_seq          INTEGER NOT NULL CHECK (through_seq >= 1),
    block_json           TEXT    NOT NULL,
    model                TEXT    NOT NULL,
    prompt_tokens_before INTEGER NOT NULL CHECK (prompt_tokens_before >= 0),
    created_at           TEXT    NOT NULL,
    unusable_at          TEXT
);

CREATE INDEX conversation_compactions_by_conversation
    ON conversation_compactions (conversation_id, id);

-- Distinguishes ordinary turns from compaction calls; existing rows are turns.
ALTER TABLE model_usage
    ADD COLUMN call_kind TEXT NOT NULL DEFAULT 'turn' CHECK (call_kind IN ('turn', 'compaction'));
