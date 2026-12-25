-- gdrive-share-link (design D4).
--
-- * `agents.drive_link_sharing_default`: whether files this agent creates in
--   Drive are shared as "anyone with the link can view"; on for every
--   existing agent.
-- * `drive_files.link_shared`: whether the platform set link sharing on the
--   file; 0 for every existing file (no retroactive sharing).

ALTER TABLE agents ADD COLUMN drive_link_sharing_default INTEGER NOT NULL DEFAULT 1
    CHECK (drive_link_sharing_default IN (0, 1));

ALTER TABLE drive_files ADD COLUMN link_shared INTEGER NOT NULL DEFAULT 0
    CHECK (link_shared IN (0, 1));
