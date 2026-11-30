-- A sign-in challenge sponsors a bounded number of bootstrap executions.
ALTER TABLE kc_challenges ADD COLUMN executions INT NOT NULL DEFAULT 0;

-- Remote cleanup retries back off per row, so a failing deletion cannot hold
-- the head of the queue and starve every later one.
ALTER TABLE kc_vault_deletions ADD COLUMN attempts INT NOT NULL DEFAULT 0;
ALTER TABLE kc_vault_deletions ADD COLUMN next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now();
ALTER TABLE kc_vault_deletions ADD COLUMN billing_canceled BOOLEAN NOT NULL DEFAULT false;
CREATE INDEX kc_vault_deletions_due ON kc_vault_deletions(next_attempt_at);

-- A deleted vault keeps no ciphertext, owner identities, policies or audit
-- history. It keeps this one row so the vault id cannot be re-registered in its
-- initial root-owner state by an owner the vault had removed, or re-seeded from
-- an older signed owner set. `credentials_hash` is the digest of the owner set
-- in force at deletion (NULL after a later root-only life); `root_owner` records
-- whether the original root was still an owner then.
CREATE TABLE kc_vault_tombstones (
    vault_id TEXT PRIMARY KEY,
    credentials_hash TEXT,
    root_owner BOOLEAN NOT NULL,
    deleted_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
