-- billing-accounts D1–D5: billing accounts pay for tenants' platform usage.
--
-- Purely additive. The tenant-level quota columns, `max_concurrent_runs` and
-- `tenant_quota_ledger` are left untouched (no longer written) so an older
-- binary can be redeployed. Existing tenants are assigned to accounts by the
-- one-time upgrade in `billing::upgrade` (it needs the configured default
-- quota to settle closed months first, so it cannot live here).

-- One per person (the owner). A future team plan adds a managers table and
-- drops the UNIQUE; nothing else changes. NULL overrides: platform default.
CREATE TABLE billing_accounts (
    id                   TEXT    NOT NULL PRIMARY KEY,
    owner_person_id      TEXT    NOT NULL UNIQUE,
    monthly_quota_micros INTEGER CHECK (monthly_quota_micros >= 0),
    max_concurrent_runs  INTEGER CHECK (max_concurrent_runs >= 1),
    cycle_anchor_day     INTEGER NOT NULL CHECK (cycle_anchor_day BETWEEN 1 AND 31),
    created_at           TEXT    NOT NULL,
    updated_at           TEXT    NOT NULL
);

-- An account's quota cycles, oldest first; the current one has the largest
-- `starts_at`. Rows are rolled forward lazily (INSERT OR IGNORE) and the
-- current row's `ends_at` moves when the operator changes the anchor.
-- `settled_micros` records the top-up settlement of a closed cycle.
CREATE TABLE billing_cycles (
    account_id     TEXT    NOT NULL REFERENCES billing_accounts (id),
    starts_at      TEXT    NOT NULL,
    ends_at        TEXT    NOT NULL,
    settled_micros INTEGER CHECK (settled_micros <= 0),
    settled_at     TEXT,
    PRIMARY KEY (account_id, starts_at),
    CHECK (ends_at > starts_at)
);

-- Account top-up ledger (same rules as tenant_quota_ledger, per cycle).
-- Rows copied from tenant_quota_ledger by the upgrade keep the tenant in
-- `source_tenant_id`; their settlements may share a cycle, so only native
-- settlements are unique per cycle.
CREATE TABLE billing_quota_ledger (
    id               INTEGER PRIMARY KEY,
    account_id       TEXT    NOT NULL,
    kind             TEXT    NOT NULL CHECK (kind IN ('topup', 'adjust', 'settlement')),
    amount_micros    INTEGER NOT NULL,
    cycle_start      TEXT,
    note             TEXT,
    source_tenant_id TEXT,
    created_at       TEXT    NOT NULL,
    CHECK (
        (kind = 'topup' AND amount_micros > 0 AND cycle_start IS NULL AND note IS NOT NULL)
        OR (kind = 'adjust' AND amount_micros < 0 AND cycle_start IS NULL AND note IS NOT NULL)
        OR (kind = 'settlement' AND amount_micros <= 0 AND cycle_start IS NOT NULL AND note IS NULL)
    )
);
CREATE INDEX idx_billing_quota_ledger_account ON billing_quota_ledger (account_id, id);
CREATE UNIQUE INDEX idx_billing_quota_ledger_settlement
    ON billing_quota_ledger (account_id, cycle_start)
    WHERE kind = 'settlement' AND source_tenant_id IS NULL;

-- The paying account (NULL only before the upgrade ran) and the payer's
-- optional per-cycle cap for this tenant.
ALTER TABLE tenants ADD COLUMN billing_account_id TEXT REFERENCES billing_accounts (id);
ALTER TABLE tenants ADD COLUMN cycle_sublimit_micros INTEGER CHECK (cycle_sublimit_micros >= 0);
CREATE INDEX idx_tenants_billing_account ON tenants (billing_account_id);

-- The account that paid for a usage row, fixed when the row is written
-- (billing-accounts D5): changing the payer later never moves past usage.
ALTER TABLE model_usage ADD COLUMN billing_account_id TEXT;
CREATE INDEX idx_model_usage_billing_account ON model_usage (billing_account_id, created_at);

CREATE TRIGGER model_usage_billing_account
AFTER INSERT ON model_usage
WHEN NEW.billing_account_id IS NULL
BEGIN
    UPDATE model_usage
       SET billing_account_id = (SELECT billing_account_id FROM tenants WHERE id = NEW.tenant_id)
     WHERE id = NEW.id;
END;

-- One-time data upgrades done by the binary (name → when).
CREATE TABLE data_upgrades (
    name    TEXT PRIMARY KEY,
    done_at TEXT NOT NULL
);
