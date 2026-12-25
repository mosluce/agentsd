-- Snapshot of the agent's tenant-local slug at the time a model call was
-- recorded, so usage pages can still name an agent after it was renamed or
-- deleted (multi-tenancy design D13). The slug is an identifier, not
-- content. NULL for rows recorded before this migration and for calls whose
-- agent was already gone when the call was recorded.
ALTER TABLE model_usage ADD COLUMN agent_slug TEXT;
