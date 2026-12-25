-- Skill revisions (skill-direct-apply design D1, D8).
--
-- * `skill_revisions`: one row per change to a skill (create, update,
--   delete, restore) plus one `baseline` row per skill that existed at
--   upgrade time. Each row keeps full before/after snapshots (D1): `before_*`
--   is NULL for create and baseline (and for a restore that re-creates a
--   deleted skill), `after_*` is NULL for delete. `skill_id` has no foreign
--   key: the history outlives the skill. `id` is an increasing integer and
--   is the order of the history (newest = largest). `actor_role` is the
--   actor's tenant role when the change was made (NULL when unknown, e.g.
--   for a backfilled proposal by someone who is not a member). The chat
--   source columns are NULL for console and migration rows. Rows are deleted
--   with their agent (and so with their tenant).
-- * Backfill (D8): approved skill proposals become `via = 'chat'` rows in
--   `decided_at` order (the owner's edit wins over the draft, the proposal's
--   `before` snapshot is the "before"); then every existing skill gets a
--   baseline row with its current content.
-- * Pending proposals are marked expired without notice. `skill_proposals`
--   and `agents.skill_proposals_enabled` are kept so the previous binary
--   can still start after a rollback; a later change drops them.

CREATE TABLE skill_revisions (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    tenant_id          TEXT NOT NULL,
    agent_key          TEXT NOT NULL,
    skill_id           BLOB NOT NULL,
    action             TEXT NOT NULL
                       CHECK (action IN ('create', 'update', 'delete', 'restore', 'baseline')),
    before_name        TEXT,
    before_description TEXT,
    before_body        TEXT,
    after_name         TEXT,
    after_description  TEXT,
    after_body         TEXT,
    -- The revision a restore took its content from.
    restored_from      INTEGER,
    -- Discord user id of whoever made the change (for backfilled proposals:
    -- the original requester, which may be a channel user id).
    actor_id           TEXT NOT NULL,
    actor_name         TEXT,
    actor_role         TEXT CHECK (actor_role IN ('owner', 'admin')),
    via                TEXT NOT NULL CHECK (via IN ('chat', 'console', 'migration')),
    channel_kind       TEXT,
    guild_id           TEXT,
    channel_id         TEXT,
    thread_id          TEXT,
    run_id             TEXT,
    source_excerpt     TEXT,
    created_at         TEXT NOT NULL,
    CHECK ((action = 'delete') = (after_name IS NULL)),
    CHECK (action NOT IN ('create', 'baseline') OR before_name IS NULL),
    CHECK (action NOT IN ('update', 'delete') OR before_name IS NOT NULL),
    CHECK ((action = 'restore') = (restored_from IS NOT NULL)),
    CHECK ((via = 'chat') = (channel_kind IS NOT NULL)),
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);
CREATE INDEX skill_revisions_skill ON skill_revisions (tenant_id, agent_key, skill_id, created_at);
CREATE INDEX skill_revisions_agent ON skill_revisions (tenant_id, agent_key, created_at);

-- Approved proposals, oldest decision first. The applied content is the
-- owner's edit when there is one, else the draft.
INSERT INTO skill_revisions (tenant_id, agent_key, skill_id, action,
    before_name, before_description, before_body,
    after_name, after_description, after_body,
    actor_id, actor_name, actor_role, via,
    channel_kind, guild_id, channel_id, thread_id, run_id, source_excerpt, created_at)
SELECT p.tenant_id, p.agent_key,
    CASE p.kind
        WHEN 'create' THEN COALESCE(
            -- The skill the approval created (same agent, created at the
            -- moment of approval) ...
            (SELECT s.id FROM agent_skills s
             WHERE s.tenant_id = p.tenant_id AND s.agent_key = p.agent_key
               AND s.created_at = p.decided_at
             ORDER BY s.id LIMIT 1),
            -- ... or, if it is gone, the target of the first later approved
            -- update/delete proposal whose snapshot has that name ...
            (SELECT q.target_skill_id FROM skill_proposals q
             WHERE q.tenant_id = p.tenant_id AND q.agent_key = p.agent_key
               AND q.status = 'approved' AND q.kind IN ('update', 'delete')
               AND q.decided_at >= p.decided_at
               AND lower(trim(json_extract(q.payload, '$.before.name')))
                   = lower(trim(json_extract(p.payload, CASE WHEN json_type(p.payload, '$.edited') = 'object'
                        THEN '$.edited.name' ELSE '$.draft.name' END)))
             ORDER BY q.decided_at, q.rowid LIMIT 1),
            -- ... else a fresh id.
            randomblob(16))
        ELSE p.target_skill_id
    END,
    p.kind,
    json_extract(p.payload, '$.before.name'),
    json_extract(p.payload, '$.before.description'),
    json_extract(p.payload, '$.before.body'),
    CASE WHEN p.kind = 'delete' THEN NULL
        WHEN json_type(p.payload, '$.edited') = 'object' THEN json_extract(p.payload, '$.edited.name')
        ELSE json_extract(p.payload, '$.draft.name') END,
    CASE WHEN p.kind = 'delete' THEN NULL
        WHEN json_type(p.payload, '$.edited') = 'object' THEN json_extract(p.payload, '$.edited.description')
        ELSE json_extract(p.payload, '$.draft.description') END,
    CASE WHEN p.kind = 'delete' THEN NULL
        WHEN json_type(p.payload, '$.edited') = 'object' THEN json_extract(p.payload, '$.edited.body')
        ELSE json_extract(p.payload, '$.draft.body') END,
    p.requested_by, p.requested_by_name,
    (SELECT m.role FROM tenant_members m
     WHERE m.tenant_id = p.tenant_id AND m.user_id = p.requested_by),
    'chat',
    p.origin_channel_kind, p.origin_guild_id, p.origin_channel_id, p.origin_thread_id,
    p.requested_via_run, p.source_excerpt,
    COALESCE(p.decided_at, p.created_at)
FROM skill_proposals p
WHERE p.status = 'approved'
ORDER BY COALESCE(p.decided_at, p.created_at), p.rowid;

-- One baseline per existing skill: its content at upgrade time.
INSERT INTO skill_revisions (tenant_id, agent_key, skill_id, action,
    after_name, after_description, after_body,
    actor_id, actor_role, via, created_at)
SELECT s.tenant_id, s.agent_key, s.id, 'baseline',
    s.name, s.description, s.body,
    s.updated_by,
    (SELECT m.role FROM tenant_members m
     WHERE m.tenant_id = s.tenant_id AND m.user_id = s.updated_by),
    'migration', s.updated_at
FROM agent_skills s
ORDER BY s.tenant_id, s.agent_key, s.name_key;

-- Pending proposals can no longer be approved.
UPDATE skill_proposals
SET status = 'expired', decided_at = strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now')
WHERE status = 'pending';
