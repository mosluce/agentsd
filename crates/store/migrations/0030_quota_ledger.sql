-- tenant-quota-topup (design D1): the tenant's top-up ledger. Append-only;
-- the top-up balance is SUM(amount_micros) over a tenant's rows.
--
-- `topup`      operator top-up (amount > 0), note required.
-- `adjust`     operator correction (amount < 0), note required.
-- `settlement` a closed UTC month's spend above the monthly quota taken from
--              the balance (amount <= 0, capped at the balance before it);
--              `month` is `YYYY-MM`, at most one per tenant and month.
--
-- No foreign key on the tenant, like `model_usage`: the rows outlive a
-- deleted tenant so the operator can reconcile what was sold. No payment
-- data and no conversation content.
CREATE TABLE tenant_quota_ledger (
    id            INTEGER PRIMARY KEY,
    tenant_id     TEXT    NOT NULL,
    kind          TEXT    NOT NULL CHECK (kind IN ('topup', 'adjust', 'settlement')),
    amount_micros INTEGER NOT NULL,
    month         TEXT,
    note          TEXT,
    created_at    TEXT    NOT NULL,
    CHECK (
        (kind = 'topup' AND amount_micros > 0 AND month IS NULL AND note IS NOT NULL)
        OR (kind = 'adjust' AND amount_micros < 0 AND month IS NULL AND note IS NOT NULL)
        OR (kind = 'settlement' AND amount_micros <= 0 AND month IS NOT NULL AND note IS NULL)
    )
);
CREATE INDEX idx_tenant_quota_ledger_tenant_at ON tenant_quota_ledger (tenant_id, created_at);
CREATE UNIQUE INDEX idx_tenant_quota_ledger_settlement
    ON tenant_quota_ledger (tenant_id, month) WHERE kind = 'settlement';
