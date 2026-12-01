//! Account controls remove stored data immediately; remote cleanup is durable.
use crate::{
    api::{self, ApiResult, PrivateJson},
    auth::{self, SameOrigin, Session},
    chipotle::Chipotle,
    config::Config,
    models::Signed,
    registry, sponsorship,
    stripe::Stripe,
    two_factor,
};
use rocket::{
    http::{Cookie, CookieJar, Status},
    post,
    serde::json::Json,
    State,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;

#[post("/auth/logout-everywhere")]
pub async fn logout_everywhere(
    _origin: SameOrigin,
    session: Session,
    pool: &State<PgPool>,
    cookies: &CookieJar<'_>,
) -> ApiResult<Value> {
    let mut tx = pool.begin().await.map_err(api::internal)?;
    registry::lock_session(&mut tx, &session).await?;
    sqlx::query("UPDATE kc_vaults SET session_epoch=session_epoch+1 WHERE id=$1")
        .bind(&session.vault_id)
        .execute(&mut *tx)
        .await
        .map_err(api::internal)?;
    sqlx::query("DELETE FROM kc_sessions WHERE vault_id=$1")
        .bind(&session.vault_id)
        .execute(&mut *tx)
        .await
        .map_err(api::internal)?;
    crate::two_factor::invalidate_pending(&mut tx, &session.vault_id).await?;
    sqlx::query("DELETE FROM kc_challenges WHERE vault_id=$1")
        .bind(&session.vault_id)
        .execute(&mut *tx)
        .await
        .map_err(api::internal)?;
    sqlx::query("INSERT INTO kc_audit(vault_id,event) VALUES($1,'signed_out_everywhere')")
        .bind(&session.vault_id)
        .execute(&mut *tx)
        .await
        .map_err(api::internal)?;
    tx.commit().await.map_err(api::internal)?;
    cookies.remove(Cookie::build(auth::COOKIE).path("/"));
    Ok(Json(json!({"ok":true})))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeleteVault {
    confirm_vault_id: String,
    /// Fresh owner approval for a `delete_account` challenge bound to this session.
    authorization: Signed,
    /// Authenticator or recovery code; required when two-factor login is enabled.
    #[serde(default)]
    code: Option<String>,
}
/// Deleting a vault is irreversible, so a session cookie alone is not enough:
/// it takes the same proof as turning off two-factor login. The owner approves
/// a single-use challenge bound to this session and operation, the approving
/// release must authenticate the vault's current owner set, and a vault with
/// two-factor login also needs a current code.
#[post("/api/account/delete", format = "json", data = "<body>")]
pub async fn delete_vault(
    _origin: SameOrigin,
    session: Session,
    body: PrivateJson<DeleteVault>,
    pool: &State<PgPool>,
    lit: &State<Chipotle>,
    cfg: &State<Config>,
    cookies: &CookieJar<'_>,
) -> ApiResult<Value> {
    if body.confirm_vault_id != session.vault_id {
        return Err(api::err(Status::BadRequest, "vault_confirmation_required"));
    }
    let vault = &session.vault_id;
    let keys = two_factor::verify_approval(pool, lit, &session, &body.authorization).await?;
    let second_factor: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM kc_two_factor WHERE vault_id=$1)")
            .bind(vault)
            .fetch_one(pool.inner())
            .await
            .map_err(api::internal)?;
    if second_factor {
        if body.code.is_none() {
            return Err(api::err(Status::Forbidden, "two_factor_code_required"));
        }
        // Counted outside the transaction so failed guesses are never rolled back.
        two_factor::attempts(pool, vault).await?;
    }
    let mut tx = pool.begin().await.map_err(api::internal)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(vault)
        .execute(&mut *tx)
        .await
        .map_err(api::internal)?;
    registry::lock_session(&mut tx, &session).await?;
    registry::check_current_credentials(&mut tx, vault, &keys).await?;
    two_factor::consume_approval(
        &mut tx,
        &session,
        &body.authorization,
        two_factor::Operation::DeleteAccount,
    )
    .await?;
    // Re-read under the vault lock: enabling two-factor serializes on it.
    if two_factor::enabled(&mut tx, vault).await? {
        let code = body
            .code
            .as_deref()
            .ok_or_else(|| api::err(Status::Forbidden, "two_factor_code_required"))?;
        two_factor::verify_code(&mut tx, cfg, vault, code).await?;
    }
    let keys: Vec<String> = sqlx::query_scalar("SELECT k FROM kc_execution_accounts CROSS JOIN LATERAL unnest(ARRAY[encrypted_key,revoking_key]) AS k WHERE vault_id=$1 AND k IS NOT NULL").bind(vault).fetch_all(&mut *tx).await.map_err(api::internal)?;
    let grants: Vec<Value> = sqlx::query_scalar("SELECT jsonb_build_object('group',a.secret_group_id,'cid',e.action_cid) FROM kc_execution_accounts a JOIN kc_execution_actions e USING(vault_id) WHERE a.vault_id=$1 UNION ALL SELECT jsonb_build_object('group',a.group_id,'cid',v.authority_cid) FROM kc_execution_accounts a JOIN kc_vault_authorities v USING(vault_id) WHERE a.vault_id=$1").bind(vault).fetch_all(&mut *tx).await.map_err(api::internal)?;
    let subscription: Option<String> =
        sqlx::query_scalar("SELECT subscription_id FROM kc_subscriptions WHERE vault_id=$1")
            .bind(vault)
            .fetch_optional(&mut *tx)
            .await
            .map_err(api::internal)?
            .flatten();
    let customer: Option<String> =
        sqlx::query_scalar("SELECT customer_id FROM kc_subscriptions WHERE vault_id=$1")
            .bind(vault)
            .fetch_optional(&mut *tx)
            .await
            .map_err(api::internal)?
            .flatten();
    sqlx::query("INSERT INTO kc_vault_deletions(vault_id,encrypted_keys,grants,subscription_id,customer_id) VALUES($1,$2,$3,$4,$5)").bind(vault).bind(keys).bind(json!(grants)).bind(subscription).bind(customer).execute(&mut *tx).await.map_err(api::internal)?;
    // The vault id is derived from its original root owner. Without a marker,
    // that root could register the id again in its initial state after the
    // owners had removed it, and any older signed owner set could be replayed
    // into the empty slot. Keep only a digest of the final owner set and whether
    // the root still belonged to it; a vault that never changed owners and was
    // never deleted before needs no marker at all.
    let credentials: Option<(String, Value)> = sqlx::query_as("SELECT r.policy_hash,p.signed->'document'->'owners' FROM kc_registry r JOIN kc_policies p ON p.hash=r.policy_hash WHERE r.scope=$1")
        .bind(format!("credentials:{vault}")).fetch_optional(&mut *tx).await.map_err(api::internal)?;
    let root: Value = sqlx::query_scalar("SELECT authority->'owner' FROM kc_vaults WHERE id=$1")
        .bind(vault)
        .fetch_one(&mut *tx)
        .await
        .map_err(api::internal)?;
    let root_owner = credentials.as_ref().is_none_or(|(_, owners)| {
        owners
            .as_array()
            .is_some_and(|owners| owners.contains(&root))
    });
    sqlx::query("INSERT INTO kc_vault_tombstones(vault_id,credentials_hash,root_owner) SELECT $1,$2,$3 WHERE $2::text IS NOT NULL OR EXISTS(SELECT 1 FROM kc_vault_tombstones WHERE vault_id=$1) ON CONFLICT(vault_id) DO UPDATE SET credentials_hash=$2,root_owner=$3,deleted_at=now()")
        .bind(vault).bind(credentials.map(|(hash, _)| hash)).bind(root_owner)
        .execute(&mut *tx).await.map_err(api::internal)?;
    // Registry references policies; envelopes cascade from secrets. No ciphertext,
    // owner credential or session is retained for remote-cleanup retries.
    for table in [
        "kc_sessions",
        "kc_challenges",
        "kc_two_factor_logins",
        "kc_two_factor_recovery",
        "kc_two_factor_setup",
        "kc_two_factor",
        "kc_registry",
        "kc_policies",
        "kc_secrets",
        "kc_execution_actions",
        "kc_execution_accounts",
        "kc_subscriptions",
        "kc_audit",
        "kc_used_requests",
        "kc_vault_authorities",
    ] {
        sqlx::query(&format!("DELETE FROM {table} WHERE vault_id=$1"))
            .bind(vault)
            .execute(&mut *tx)
            .await
            .map_err(api::internal)?;
    }
    sqlx::query("DELETE FROM kc_vaults WHERE id=$1")
        .bind(vault)
        .execute(&mut *tx)
        .await
        .map_err(api::internal)?;
    tx.commit().await.map_err(api::internal)?;
    cookies.remove(Cookie::build(auth::COOKIE).path("/"));
    Ok(Json(json!({"deleted":true,"remoteCleanupPending":true})))
}

#[derive(sqlx::FromRow)]
struct PendingDeletion {
    vault_id: String,
    encrypted_keys: Vec<String>,
    grants: Value,
    subscription_id: Option<String>,
    customer_id: Option<String>,
    created_at: time::OffsetDateTime,
    attempts: i32,
    billing_canceled: bool,
}
/// Minutes until the next cleanup attempt: 1, 2, 4 … capped at six hours.
fn backoff_minutes(attempts: i32) -> i64 {
    (1i64 << attempts.clamp(0, 9)).min(360)
}
/// After this many failures the row is reported at error level on every attempt:
/// billing or an execution key for a deleted account is still live.
const ALERT_AFTER_ATTEMPTS: i32 = 6;

pub async fn process_deletions(
    pool: &PgPool,
    lit: &Chipotle,
    cfg: &Config,
    stripe: &Stripe,
) -> anyhow::Result<()> {
    // Only rows that are due, so a deletion that keeps failing waits out its
    // backoff instead of occupying the batch ahead of every newer one.
    let rows = sqlx::query_as::<_, PendingDeletion>("SELECT vault_id,encrypted_keys,grants,subscription_id,customer_id,created_at,attempts,billing_canceled FROM kc_vault_deletions WHERE next_attempt_at<=now() ORDER BY next_attempt_at LIMIT 20").fetch_all(pool).await?;
    for PendingDeletion {
        vault_id: vault,
        encrypted_keys: keys,
        grants,
        subscription_id: subscription,
        customer_id: customer,
        created_at: generation,
        attempts,
        billing_canceled,
    } in rows
    {
        // Billing first and independently of key revocation: a deleted account
        // must stop being charged even while Lit cleanup is still failing.
        let billing = async {
            if billing_canceled {
                return Ok(());
            }
            if let Some(customer) = &customer {
                stripe.cancel_customer_billing(customer).await?;
            }
            if let Some(id) = &subscription {
                stripe.cancel_subscription(id).await?;
            }
            sqlx::query("UPDATE kc_vault_deletions SET billing_canceled=true WHERE vault_id=$1 AND created_at=$2")
                .bind(&vault).bind(generation).execute(pool).await?;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        let execution = async {
            // Never release the queue until every execution key is revoked.
            for encrypted in &keys {
                let key =
                    sponsorship::decrypt_key(encrypted, &vault, &cfg.usage_key_encryption_key)?;
                lit.remove_usage_key(&key).await?;
            }
            // No issued execution key remains. Orphan group membership carries
            // no billing access; removal also reverts if a prior response was lost.
            for grant in grants
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("invalid deletion grants"))?
            {
                let _ = lit
                    .remove_action(
                        grant["group"]
                            .as_i64()
                            .ok_or_else(|| anyhow::anyhow!("invalid deletion group"))?,
                        grant["cid"]
                            .as_str()
                            .ok_or_else(|| anyhow::anyhow!("invalid deletion cid"))?,
                    )
                    .await;
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;
        if billing.is_ok() && execution.is_ok() {
            sqlx::query("DELETE FROM kc_vault_deletions WHERE vault_id=$1 AND created_at=$2")
                .bind(&vault)
                .bind(generation)
                .execute(pool)
                .await?;
            continue;
        }
        sqlx::query("UPDATE kc_vault_deletions SET attempts=attempts+1,next_attempt_at=now()+make_interval(mins => $3) WHERE vault_id=$1 AND created_at=$2")
            .bind(&vault).bind(generation).bind(backoff_minutes(attempts) as i32).execute(pool).await?;
        // Stage names only: upstream error text can carry request material.
        let stage = match (billing.is_err(), execution.is_err()) {
            (true, true) => "billing_and_execution",
            (true, false) => "billing",
            _ => "execution",
        };
        if attempts + 1 >= ALERT_AFTER_ATTEMPTS {
            tracing::error!(
                operation = "account_deletion_cleanup",
                vault = %vault,
                stage,
                attempts = attempts + 1,
                "remote cleanup for a deleted account keeps failing; operator action needed"
            );
        } else {
            tracing::warn!(
                operation = "account_deletion_cleanup",
                vault = %vault,
                stage,
                attempts = attempts + 1,
                "remote cleanup pending; will retry"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cleanup_backoff_grows_and_is_capped() {
        assert_eq!(backoff_minutes(0), 1);
        assert_eq!(backoff_minutes(3), 8);
        assert_eq!(backoff_minutes(9), 360);
        assert_eq!(backoff_minutes(40), 360);
    }
    #[tokio::test]
    async fn session_revoked_while_waiting_for_vault_lock_cannot_mutate_account() {
        let Ok(database) = std::env::var("KEYCHAIN_TEST_DATABASE_URL") else {
            return;
        };
        let url = reqwest::Url::parse(&database).unwrap();
        assert!(
            matches!(url.host_str(), Some("localhost" | "127.0.0.1"))
                && url.path().contains("test")
        );
        let admin = PgPool::connect(&database).await.unwrap();
        let schema = format!("session_test_{}", crate::crypto::random_token());
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .unwrap();
        sqlx::query(&format!(
            "CREATE TABLE {schema}.kc_vaults(id TEXT PRIMARY KEY)"
        ))
        .execute(&admin)
        .await
        .unwrap();
        sqlx::query(&format!("CREATE TABLE {schema}.kc_sessions(vault_id TEXT,token_hash TEXT,expires_at TIMESTAMPTZ)")).execute(&admin).await.unwrap();
        let options: sqlx::postgres::PgConnectOptions = database.parse().unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_with(options.options([("search_path", schema.as_str())]))
            .await
            .unwrap();
        sqlx::query("INSERT INTO kc_vaults VALUES('vault')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO kc_sessions VALUES('vault','token',now()+interval '1 hour')")
            .execute(&pool)
            .await
            .unwrap();
        // The request guard accepted this session before the credential change.
        let stale = Session {
            vault_id: "vault".into(),
            token_hash: "token".into(),
        };
        let mut revoke = pool.begin().await.unwrap();
        registry::lock_vault(&mut revoke, "vault").await.unwrap();
        let waiter_pool = pool.clone();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn(async move {
            let mut tx = waiter_pool.begin().await.unwrap();
            started.send(()).unwrap();
            registry::lock_session(&mut tx, &stale)
                .await
                .map(|_| ())
                .map_err(|e| e.0)
        });
        waiting.await.unwrap();
        sqlx::query("DELETE FROM kc_sessions WHERE vault_id='vault'")
            .execute(&mut *revoke)
            .await
            .unwrap();
        revoke.commit().await.unwrap();
        assert_eq!(waiter.await.unwrap(), Err(Status::Unauthorized));
        pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
            .execute(&admin)
            .await
            .unwrap();
    }
}
