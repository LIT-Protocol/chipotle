use crate::{
    actions,
    api::{self, ApiError, ApiResult},
    auth::{SameOrigin, Session},
    billing,
    chipotle::Chipotle,
    config::Config,
    crypto,
    models::{field, Manifest, Signed},
    subscriptions::{self, FREE_LIMIT},
};
use aes_gcm::{
    aead::{Aead, Payload},
    Aes256Gcm, KeyInit, Nonce,
};
use rand::RngCore;
use rocket::{http::Status, post, serde::json::Json, State};
use serde_json::{json, Value};
use sqlx::{PgPool, Postgres, Transaction};

fn unavailable(_: impl std::fmt::Display) -> ApiError {
    api::err(Status::BadGateway, "sponsorship_unavailable")
}
pub fn encrypt_key(key: &str, vault: &str, secret: &[u8; 32]) -> anyhow::Result<String> {
    let cipher = Aes256Gcm::new_from_slice(secret).map_err(|_| anyhow::anyhow!("invalid key"))?;
    let mut nonce = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let encrypted = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: key.as_bytes(),
                aad: vault.as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("encryption failed"))?;
    Ok(hex::encode(
        [nonce.as_slice(), encrypted.as_slice()].concat(),
    ))
}
pub fn decrypt_key(value: &str, vault: &str, secret: &[u8; 32]) -> anyhow::Result<String> {
    let bytes = hex::decode(value)?;
    if bytes.len() < 28 || bytes.len() > 1024 {
        anyhow::bail!("invalid encrypted key");
    }
    let cipher = Aes256Gcm::new_from_slice(secret).map_err(|_| anyhow::anyhow!("invalid key"))?;
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&bytes[..12]),
            Payload {
                msg: &bytes[12..],
                aad: vault.as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("decryption failed"))?;
    Ok(String::from_utf8(plaintext)?)
}
// Called with the vault lock held. An empty new group is safe even if a remote
// call succeeds and a later DB write fails: no key is handed out before commit.
async fn reconcile_locked(
    tx: &mut Transaction<'_, Postgres>,
    lit: &Chipotle,
    cfg: &Config,
    vault: &str,
    issue: bool,
    requested_cid: Option<&str>,
) -> Result<Option<String>, ApiError> {
    // Every plan, including Free, sponsors execution of enrolled secret actions.
    // Billing bounds storage; nothing is revoked when a subscription lapses.
    subscriptions::lock(tx, vault).await?;
    sqlx::query("WITH expired AS (UPDATE kc_execution_actions a SET removing=true WHERE a.vault_id=$1 AND NOT a.removing AND a.created_at < now()-interval '1 hour' AND NOT EXISTS(SELECT 1 FROM kc_secrets s WHERE s.vault_id=a.vault_id AND s.id=a.secret_id) RETURNING action_cid) INSERT INTO kc_audit(vault_id,event,object_hash) SELECT $1,'preparation_expired',action_cid FROM expired")
        .bind(vault).execute(&mut **tx).await.map_err(api::internal)?;

    let pending: Option<String> =
        sqlx::query_scalar("SELECT revoking_key FROM kc_execution_accounts WHERE vault_id=$1")
            .bind(vault)
            .fetch_optional(&mut **tx)
            .await
            .map_err(api::internal)?
            .flatten();
    if let Some(pending) = pending {
        let key =
            decrypt_key(&pending, vault, &cfg.usage_key_encryption_key).map_err(unavailable)?;
        lit.remove_usage_key(&key).await.map_err(unavailable)?;
        sqlx::query("UPDATE kc_execution_accounts SET revoking_key=NULL WHERE vault_id=$1")
            .bind(vault)
            .execute(&mut **tx)
            .await
            .map_err(api::internal)?;
        sqlx::query("INSERT INTO kc_audit(vault_id,event) VALUES($1,'execution_key_revoked')")
            .bind(vault)
            .execute(&mut **tx)
            .await
            .map_err(api::internal)?;
    }
    let account: Option<(i64, i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT group_id,secret_group_id,encrypted_key,scope_hash FROM kc_execution_accounts WHERE vault_id=$1",
    ).bind(vault).fetch_optional(&mut **tx).await.map_err(api::internal)?;
    let (group, secret_group, encrypted, old_hash) = if let Some(row) = account {
        row
    } else {
        if !issue {
            if requested_cid.is_some() {
                return Err(api::err(Status::Conflict, "execution_key_required"));
            }
            return Ok(None);
        }
        // Every authority release this vault has signed in with, so secrets created
        // under any of them stay manageable.
        let mut owner_cids: Vec<String> = sqlx::query_scalar(
            "SELECT authority_cid FROM kc_vault_authorities WHERE vault_id=$1 ORDER BY created_at",
        )
        .bind(vault)
        .fetch_all(&mut **tx)
        .await
        .map_err(api::internal)?;
        owner_cids.push(actions::cid(actions::PUBLIC_KEY));
        // Both groups are independent on-chain writes; issue them concurrently so
        // first sign-in pays for two transaction confirmations, not three.
        let (group, secret_group) = rocket::tokio::try_join!(
            lit.create_group(vault, &owner_cids),
            lit.create_group(vault, &[]),
        )
        .map_err(unavailable)?;
        sqlx::query(
            "INSERT INTO kc_execution_accounts(vault_id,group_id,secret_group_id) VALUES($1,$2,$3)",
        )
        .bind(vault)
        .bind(group)
        .bind(secret_group)
        .execute(&mut **tx)
        .await
        .map_err(api::internal)?;
        (group, secret_group, None, None)
    };
    let groups = vec![group, secret_group];
    let hash = crypto::digest(&json!(groups)).map_err(api::invalid)?;
    let existing_key = encrypted
        .as_deref()
        .map(|value| decrypt_key(value, vault, &cfg.usage_key_encryption_key))
        .transpose()
        .map_err(unavailable)?;
    // Keys issued before the Free plan carried only the owner group; bring
    // them up to the full scope without rebuilding a thousand-CID group.
    // Retrying an ambiguous response is idempotent.
    if old_hash.as_deref() != Some(&hash) {
        if let Some(key) = &existing_key {
            lit.update_usage_key(key, &groups)
                .await
                .map_err(unavailable)?;
            sqlx::query("UPDATE kc_execution_accounts SET scope_hash=$2 WHERE vault_id=$1")
                .bind(vault)
                .bind(&hash)
                .execute(&mut **tx)
                .await
                .map_err(api::internal)?;
        }
    }
    if !issue {
        retire_locked(tx, lit, vault, secret_group, None).await?;
        // Bulk group replacement is capped at 10 CIDs by Chipotle's contract.
        // Incremental addition has no such cap and is idempotent. A bounded batch
        // resumes abandoned enrollments in the worker. Foreground enrollment
        // applies only its requested CID; issuing a key never waits on backlog.
        let pending: Vec<String> = sqlx::query_scalar("SELECT action_cid FROM kc_execution_actions WHERE vault_id=$1 AND NOT applied AND NOT removing AND ($2::text IS NULL OR action_cid=$2) ORDER BY created_at,action_cid LIMIT 10")
            .bind(vault).bind(requested_cid).fetch_all(&mut **tx).await.map_err(api::internal)?;
        for cid in pending {
            lit.add_action(secret_group, &cid)
                .await
                .map_err(unavailable)?;
            sqlx::query(
                "UPDATE kc_execution_actions SET applied=true WHERE vault_id=$1 AND action_cid=$2",
            )
            .bind(vault)
            .bind(cid)
            .execute(&mut **tx)
            .await
            .map_err(api::internal)?;
        }
    }
    if !issue {
        return Ok(None);
    }
    if let Some(key) = existing_key {
        return Ok(Some(key));
    }
    let key = lit.create_usage_key(&groups).await.map_err(unavailable)?;
    let encrypted = encrypt_key(&key, vault, &cfg.usage_key_encryption_key).map_err(unavailable)?;
    sqlx::query(
        "UPDATE kc_execution_accounts SET encrypted_key=$2,scope_hash=$3 WHERE vault_id=$1",
    )
    .bind(vault)
    .bind(encrypted)
    .bind(hash)
    .execute(&mut **tx)
    .await
    .map_err(api::internal)?;
    sqlx::query("INSERT INTO kc_audit(vault_id,event) VALUES($1,'execution_key_issued')")
        .bind(vault)
        .execute(&mut **tx)
        .await
        .map_err(api::internal)?;
    Ok(Some(key))
}
/// Retires the group grants of deleted secrets, under the vault lock. Rows that
/// were never applied on chain are simply dropped. A removal that fails is
/// retried by the worker; after `MAX_REMOVE_ATTEMPTS` the row is abandoned, since
/// a grant for an action whose policy and ciphertext no longer exist authorizes
/// nothing, and the row must not occupy enrolment headroom forever. Failures
/// never block the caller: enrolment and key issuance proceed regardless.
const MAX_REMOVE_ATTEMPTS: i32 = 5;
async fn retire_locked(
    tx: &mut Transaction<'_, Postgres>,
    lit: &Chipotle,
    vault: &str,
    secret_group: i64,
    only_secret: Option<&str>,
) -> Result<(), ApiError> {
    sqlx::query(
        "DELETE FROM kc_execution_actions WHERE vault_id=$1 AND removing AND NOT applied AND ($2::text IS NULL OR secret_id=$2)",
    )
    .bind(vault)
    .bind(only_secret)
    .execute(&mut **tx)
    .await
    .map_err(api::internal)?;
    let pending: Vec<(String, String, i32)> = sqlx::query_as(
        "SELECT secret_id,action_cid,remove_attempts FROM kc_execution_actions WHERE vault_id=$1 AND removing AND applied AND ($2::text IS NULL OR secret_id=$2) ORDER BY created_at,action_cid LIMIT 10",
    )
    .bind(vault)
    .bind(only_secret)
    .fetch_all(&mut **tx)
    .await
    .map_err(api::internal)?;
    for (secret, cid, attempts) in pending {
        let removed = lit.remove_action(secret_group, &cid).await.is_ok();
        let event = if removed {
            "action_removed"
        } else if attempts + 1 >= MAX_REMOVE_ATTEMPTS {
            tracing::warn!("abandoning action removal after repeated failures");
            "action_removal_abandoned"
        } else {
            sqlx::query("UPDATE kc_execution_actions SET remove_attempts=remove_attempts+1 WHERE vault_id=$1 AND secret_id=$2")
                .bind(vault).bind(&secret).execute(&mut **tx).await.map_err(api::internal)?;
            continue;
        };
        sqlx::query("DELETE FROM kc_execution_actions WHERE vault_id=$1 AND secret_id=$2")
            .bind(vault)
            .bind(&secret)
            .execute(&mut **tx)
            .await
            .map_err(api::internal)?;
        sqlx::query("INSERT INTO kc_audit(vault_id,event,object_hash) VALUES($1,$2,$3)")
            .bind(vault)
            .bind(event)
            .bind(&cid)
            .execute(&mut **tx)
            .await
            .map_err(api::internal)?;
    }
    Ok(())
}
/// Foreground retirement of one deleted secret's grant. Called after the
/// deletion itself has committed; the vault lock serializes it with enrolment.
pub async fn retire(
    pool: &PgPool,
    lit: &Chipotle,
    vault: &str,
    secret: &str,
) -> Result<(), ApiError> {
    let _remote_work = crate::db::remote_work().await?;
    let mut tx = pool.begin().await.map_err(api::internal)?;
    subscriptions::lock(&mut tx, vault).await?;
    let group: Option<i64> =
        sqlx::query_scalar("SELECT secret_group_id FROM kc_execution_accounts WHERE vault_id=$1")
            .bind(vault)
            .fetch_optional(&mut *tx)
            .await
            .map_err(api::internal)?;
    if let Some(group) = group {
        retire_locked(&mut tx, lit, vault, group, Some(secret)).await?;
    }
    tx.commit().await.map_err(api::internal)
}
pub async fn reconcile(
    pool: &PgPool,
    lit: &Chipotle,
    cfg: &Config,
    vault: &str,
) -> Result<(), ApiError> {
    let _remote_work = crate::db::admit(crate::db::Work::Background).await?;
    let mut tx = pool.begin().await.map_err(api::internal)?;
    reconcile_locked(&mut tx, lit, cfg, vault, false, None).await?;
    tx.commit().await.map_err(api::internal)
}
#[post("/api/execution-key")]
pub async fn key(
    _origin: SameOrigin,
    session: Session,
    pool: &State<PgPool>,
    lit: &State<Chipotle>,
    cfg: &State<Config>,
) -> ApiResult<Value> {
    billing::reserve(pool, &format!("usage-key:{}", session.vault_id), 3600, 30).await?;
    let _remote_work = crate::db::remote_work().await?;
    let mut tx = pool.begin().await.map_err(api::internal)?;
    crate::registry::lock_session(&mut tx, &session).await?;
    let key = reconcile_locked(&mut tx, lit, cfg, &session.vault_id, true, None)
        .await?
        .ok_or_else(|| unavailable("missing key"))?;
    tx.commit().await.map_err(api::internal)?;
    Ok(Json(json!({"usageApiKey":key})))
}
#[post("/api/execution-key/rotate")]
pub async fn rotate(
    _origin: SameOrigin,
    session: Session,
    pool: &State<PgPool>,
    lit: &State<Chipotle>,
    cfg: &State<Config>,
) -> ApiResult<Value> {
    billing::reserve(
        pool,
        &format!("usage-rotate:{}", session.vault_id),
        86400,
        10,
    )
    .await?;
    let _remote_work = crate::db::remote_work().await?;
    let mut tx = pool.begin().await.map_err(api::internal)?;
    crate::registry::lock_session(&mut tx, &session).await?;
    subscriptions::lock(&mut tx, &session.vault_id).await?;
    let encrypted: Option<String> =
        sqlx::query_scalar("SELECT encrypted_key FROM kc_execution_accounts WHERE vault_id=$1")
            .bind(&session.vault_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(api::internal)?
            .flatten();
    // Persist the pending revocation before calling Chipotle. Retrying rotation
    // reconciles it; no success is returned until the old key is removed.
    if let Some(encrypted) = encrypted {
        sqlx::query("UPDATE kc_execution_accounts SET encrypted_key=NULL,revoking_key=$2 WHERE vault_id=$1 AND revoking_key IS NULL")
            .bind(&session.vault_id)
            .bind(encrypted)
            .execute(&mut *tx)
            .await
            .map_err(api::internal)?;
        sqlx::query(
            "INSERT INTO kc_audit(vault_id,event) VALUES($1,'execution_key_rotation_requested')",
        )
        .bind(&session.vault_id)
        .execute(&mut *tx)
        .await
        .map_err(api::internal)?;
    }
    tx.commit().await.map_err(api::internal)?;
    let mut tx = pool.begin().await.map_err(api::internal)?;
    crate::registry::lock_session(&mut tx, &session).await?;
    let key = reconcile_locked(&mut tx, lit, cfg, &session.vault_id, true, None)
        .await?
        .ok_or_else(|| unavailable("missing key"))?;
    tx.commit().await.map_err(api::internal)?;
    Ok(Json(json!({"usageApiKey":key})))
}
#[post("/api/actions", format = "json", data = "<body>")]
pub async fn enroll(
    _origin: SameOrigin,
    session: Session,
    body: crate::api::PrivateJson<Signed>,
    pool: &State<PgPool>,
    lit: &State<Chipotle>,
    cfg: &State<Config>,
) -> ApiResult<Value> {
    let vault = &session.vault_id;
    if field(&body.document, "kind").map_err(api::invalid)? != "manifest" {
        return Err(api::err(Status::BadRequest, "manifest_required"));
    }
    let manifest: Manifest =
        serde_json::from_value(body.document["manifest"].clone()).map_err(api::invalid)?;
    manifest.validate(cfg).map_err(api::invalid)?;
    // The manifest names the authority release that approved it; it must be one of
    // this vault's releases, and its receipt must verify under that release's key.
    let key = crate::authority::key_for(pool, lit, vault, &manifest.authority_cid).await?;
    crypto::verify_signed(&body, &key, vault).map_err(api::denied)?;
    let cid = field(&body.document, "actionCid")
        .map_err(api::invalid)?
        .to_owned();
    enroll_cid(&session, &manifest, &cid, pool, lit, cfg).await
}
/// Unsigned request to make a not-yet-approved secret action executable by the
/// vault's own execution key.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PrepareAction {
    pub manifest: Manifest,
    pub action_cid: String,
}
/// Enrolls a secret's derived action before the owner has signed its manifest.
///
/// The browser must execute the derived action once (its key-binding operation)
/// to learn the encryption key it encrypts the secret to, and only then can the
/// owner approve manifest, envelope and policy together with one signature. The
/// CID is a pure function of the manifest, the session is already authenticated,
/// and enrolment grants nothing to anyone: it only lets this vault's scoped
/// billing key run this vault's own action. The same capacity checks apply as
/// for a signed enrolment, so an owner cannot grow the sponsored group past the
/// plan's headroom by preparing actions that are never written.
#[post("/api/actions/prepare", format = "json", data = "<body>")]
pub async fn prepare(
    _origin: SameOrigin,
    session: Session,
    body: crate::api::PrivateJson<PrepareAction>,
    pool: &State<PgPool>,
    lit: &State<Chipotle>,
    cfg: &State<Config>,
) -> ApiResult<Value> {
    let vault = &session.vault_id;
    let PrepareAction {
        manifest,
        action_cid,
    } = body.into_inner();
    manifest.validate(cfg).map_err(api::invalid)?;
    // Must name one of this vault's authority releases (key_for enforces that);
    // the key itself is not needed because nothing is signed yet.
    crate::authority::key_for(pool, lit, vault, &manifest.authority_cid).await?;
    enroll_cid(&session, &manifest, &action_cid, pool, lit, cfg).await
}
async fn enroll_cid(
    session: &Session,
    manifest: &Manifest,
    cid: &str,
    pool: &PgPool,
    lit: &Chipotle,
    cfg: &Config,
) -> ApiResult<Value> {
    let vault = &session.vault_id;
    let _remote_work = crate::db::remote_work().await?;
    let mut tx = pool.begin().await.map_err(api::internal)?;
    crate::registry::lock_session(&mut tx, session).await?;
    let plan = subscriptions::require_capacity(&mut tx, vault, false).await?;
    let cids = actions::secret_cids(manifest).map_err(api::invalid)?;
    if manifest.vault_id != *vault || !cids.iter().any(|c| c == cid) {
        return Err(api::err(Status::Forbidden, "wrong_manifest"));
    }
    crate::authority::ensure_granted(&mut tx, lit, vault, &manifest.authority_cid).await?;
    let existing: Option<(String, bool)> = sqlx::query_as(
        "SELECT action_cid, removing OR (created_at < now()-interval '1 hour' AND NOT EXISTS(SELECT 1 FROM kc_secrets s WHERE s.vault_id=a.vault_id AND s.id=a.secret_id)) FROM kc_execution_actions a WHERE vault_id=$1 AND secret_id=$2",
    )
    .bind(vault)
    .bind(&manifest.secret_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(api::internal)?;
    if let Some((existing, expired)) = existing {
        if expired {
            return Err(api::err(
                Status::Conflict,
                "preparation_expired_create_again",
            ));
        }
        if existing != cid {
            return Err(api::err(Status::Conflict, "action_already_registered"));
        }
    } else {
        if actions::release(&manifest.release).is_none_or(|release| release.deprecated) {
            return Err(api::err(Status::BadRequest, "release_deprecated"));
        }
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM kc_execution_actions a WHERE vault_id=$1 AND NOT removing AND (created_at >= now()-interval '1 hour' OR EXISTS(SELECT 1 FROM kc_secrets s WHERE s.vault_id=a.vault_id AND s.id=a.secret_id))")
                .bind(vault)
                .fetch_one(&mut *tx)
                .await
                .map_err(api::internal)?;
        // Headroom for re-enrollment after deletes; kept small on Free so an
        // unpaid vault cannot grow the sponsored group far past its limit.
        let headroom = if plan.active { 100 } else { FREE_LIMIT };
        if count >= plan.secret_limit + headroom {
            return Err(api::err(Status::Conflict, "secret_limit_reached"));
        }
        sqlx::query(
            "INSERT INTO kc_execution_actions(vault_id,secret_id,action_cid) VALUES($1,$2,$3)",
        )
        .bind(vault)
        .bind(&manifest.secret_id)
        .bind(cid)
        .execute(&mut *tx)
        .await
        .map_err(api::internal)?;
        sqlx::query(
            "INSERT INTO kc_audit(vault_id,event,object_hash) VALUES($1,'action_enrolled',$2)",
        )
        .bind(vault)
        .bind(cid)
        .execute(&mut *tx)
        .await
        .map_err(api::internal)?;
    }
    // Commit desired scope first. A crash after the Chipotle write can then be
    // retried from durable state without leaving an untracked granted CID.
    tx.commit().await.map_err(api::internal)?;
    let mut tx = pool.begin().await.map_err(api::internal)?;
    crate::registry::lock_session(&mut tx, session).await?;
    reconcile_locked(&mut tx, lit, cfg, vault, false, Some(cid)).await?;
    tx.commit().await.map_err(api::internal)?;
    Ok(Json(json!({"ok":true})))
}
