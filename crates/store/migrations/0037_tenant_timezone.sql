-- workspace-timezone D1: an optional IANA time zone per workspace.
--
-- Purely additive. NULL (every existing and new tenant) means "not set":
-- runs show the current time in UTC and schedules default to UTC. Older
-- binaries list the tenant columns explicitly, so they ignore this one.
ALTER TABLE tenants ADD COLUMN timezone TEXT;
