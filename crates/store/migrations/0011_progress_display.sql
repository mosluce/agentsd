-- discord-progress-feedback (design D6): what a channel does with the
-- progress message of a chat run, per agent.
--
-- * `off`      no progress message (status reactions and typing only)
-- * `delete`   show progress while running, delete it on success (default)
-- * `collapse` collapse it into a one-line summary on success
-- * `keep`     keep the full step list on success
ALTER TABLE agents ADD COLUMN progress_display TEXT NOT NULL DEFAULT 'delete'
    CHECK (progress_display IN ('off', 'delete', 'collapse', 'keep'));
