-- agent-image-input: bytes of images sent to the model as part of a user
-- message. Conversation history (messages.content_json) only holds
-- `platform_image` reference blocks; the loop loads the bytes from here
-- before each model call. Scoped by agent: the same image received by two
-- agents is stored twice, and deleting an agent (or its tenant) deletes its
-- images. Rows are immutable; re-inserting the same sha256 is a no-op.
--
-- Numbered 0016 because the line-shared-oa branch uses 0015.
CREATE TABLE message_images (
    tenant_id  TEXT    NOT NULL,
    agent_key  TEXT    NOT NULL,
    sha256     TEXT    NOT NULL,
    media_type TEXT    NOT NULL,
    width      INTEGER NOT NULL,
    height     INTEGER NOT NULL,
    data       BLOB    NOT NULL,
    created_at TEXT    NOT NULL,
    PRIMARY KEY (tenant_id, agent_key, sha256),
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);
