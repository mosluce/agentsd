-- owner-dm-agent (design 7, 7a): the tenant's default agent, which answers
-- direct messages from the tenant's owners. NULL = not set. No foreign key: a
-- composite `(id, default_agent_key) REFERENCES agents(tenant_id, agent_key)
-- ON DELETE SET NULL` would null `id` as well, so `TenantStore::delete_agent`
-- clears it instead and readers treat a key without an agent as not set.
ALTER TABLE tenants ADD COLUMN default_agent_key TEXT;

-- Existing tenants: their earliest agent becomes the default (ties broken by
-- key); tenants without agents stay unset.
UPDATE tenants SET default_agent_key = (
    SELECT a.agent_key FROM agents a
    WHERE a.tenant_id = tenants.id
    ORDER BY a.created_at, a.agent_key
    LIMIT 1
);
