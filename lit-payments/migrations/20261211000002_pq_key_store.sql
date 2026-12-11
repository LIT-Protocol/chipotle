-- Post-quantum key-envelope storage service (`/pq/v1/*`).
--
-- Stores TEE-wrapped X-Wing / ML-KEM key seeds encrypted a SECOND time at rest
-- under Railway's pure-symmetric `PQ_STORE_ENCRYPTION_KEY` (AES-256-GCM, with
-- `key_id` + `owner_wallet` bound in AAD). Railway never sees plaintext PQ
-- seeds: the Lit Action wraps the random seed inside the Chipotle TEE before
-- POSTing here, and only an allowlisted Lit Action CID identity (proven via a
-- fresh EIP-191 signature from `Lit.Actions.getLitActionPrivateKey()`) can
-- fetch or rotate the stored envelope.

CREATE TABLE pq_key_envelopes (
    key_id                   TEXT   PRIMARY KEY,
    owner_wallet             TEXT   NOT NULL,
    pkp_id                   TEXT   NOT NULL,
    alg                      TEXT   NOT NULL,
    mode                     TEXT   NOT NULL CHECK (mode IN ('pkp-only', 'split')),
    public_key               TEXT   NOT NULL,
    allowed_action_addresses TEXT[] NOT NULL,
    wrapped_seed_nonce       BYTEA  NOT NULL,
    wrapped_seed_ciphertext  BYTEA  NOT NULL,
    created_at               BIGINT NOT NULL,
    updated_at               BIGINT NOT NULL,
    CHECK (cardinality(allowed_action_addresses) >= 1),
    CHECK (octet_length(wrapped_seed_nonce) = 12)
);

CREATE INDEX pq_key_envelopes_owner_idx ON pq_key_envelopes (owner_wallet);
CREATE INDEX pq_key_envelopes_pkp_idx   ON pq_key_envelopes (pkp_id);

-- Consumed single-use upload grants minted by `POST /pq/v1/upload_grant` and
-- atomically redeemed during `POST /pq/v1/keys` from inside the TEE.
CREATE TABLE pq_store_used_grants (
    grant_id   TEXT   PRIMARY KEY,
    expires_at BIGINT NOT NULL
);

CREATE INDEX pq_store_used_grants_expiry_idx ON pq_store_used_grants (expires_at);
