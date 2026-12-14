-- Post-quantum key-envelope storage service (`/pq/v1/*`).
--
-- Stores TEE-wrapped X-Wing / ML-KEM key seeds encrypted a SECOND time at rest
-- under Railway's versioned pure-symmetric `PQ_STORE_ENCRYPTION_KEY`
-- (AES-256-GCM, with key version, `key_id`, and `owner_wallet` bound in AAD).
-- Railway never sees plaintext PQ seeds: the Lit Action wraps the random seed
-- inside the Chipotle TEE before POSTing here, and every action-signed
-- operation (`put`, `fetch`, `update`, `delete`, `rotate_actions`) requires
-- BOTH an audience-bound, single-use tenant grant redeemed in
-- `pq_store_used_grants` AND a fresh signature from an allowlisted Lit Action
-- CID identity.

CREATE TABLE pq_key_envelopes (
    key_id                   TEXT    PRIMARY KEY,
    owner_wallet             TEXT    NOT NULL,
    pkp_id                   TEXT    NOT NULL,
    alg                      TEXT    NOT NULL,
    mode                     TEXT    NOT NULL,
    wrap_source              TEXT    NOT NULL DEFAULT 'dstack-k256-pkp/v1',
    public_key               TEXT    NOT NULL,
    allowed_action_addresses TEXT[]  NOT NULL,
    enc_key_version          INTEGER NOT NULL DEFAULT 1,
    wrapped_seed_sha256      TEXT    NOT NULL,
    wrapped_seed_nonce       BYTEA   NOT NULL,
    wrapped_seed_ciphertext  BYTEA   NOT NULL,
    fetch_secret_sha256      TEXT,
    lock_allowlist           BOOLEAN NOT NULL DEFAULT FALSE,
    lock_owner_delete        BOOLEAN NOT NULL DEFAULT FALSE,
    expires_at               BIGINT,
    created_at               BIGINT  NOT NULL,
    updated_at               BIGINT  NOT NULL,
    CHECK (cardinality(allowed_action_addresses) >= 1),
    CHECK (enc_key_version >= 1),
    CHECK (octet_length(wrapped_seed_nonce) = 12)
);

CREATE INDEX pq_key_envelopes_owner_idx ON pq_key_envelopes (owner_wallet);

-- Consumed single-use operation grants minted by `POST /pq/v1/grants` and
-- atomically redeemed during action-signed `/pq/v1/keys*` calls inside the
-- same Postgres transaction as the read/write/delete.
CREATE TABLE pq_store_used_grants (
    grant_id   TEXT   PRIMARY KEY,
    expires_at BIGINT NOT NULL
);

CREATE INDEX pq_store_used_grants_expiry_idx ON pq_store_used_grants (expires_at);
