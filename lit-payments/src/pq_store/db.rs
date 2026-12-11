//! Postgres persistence for `/pq/v1/*` key envelopes and single-use upload grants.

use anyhow::{Context, Result};
use serde::Serialize;
use sqlx::{FromRow, PgPool};

#[derive(Clone, Debug, FromRow)]
pub struct KeyEnvelopeRow {
    pub key_id: String,
    pub owner_wallet: String,
    pub pkp_id: String,
    pub alg: String,
    pub mode: String,
    pub public_key: String,
    pub allowed_action_addresses: Vec<String>,
    pub wrapped_seed_nonce: Vec<u8>,
    pub wrapped_seed_ciphertext: Vec<u8>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Public/account metadata view of a stored key. Never includes `wrapped_seed_*`.
#[derive(Clone, Debug, Serialize, FromRow)]
pub struct KeyMetadataRow {
    pub key_id: String,
    pub owner_wallet: String,
    pub pkp_id: String,
    pub alg: String,
    pub mode: String,
    pub public_key: String,
    pub allowed_action_addresses: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

pub struct NewKeyEnvelope<'a> {
    pub grant_id: &'a str,
    pub grant_expires_at: i64,
    pub key_id: &'a str,
    pub owner_wallet: &'a str,
    pub pkp_id: &'a str,
    pub alg: &'a str,
    pub mode: &'a str,
    pub public_key: &'a str,
    pub allowed_action_addresses: &'a [String],
    pub wrapped_seed_nonce: &'a [u8],
    pub wrapped_seed_ciphertext: &'a [u8],
    pub now: i64,
    pub max_keys_per_account: i64,
}

#[derive(Debug)]
pub enum InsertKeyError {
    GrantAlreadyUsed,
    DuplicateKeyId,
    AccountLimitReached,
    Db(anyhow::Error),
}

/// Atomically redeem a single-use upload grant, enforce the per-account quota,
/// and insert the double-encrypted key envelope row.
pub async fn insert_key_with_grant(
    pool: &PgPool,
    new_key: &NewKeyEnvelope<'_>,
) -> std::result::Result<(), InsertKeyError> {
    let mut tx = pool
        .begin()
        .await
        .context("begin pq_store insert tx")
        .map_err(InsertKeyError::Db)?;

    // 1. Redeem the single-use grant first (UNIQUE PK rejects replays).
    let grant_res = sqlx::query(
        "INSERT INTO pq_store_used_grants (grant_id, expires_at) VALUES ($1, $2) \
         ON CONFLICT (grant_id) DO NOTHING",
    )
    .bind(new_key.grant_id)
    .bind(new_key.grant_expires_at)
    .execute(&mut *tx)
    .await
    .context("recording used upload grant")
    .map_err(InsertKeyError::Db)?;

    if grant_res.rows_affected() == 0 {
        return Err(InsertKeyError::GrantAlreadyUsed);
    }

    // 2. Enforce per-account row quota.
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM pq_key_envelopes WHERE owner_wallet = $1")
            .bind(new_key.owner_wallet)
            .fetch_one(&mut *tx)
            .await
            .context("counting account pq keys")
            .map_err(InsertKeyError::Db)?;

    if count >= new_key.max_keys_per_account {
        return Err(InsertKeyError::AccountLimitReached);
    }

    // 3. Insert the envelope row.
    let insert_res = sqlx::query(
        "INSERT INTO pq_key_envelopes (
            key_id, owner_wallet, pkp_id, alg, mode, public_key,
            allowed_action_addresses, wrapped_seed_nonce, wrapped_seed_ciphertext,
            created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10)
         ON CONFLICT (key_id) DO NOTHING",
    )
    .bind(new_key.key_id)
    .bind(new_key.owner_wallet)
    .bind(new_key.pkp_id)
    .bind(new_key.alg)
    .bind(new_key.mode)
    .bind(new_key.public_key)
    .bind(new_key.allowed_action_addresses)
    .bind(new_key.wrapped_seed_nonce)
    .bind(new_key.wrapped_seed_ciphertext)
    .bind(new_key.now)
    .execute(&mut *tx)
    .await
    .context("inserting pq_key_envelopes row")
    .map_err(InsertKeyError::Db)?;

    if insert_res.rows_affected() == 0 {
        return Err(InsertKeyError::DuplicateKeyId);
    }

    tx.commit()
        .await
        .context("committing pq_store insert tx")
        .map_err(InsertKeyError::Db)?;
    Ok(())
}

pub async fn get_key_row(pool: &PgPool, key_id: &str) -> Result<Option<KeyEnvelopeRow>> {
    sqlx::query_as::<_, KeyEnvelopeRow>(
        "SELECT key_id, owner_wallet, pkp_id, alg, mode, public_key,
                allowed_action_addresses, wrapped_seed_nonce, wrapped_seed_ciphertext,
                created_at, updated_at
         FROM pq_key_envelopes
         WHERE key_id = $1",
    )
    .bind(key_id)
    .fetch_optional(pool)
    .await
    .context("fetching pq_key_envelopes row")
}

pub async fn update_key_envelope(
    pool: &PgPool,
    key_id: &str,
    pkp_id: &str,
    mode: &str,
    nonce: &[u8],
    ciphertext: &[u8],
    now: i64,
) -> Result<bool> {
    let res = sqlx::query(
        "UPDATE pq_key_envelopes
         SET pkp_id = $2,
             mode = $3,
             wrapped_seed_nonce = $4,
             wrapped_seed_ciphertext = $5,
             updated_at = $6
         WHERE key_id = $1",
    )
    .bind(key_id)
    .bind(pkp_id)
    .bind(mode)
    .bind(nonce)
    .bind(ciphertext)
    .bind(now)
    .execute(pool)
    .await
    .context("updating pq_key_envelopes row")?;
    Ok(res.rows_affected() > 0)
}

pub async fn list_keys_for_owner(pool: &PgPool, owner_wallet: &str) -> Result<Vec<KeyMetadataRow>> {
    sqlx::query_as::<_, KeyMetadataRow>(
        "SELECT key_id, owner_wallet, pkp_id, alg, mode, public_key,
                allowed_action_addresses, created_at, updated_at
         FROM pq_key_envelopes
         WHERE owner_wallet = $1
         ORDER BY created_at DESC",
    )
    .bind(owner_wallet)
    .fetch_all(pool)
    .await
    .context("listing pq_key_envelopes metadata")
}

pub async fn update_allowed_actions(
    pool: &PgPool,
    key_id: &str,
    owner_wallet: &str,
    allowed_action_addresses: &[String],
    now: i64,
) -> Result<bool> {
    let res = sqlx::query(
        "UPDATE pq_key_envelopes
         SET allowed_action_addresses = $3,
             updated_at = $4
         WHERE key_id = $1 AND owner_wallet = $2",
    )
    .bind(key_id)
    .bind(owner_wallet)
    .bind(allowed_action_addresses)
    .bind(now)
    .execute(pool)
    .await
    .context("updating allowed_action_addresses")?;
    Ok(res.rows_affected() > 0)
}

pub async fn delete_key_for_owner(pool: &PgPool, key_id: &str, owner_wallet: &str) -> Result<bool> {
    let res = sqlx::query("DELETE FROM pq_key_envelopes WHERE key_id = $1 AND owner_wallet = $2")
        .bind(key_id)
        .bind(owner_wallet)
        .execute(pool)
        .await
        .context("deleting pq_key_envelopes row by owner")?;
    Ok(res.rows_affected() > 0)
}

pub async fn delete_key_by_id(pool: &PgPool, key_id: &str) -> Result<bool> {
    let res = sqlx::query("DELETE FROM pq_key_envelopes WHERE key_id = $1")
        .bind(key_id)
        .execute(pool)
        .await
        .context("deleting pq_key_envelopes row by id")?;
    Ok(res.rows_affected() > 0)
}

pub async fn purge_expired_grants(pool: &PgPool, now: i64) -> Result<u64> {
    let res = sqlx::query("DELETE FROM pq_store_used_grants WHERE expires_at < $1")
        .bind(now)
        .execute(pool)
        .await
        .context("purging expired pq_store_used_grants")?;
    Ok(res.rows_affected())
}
