use crate::{
    actions,
    api::{self, ApiError, ApiResult},
    auth::SameOrigin,
    chipotle::Chipotle,
    config::Config,
    crypto,
    models::Authority,
};
use rocket::{
    http::Status,
    post,
    request::{FromRequest, Outcome},
    serde::json::Json,
    Request, State,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
pub struct Peer(pub String);
#[rocket::async_trait]
impl<'r> FromRequest<'r> for Peer {
    type Error = ();
    async fn from_request(req: &'r Request<'_>) -> Outcome<Self, ()> {
        let peer = req.remote().map(|a| a.ip());
        let trusted = req
            .rocket()
            .state::<Config>()
            .is_some_and(|cfg| peer.is_some_and(|ip| cfg.trusts_proxy(ip)));
        let headers: Vec<_> = req.headers().get("X-Real-IP").collect();
        let ip = match client_ip(peer, trusted, &headers) {
            Ok(ip) => ip,
            Err(()) => return Outcome::Error((Status::BadRequest, ())),
        };
        Outcome::Success(Self(crypto::hash_bytes(ip.to_string().as_bytes())))
    }
}
// Railway documents X-Real-IP as the remote client IP. Consume it only from
// an explicitly configured edge peer; forwarded chains are never trusted.
fn client_ip(
    peer: Option<std::net::IpAddr>,
    trusted: bool,
    headers: &[&str],
) -> Result<std::net::IpAddr, ()> {
    if trusted {
        if headers.len() != 1 {
            return Err(());
        }
        headers[0].parse().map_err(|_| ())
    } else {
        peer.ok_or(())
    }
}

pub async fn reserve(pool: &PgPool, bucket: &str, period: i64, limit: i64) -> Result<(), ApiError> {
    let window = time::OffsetDateTime::now_utc().unix_timestamp() / period;
    let used=sqlx::query_scalar::<_,i64>("INSERT INTO kc_budgets(bucket,period_start,used) VALUES($1,$2,1) ON CONFLICT(bucket,period_start) DO UPDATE SET used=kc_budgets.used+1 WHERE kc_budgets.used<$3 RETURNING used")
        .bind(bucket).bind(window).bind(limit).fetch_optional(pool).await.map_err(api::internal)?;
    if used.is_none() {
        return Err(api::err(Status::TooManyRequests, "budget_exhausted"));
    }
    Ok(())
}
/// Reserves sponsored-execution budget for the authority key lookups a receipt
/// check is about to make. Only a lookup that is not already cached executes on
/// Lit, so an ordinary sign-in to a known vault costs nothing here; a brand-new
/// vault pays once per released authority version.
pub async fn reserve_key_lookups(
    pool: &PgPool,
    cfg: &Config,
    lit: &Chipotle,
    peer: &Peer,
    vault: &str,
    authority: &Authority,
) -> Result<(), ApiError> {
    for version in actions::authority_versions(authority).map_err(api::invalid)? {
        if lit.key_cached(&version.cid) {
            continue;
        }
        reserve(pool, "execution-global", 86400, cfg.daily_execution_limit).await?;
        reserve(
            pool,
            &format!("execution-ip:{}", peer.0),
            3600,
            cfg.peer_limit(cfg.hourly_ip_execution_limit),
        )
        .await?;
        reserve(
            pool,
            &format!("execution-vault:{vault}"),
            86400,
            cfg.daily_vault_execution_limit,
        )
        .await?;
    }
    Ok(())
}
/// Sponsored executions one sign-in challenge may spend: the newest release, the
/// vault's recorded release, and a retry of each after a transient Lit failure.
const EXECUTIONS_PER_CHALLENGE: i32 = 6;
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Execution {
    Authority {
        manifest: Authority,
        params: Value,
        /// Content hash of an archived authority release; defaults to the current one.
        #[serde(default)]
        template: Option<String>,
    },
}
#[post("/api/execute", format = "json", data = "<body>")]
pub async fn execute(
    _origin: SameOrigin,
    peer: Peer,
    body: crate::api::PrivateJson<Execution>,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    lit: &State<Chipotle>,
) -> ApiResult<Value> {
    let (code, params, vault) = match body.into_inner() {
        Execution::Authority {
            manifest,
            params,
            template,
        } => {
            manifest.validate(cfg).map_err(api::invalid)?;
            let vault = manifest.vault_id().map_err(api::invalid)?;
            let code = match template {
                Some(hash) => actions::authority_source_for(&manifest, &hash),
                None => actions::authority_source(&manifest),
            }
            .map_err(api::invalid)?;
            (code, params, vault)
        }
    };
    if params["document"]["kind"] != "login" || params["document"]["vaultId"] != vault {
        return Err(api::err(Status::Forbidden, "login_bootstrap_only"));
    }
    let challenge = params["document"]["challenge"].as_str().unwrap_or("");
    // A challenge is not a reusable execution voucher: each one sponsors a
    // bounded number of runs, counted atomically, and only while unclaimed.
    let pending = sqlx::query("UPDATE kc_challenges SET executions=executions+1 WHERE challenge=$1 AND vault_id=$2 AND expires_at>now() AND purpose='login' AND executions<$3")
        .bind(challenge).bind(&vault).bind(EXECUTIONS_PER_CHALLENGE).execute(pool.inner()).await.map_err(api::internal)?;
    if pending.rows_affected() != 1 {
        return Err(api::err(Status::Forbidden, "challenge_used_or_expired"));
    }
    // These counters bound the server-sponsored sign-in bootstrap only. User
    // keys execute directly on Chipotle and are subject to its shared billing.
    reserve(pool, "execution-global", 86400, cfg.daily_execution_limit).await?;
    reserve(
        pool,
        &format!("execution-ip:{}", peer.0),
        3600,
        cfg.peer_limit(cfg.hourly_ip_execution_limit),
    )
    .await?;
    reserve(
        pool,
        &format!("execution-vault:{vault}"),
        86400,
        cfg.daily_vault_execution_limit,
    )
    .await?;
    let response = lit
        .execute(&code, &params)
        .await
        .map_err(|_| api::err(Status::BadGateway, "lit_unavailable"))?;
    Ok(Json(
        json!({"actionCid":actions::cid(&code),"response":response}),
    ))
}

#[cfg(test)]
mod peer_tests {
    use super::client_ip;
    #[test]
    fn forwarding_requires_exact_trusted_peer_and_one_valid_address() {
        let peer = "10.0.0.1".parse().unwrap();
        assert_eq!(
            client_ip(Some(peer), false, &["203.0.113.9"]).unwrap(),
            peer
        );
        assert_eq!(
            client_ip(Some(peer), true, &["203.0.113.9"])
                .unwrap()
                .to_string(),
            "203.0.113.9"
        );
        for values in [
            vec![],
            vec!["garbage"],
            vec!["1.2.3.4, 5.6.7.8"],
            vec!["1.2.3.4", "5.6.7.8"],
        ] {
            assert!(client_ip(Some(peer), true, &values).is_err());
        }
    }
}
