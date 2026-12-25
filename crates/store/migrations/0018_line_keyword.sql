-- line-group-keyword-trigger D1: tenant-level LINE settings. Purely
-- additive; older binaries never read this table.

-- One row per tenant that ever saved a LINE setting. `trigger_keyword` NULL
-- means the platform default (`oma`); it is stored as typed and compared
-- case-insensitively.
CREATE TABLE line_tenant_settings (
    tenant_id       TEXT PRIMARY KEY REFERENCES tenants (id) ON DELETE CASCADE,
    trigger_keyword TEXT,
    -- Discord user id of the console member who last saved it.
    updated_by      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);
