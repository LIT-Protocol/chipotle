-- Durable cleanup intent survives loss of the vault and all of its ciphertext.
-- Retain only what is needed to retire remote execution/billing resources.
CREATE TABLE kc_vault_deletions (
    vault_id TEXT PRIMARY KEY,
    encrypted_keys TEXT[] NOT NULL,
    grants JSONB NOT NULL,
    subscription_id TEXT,
    customer_id TEXT,
    event TEXT NOT NULL DEFAULT 'vault_deletion_requested',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE kc_vaults ADD COLUMN session_epoch BIGINT NOT NULL DEFAULT 0;
