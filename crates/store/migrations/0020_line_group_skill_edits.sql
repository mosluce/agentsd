-- line-group-skill-edit-mode D1: per-group skill edit mode. `owner_only`
-- (default) lets only linked owners change skills from the group; `auto`
-- lets anyone in the group. Additive: older binaries ignore the column.
ALTER TABLE line_group_claims
    ADD COLUMN skill_edits TEXT NOT NULL DEFAULT 'owner_only'
    CHECK (skill_edits IN ('owner_only', 'auto'));
