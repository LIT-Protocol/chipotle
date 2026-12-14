//! Postgres persistence for `/pq/v1/*` key envelopes and single-use operation grants.

use anyhow::{Context, Result};
use serde::Serialize;
use sqlx::{FromRow, PgPool};

use super::PqStoreConfig;
use super::crypto::{decrypt_envelope, encrypt_envelope};

#[derive(Clone, Debug, FromRow)]
pub struct KeyEnvelopeRow {
    pub key_id: String,
    pub owner_wallet: String,
    pub pkp_id: String,
    pub alg: String,
    pub mode: String,
    pub wrap_source: String,
    pub public_key: String,
    pub allowed_action_addresses: Vec<String>,
    pub enc_key_version: i32,
    pub wrapped_seed_sha256: String,
    pub wrapped_seed_nonce: Vec<u8>,
    pub wrapped_seed_ciphertext: Vec<u8>,
    pub fetch_secret_sha256: Option<String>,
    pub lock_allowlist: bool,
    pub lock_owner_delete: bool,
    pub expires_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Public/account metadata view of a stored key.
/// Never includes `wrapped_seed_*` or `fetch_secret_sha256`.
#[derive(Clone, Debug, Serialize, FromRow)]
pub struct KeyMetadataRow {
    pub key_id: String,
    pub owner_wallet: String,
    pub pkp_id: String,
    pub alg: String,
    pub mode: String,
    pub wrap_source: String,
    pub public_key: String,
    pub allowed_action_addresses: Vec<String>,
    pub enc_key_version: i32,
    pub has_fetch_secret: bool,
    pub lock_allowlist: bool,
    pub lock_owner_delete: bool,
    pub expires_at: Option<i64>,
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
    pub wrap_source: &'a str,
    pub public_key: &'a str,
    pub allowed_action_addresses: &'a [String],
    pub enc_key_version: i32,
    pub wrapped_seed_sha256: &'a str,
    pub wrapped_seed_nonce: &'a [u8],
    pub wrapped_seed_ciphertext: &'a [u8],
    pub fetch_secret_sha256: Option<&'a str>,
    pub lock_allowlist: bool,
    pub lock_owner_delete: bool,
    pub key_expires_at: Option<i64>,
    pub now: i64,
    pub max_keys_per_account: i64,
    pub max_locked_keys_per_account: i64,
}

pub struct UpdateKeyEnvelope<'a> {
    pub grant_id: &'a str,
    pub grant_expires_at: i64,
    pub key_id: &'a str,
    pub owner_wallet: &'a str,
    pub action_address: &'a str,
    pub prev_wrapped_seed_sha256: &'a str,
    pub pkp_id: &'a str,
    pub mode: &'a str,
    pub wrap_source: &'a str,
    pub enc_key_version: i32,
    pub wrapped_seed_sha256: &'a str,
    pub wrapped_seed_nonce: &'a [u8],
    pub wrapped_seed_ciphertext: &'a [u8],
    pub now: i64,
}

#[derive(Debug)]
pub enum InsertKeyError {
    GrantAlreadyUsed,
    DuplicateKeyId,
    AccountLimitReached,
    LockedAccountLimitReached,
    Db(anyhow::Error),
}

#[derive(Debug)]
pub enum ActionOpError {
    GrantAlreadyUsed,
    Forbidden,
    CasConflict,
    Db(anyhow::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerMutateOutcome {
    Updated,
    Locked,
    NotFound,
}

/// Atomically serialize per-account quota checks, redeem the single-use `put`
/// grant, enforce total and locked-key quotas, and insert the key envelope.
pub async fn insert_key_with_grant(
    pool: &PgPool,
    new_key: &NewKeyEnvelope<'_>,
) -> std::result::Result<(), InsertKeyError> {
    let mut tx = pool
        .begin()
        .await
        .context("begin pq_store insert tx")
        .map_err(InsertKeyError::Db)?;

    // 1. Serialize per-account quota checks so concurrent creates cannot exceed the cap.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('pq_store_quota:' || $1))")
        .bind(new_key.owner_wallet)
        .execute(&mut *tx)
        .await
        .context("acquiring per-account pq_store quota advisory lock")
        .map_err(InsertKeyError::Db)?;

    // 2. Redeem the single-use grant first (UNIQUE PK rejects replays).
    let grant_res = sqlx::query(
        "INSERT INTO pq_store_used_grants (grant_id, expires_at) VALUES ($1, $2) \
         ON CONFLICT (grant_id) DO NOTHING",
    )
    .bind(new_key.grant_id)
    .bind(new_key.grant_expires_at)
    .execute(&mut *tx)
    .await
    .context("recording used put grant")
    .map_err(InsertKeyError::Db)?;

    if grant_res.rows_affected() == 0 {
        return Err(InsertKeyError::GrantAlreadyUsed);
    }

    // 3. Enforce per-account total row quota.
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

    // 4. Enforce separate locked-key quota when either lock flag is enabled.
    if new_key.lock_allowlist || new_key.lock_owner_delete {
        let locked_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pq_key_envelopes \
             WHERE owner_wallet = $1 AND (lock_allowlist OR lock_owner_delete)",
        )
        .bind(new_key.owner_wallet)
        .fetch_one(&mut *tx)
        .await
        .context("counting account locked pq keys")
        .map_err(InsertKeyError::Db)?;

        if locked_count >= new_key.max_locked_keys_per_account {
            return Err(InsertKeyError::LockedAccountLimitReached);
        }
    }

    // 5. Insert the double-encrypted envelope row.
    let insert_res = sqlx::query(
        "INSERT INTO pq_key_envelopes (
            key_id, owner_wallet, pkp_id, alg, mode, wrap_source, public_key,
            allowed_action_addresses, enc_key_version, wrapped_seed_sha256,
            wrapped_seed_nonce, wrapped_seed_ciphertext, fetch_secret_sha256,
            lock_allowlist, lock_owner_delete, expires_at, created_at, updated_at
         ) VALUES (
            $1, $2, $3, $4, $5, $6, $7,
            $8, $9, $10,
            $11, $12, $13,
            $14, $15, $16, $17, $17
         )
         ON CONFLICT (key_id) DO NOTHING",
    )
    .bind(new_key.key_id)
    .bind(new_key.owner_wallet)
    .bind(new_key.pkp_id)
    .bind(new_key.alg)
    .bind(new_key.mode)
    .bind(new_key.wrap_source)
    .bind(new_key.public_key)
    .bind(new_key.allowed_action_addresses)
    .bind(new_key.enc_key_version)
    .bind(new_key.wrapped_seed_sha256)
    .bind(new_key.wrapped_seed_nonce)
    .bind(new_key.wrapped_seed_ciphertext)
    .bind(new_key.fetch_secret_sha256)
    .bind(new_key.lock_allowlist)
    .bind(new_key.lock_owner_delete)
    .bind(new_key.key_expires_at)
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

/// Check whether `(owner_wallet, action_address)` is currently authorized for `key_id`.
/// Used when minting `fetch`, `update`, `delete`, or `rotate_actions` grants.
pub async fn is_action_authorized_for_owner_key(
    pool: &PgPool,
    key_id: &str,
    owner_wallet: &str,
    action_address: &str,
) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM pq_key_envelopes
            WHERE key_id = $1
              AND owner_wallet = $2
              AND $3 = ANY(allowed_action_addresses)
        )",
    )
    .bind(key_id)
    .bind(owner_wallet)
    .bind(action_address)
    .fetch_one(pool)
    .await
    .context("checking action authorization for pq key grant")
}

/// Atomically redeem a single-use `fetch` grant and load the key envelope row
/// only when `owner_wallet` and `action_address` both match.
pub async fn fetch_key_with_grant(
    pool: &PgPool,
    grant_id: &str,
    grant_expires_at: i64,
    key_id: &str,
    owner_wallet: &str,
    action_address: &str,
) -> std::result::Result<KeyEnvelopeRow, ActionOpError> {
    let mut tx = pool
        .begin()
        .await
        .context("begin pq_store fetch tx")
        .map_err(ActionOpError::Db)?;

    let grant_res = sqlx::query(
        "INSERT INTO pq_store_used_grants (grant_id, expires_at) VALUES ($1, $2) \
         ON CONFLICT (grant_id) DO NOTHING",
    )
    .bind(grant_id)
    .bind(grant_expires_at)
    .execute(&mut *tx)
    .await
    .context("recording used fetch grant")
    .map_err(ActionOpError::Db)?;

    if grant_res.rows_affected() == 0 {
        return Err(ActionOpError::GrantAlreadyUsed);
    }

    let row = sqlx::query_as::<_, KeyEnvelopeRow>(
        "SELECT key_id, owner_wallet, pkp_id, alg, mode, wrap_source, public_key,
                allowed_action_addresses, enc_key_version, wrapped_seed_sha256,
                wrapped_seed_nonce, wrapped_seed_ciphertext, fetch_secret_sha256,
                lock_allowlist, lock_owner_delete, expires_at, created_at, updated_at
         FROM pq_key_envelopes
         WHERE key_id = $1
           AND owner_wallet = $2
           AND $3 = ANY(allowed_action_addresses)",
    )
    .bind(key_id)
    .bind(owner_wallet)
    .bind(action_address)
    .fetch_optional(&mut *tx)
    .await
    .context("fetching pq_key_envelopes row with grant")
    .map_err(ActionOpError::Db)?;

    let Some(row) = row else {
        return Err(ActionOpError::Forbidden);
    };

    tx.commit()
        .await
        .context("committing pq_store fetch tx")
        .map_err(ActionOpError::Db)?;
    Ok(row)
}

/// Atomically redeem a single-use `update` grant and replace the envelope using
/// compare-and-swap on `prev_wrapped_seed_sha256`, `owner_wallet`, and
/// `action_address = ANY(allowed_action_addresses)`.
pub async fn update_key_with_grant(
    pool: &PgPool,
    upd: &UpdateKeyEnvelope<'_>,
) -> std::result::Result<(), ActionOpError> {
    let mut tx = pool
        .begin()
        .await
        .context("begin pq_store update tx")
        .map_err(ActionOpError::Db)?;

    let grant_res = sqlx::query(
        "INSERT INTO pq_store_used_grants (grant_id, expires_at) VALUES ($1, $2) \
         ON CONFLICT (grant_id) DO NOTHING",
    )
    .bind(upd.grant_id)
    .bind(upd.grant_expires_at)
    .execute(&mut *tx)
    .await
    .context("recording used update grant")
    .map_err(ActionOpError::Db)?;

    if grant_res.rows_affected() == 0 {
        return Err(ActionOpError::GrantAlreadyUsed);
    }

    let res = sqlx::query(
        "UPDATE pq_key_envelopes
         SET pkp_id = $4,
             mode = $5,
             wrap_source = $6,
             enc_key_version = $7,
             wrapped_seed_sha256 = $8,
             wrapped_seed_nonce = $9,
             wrapped_seed_ciphertext = $10,
             updated_at = $11
         WHERE key_id = $1
           AND owner_wallet = $2
           AND $3 = ANY(allowed_action_addresses)
           AND wrapped_seed_sha256 = $12",
    )
    .bind(upd.key_id)
    .bind(upd.owner_wallet)
    .bind(upd.action_address)
    .bind(upd.pkp_id)
    .bind(upd.mode)
    .bind(upd.wrap_source)
    .bind(upd.enc_key_version)
    .bind(upd.wrapped_seed_sha256)
    .bind(upd.wrapped_seed_nonce)
    .bind(upd.wrapped_seed_ciphertext)
    .bind(upd.now)
    .bind(upd.prev_wrapped_seed_sha256)
    .execute(&mut *tx)
    .await
    .context("updating pq_key_envelopes row with CAS")
    .map_err(ActionOpError::Db)?;

    if res.rows_affected() == 0 {
        let authorized: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM pq_key_envelopes
                WHERE key_id = $1
                  AND owner_wallet = $2
                  AND $3 = ANY(allowed_action_addresses)
            )",
        )
        .bind(upd.key_id)
        .bind(upd.owner_wallet)
        .bind(upd.action_address)
        .fetch_one(&mut *tx)
        .await
        .context("checking CAS conflict vs forbidden")
        .map_err(ActionOpError::Db)?;

        if authorized {
            return Err(ActionOpError::CasConflict);
        }
        return Err(ActionOpError::Forbidden);
    }

    tx.commit()
        .await
        .context("committing pq_store update tx")
        .map_err(ActionOpError::Db)?;
    Ok(())
}

/// Atomically redeem a single-use `delete` grant and hard-delete the row only
/// when `owner_wallet` and `action_address` both match.
pub async fn delete_key_by_action_with_grant(
    pool: &PgPool,
    grant_id: &str,
    grant_expires_at: i64,
    key_id: &str,
    owner_wallet: &str,
    action_address: &str,
) -> std::result::Result<(), ActionOpError> {
    let mut tx = pool
        .begin()
        .await
        .context("begin pq_store action delete tx")
        .map_err(ActionOpError::Db)?;

    let grant_res = sqlx::query(
        "INSERT INTO pq_store_used_grants (grant_id, expires_at) VALUES ($1, $2) \
         ON CONFLICT (grant_id) DO NOTHING",
    )
    .bind(grant_id)
    .bind(grant_expires_at)
    .execute(&mut *tx)
    .await
    .context("recording used delete grant")
    .map_err(ActionOpError::Db)?;

    if grant_res.rows_affected() == 0 {
        return Err(ActionOpError::GrantAlreadyUsed);
    }

    let res = sqlx::query(
        "DELETE FROM pq_key_envelopes
         WHERE key_id = $1
           AND owner_wallet = $2
           AND $3 = ANY(allowed_action_addresses)",
    )
    .bind(key_id)
    .bind(owner_wallet)
    .bind(action_address)
    .execute(&mut *tx)
    .await
    .context("deleting pq_key_envelopes row by action")
    .map_err(ActionOpError::Db)?;

    if res.rows_affected() == 0 {
        return Err(ActionOpError::Forbidden);
    }

    tx.commit()
        .await
        .context("committing pq_store action delete tx")
        .map_err(ActionOpError::Db)?;
    Ok(())
}

pub struct RotateActionsByAction<'a> {
    pub grant_id: &'a str,
    pub grant_expires_at: i64,
    pub key_id: &'a str,
    pub owner_wallet: &'a str,
    pub action_address: &'a str,
    pub new_allowed_actions: &'a [String],
    pub now: i64,
}

/// Action-signed successor path for locked keys: atomically redeem a
/// `rotate_actions` grant and replace `allowed_action_addresses` only when
/// `owner_wallet` and the signing `action_address` are currently allowlisted.
pub async fn rotate_actions_by_action_with_grant(
    pool: &PgPool,
    rot: &RotateActionsByAction<'_>,
) -> std::result::Result<(), ActionOpError> {
    let mut tx = pool
        .begin()
        .await
        .context("begin pq_store action rotate_actions tx")
        .map_err(ActionOpError::Db)?;

    let grant_res = sqlx::query(
        "INSERT INTO pq_store_used_grants (grant_id, expires_at) VALUES ($1, $2) \
         ON CONFLICT (grant_id) DO NOTHING",
    )
    .bind(rot.grant_id)
    .bind(rot.grant_expires_at)
    .execute(&mut *tx)
    .await
    .context("recording used rotate_actions grant")
    .map_err(ActionOpError::Db)?;

    if grant_res.rows_affected() == 0 {
        return Err(ActionOpError::GrantAlreadyUsed);
    }

    let res = sqlx::query(
        "UPDATE pq_key_envelopes
         SET allowed_action_addresses = $4,
             updated_at = $5
         WHERE key_id = $1
           AND owner_wallet = $2
           AND $3 = ANY(allowed_action_addresses)",
    )
    .bind(rot.key_id)
    .bind(rot.owner_wallet)
    .bind(rot.action_address)
    .bind(rot.new_allowed_actions)
    .bind(rot.now)
    .execute(&mut *tx)
    .await
    .context("rotating allowed_action_addresses by action")
    .map_err(ActionOpError::Db)?;

    if res.rows_affected() == 0 {
        return Err(ActionOpError::Forbidden);
    }

    tx.commit()
        .await
        .context("committing pq_store rotate_actions tx")
        .map_err(ActionOpError::Db)?;
    Ok(())
}

pub async fn list_keys_for_owner(pool: &PgPool, owner_wallet: &str) -> Result<Vec<KeyMetadataRow>> {
    sqlx::query_as::<_, KeyMetadataRow>(
        "SELECT key_id, owner_wallet, pkp_id, alg, mode, wrap_source, public_key,
                allowed_action_addresses, enc_key_version,
                (fetch_secret_sha256 IS NOT NULL) AS has_fetch_secret,
                lock_allowlist, lock_owner_delete, expires_at,
                created_at, updated_at
         FROM pq_key_envelopes
         WHERE owner_wallet = $1
         ORDER BY created_at DESC",
    )
    .bind(owner_wallet)
    .fetch_all(pool)
    .await
    .context("listing pq_key_envelopes metadata")
}

pub async fn update_allowed_actions_by_owner(
    pool: &PgPool,
    key_id: &str,
    owner_wallet: &str,
    allowed_action_addresses: &[String],
    now: i64,
) -> Result<OwnerMutateOutcome> {
    let mut tx = pool
        .begin()
        .await
        .context("begin update_allowed_actions tx")?;
    let res = sqlx::query(
        "UPDATE pq_key_envelopes
         SET allowed_action_addresses = $3,
             updated_at = $4
         WHERE key_id = $1
           AND owner_wallet = $2
           AND (NOT lock_allowlist OR (expires_at IS NOT NULL AND expires_at <= $4))",
    )
    .bind(key_id)
    .bind(owner_wallet)
    .bind(allowed_action_addresses)
    .bind(now)
    .execute(&mut *tx)
    .await
    .context("updating allowed_action_addresses by owner")?;

    if res.rows_affected() > 0 {
        tx.commit()
            .await
            .context("commit update_allowed_actions tx")?;
        return Ok(OwnerMutateOutcome::Updated);
    }

    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pq_key_envelopes WHERE key_id = $1 AND owner_wallet = $2)",
    )
    .bind(key_id)
    .bind(owner_wallet)
    .fetch_one(&mut *tx)
    .await
    .context("checking owner key existence after lock guard")?;

    if exists {
        Ok(OwnerMutateOutcome::Locked)
    } else {
        Ok(OwnerMutateOutcome::NotFound)
    }
}

pub async fn delete_key_for_owner(
    pool: &PgPool,
    key_id: &str,
    owner_wallet: &str,
    now: i64,
) -> Result<OwnerMutateOutcome> {
    let mut tx = pool
        .begin()
        .await
        .context("begin delete_key_for_owner tx")?;
    let res = sqlx::query(
        "DELETE FROM pq_key_envelopes
         WHERE key_id = $1
           AND owner_wallet = $2
           AND (NOT lock_owner_delete OR (expires_at IS NOT NULL AND expires_at <= $3))",
    )
    .bind(key_id)
    .bind(owner_wallet)
    .bind(now)
    .execute(&mut *tx)
    .await
    .context("deleting pq_key_envelopes row by owner")?;

    if res.rows_affected() > 0 {
        tx.commit()
            .await
            .context("commit delete_key_for_owner tx")?;
        return Ok(OwnerMutateOutcome::Updated);
    }

    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pq_key_envelopes WHERE key_id = $1 AND owner_wallet = $2)",
    )
    .bind(key_id)
    .bind(owner_wallet)
    .fetch_one(&mut *tx)
    .await
    .context("checking owner key existence after delete lock guard")?;

    if exists {
        Ok(OwnerMutateOutcome::Locked)
    } else {
        Ok(OwnerMutateOutcome::NotFound)
    }
}

/// Re-encrypt up to `batch_size` rows whose `enc_key_version != active_key_version`
/// under the currently active at-rest key version, CAS-guarded on both
/// `enc_key_version` and `wrapped_seed_sha256` so concurrent `rewrap` updates are
/// never clobbered.
pub async fn reencrypt_stale_envelopes(
    pool: &PgPool,
    store_cfg: &PqStoreConfig,
    batch_size: i64,
) -> Result<u64> {
    let active_version = store_cfg.active_key_version;
    let active_key = store_cfg.active_envelope_key()?;

    let rows = sqlx::query_as::<_, KeyEnvelopeRow>(
        "SELECT key_id, owner_wallet, pkp_id, alg, mode, wrap_source, public_key,
                allowed_action_addresses, enc_key_version, wrapped_seed_sha256,
                wrapped_seed_nonce, wrapped_seed_ciphertext, fetch_secret_sha256,
                lock_allowlist, lock_owner_delete, expires_at, created_at, updated_at
         FROM pq_key_envelopes
         WHERE enc_key_version <> $1
         LIMIT $2",
    )
    .bind(active_version)
    .bind(batch_size.max(1))
    .fetch_all(pool)
    .await
    .context("querying stale-version pq_key_envelopes rows")?;

    let mut reencrypted = 0u64;
    for row in rows {
        let Some(old_key) = store_cfg.envelope_key_for(row.enc_key_version) else {
            tracing::warn!(
                key_id = %row.key_id,
                enc_key_version = row.enc_key_version,
                "pq_store: skipping re-encrypt for row with unknown key version"
            );
            continue;
        };
        let plaintext = decrypt_envelope(
            old_key,
            row.enc_key_version,
            &row.key_id,
            &row.owner_wallet,
            &row.wrapped_seed_nonce,
            &row.wrapped_seed_ciphertext,
        )?;
        let (new_nonce, new_ct) = encrypt_envelope(
            active_key,
            active_version,
            &row.key_id,
            &row.owner_wallet,
            &plaintext,
        )?;
        let res = sqlx::query(
            "UPDATE pq_key_envelopes
             SET enc_key_version = $1,
                 wrapped_seed_nonce = $2,
                 wrapped_seed_ciphertext = $3
             WHERE key_id = $4
               AND enc_key_version = $5
               AND wrapped_seed_sha256 = $6",
        )
        .bind(active_version)
        .bind(&new_nonce)
        .bind(&new_ct)
        .bind(&row.key_id)
        .bind(row.enc_key_version)
        .bind(&row.wrapped_seed_sha256)
        .execute(pool)
        .await
        .context("updating re-encrypted pq_key_envelopes row")?;
        reencrypted += res.rows_affected();
    }
    Ok(reencrypted)
}

pub async fn purge_expired_grants(pool: &PgPool, cutoff_unix: i64) -> Result<u64> {
    let res = sqlx::query("DELETE FROM pq_store_used_grants WHERE expires_at < $1")
        .bind(cutoff_unix)
        .execute(pool)
        .await
        .context("purging expired pq_store_used_grants")?;
    Ok(res.rows_affected())
}
