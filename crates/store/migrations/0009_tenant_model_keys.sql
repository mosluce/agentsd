-- Tenant model API keys and credential source of usage
-- (tenant-byok-providers design D6, D7).
--
-- * `tenant_model_keys`: at most one key per tenant and provider. The key
--   is encrypted with the platform master key; the associated data binds
--   the ciphertext to `tenant_model_keys:{tenant_id}:{provider}`. Only a
--   display hint (prefix and last four characters) is kept in clear.
--   `key_version` increases on every replacement so cached providers and
--   status updates for an older key can be told apart. Deleted with the
--   tenant.
-- * `model_usage.credential_source`: whose credentials paid for the call.
--   Only `platform` rows count toward the monthly quota. Existing rows were
--   all made with platform credentials.
-- * `model_usage.priced`: 0 when the price table had no entry for the
--   model (possible only with a tenant key); the row's cost is then 0.

CREATE TABLE tenant_model_keys (
    tenant_id     TEXT NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    provider      TEXT NOT NULL CHECK (provider IN ('anthropic', 'openai')),
    encrypted_key BLOB NOT NULL,
    key_hint      TEXT NOT NULL,
    key_version   INTEGER NOT NULL DEFAULT 1,
    status        TEXT NOT NULL DEFAULT 'valid' CHECK (status IN ('valid', 'invalid')),
    status_reason TEXT,
    created_by    TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL,
    PRIMARY KEY (tenant_id, provider)
);

ALTER TABLE model_usage ADD COLUMN credential_source TEXT NOT NULL DEFAULT 'platform'
    CHECK (credential_source IN ('platform', 'tenant'));
ALTER TABLE model_usage ADD COLUMN priced INTEGER NOT NULL DEFAULT 1
    CHECK (priced IN (0, 1));
