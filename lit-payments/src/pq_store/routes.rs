//! HTTP routes for the post-quantum key-envelope store (`/pq/v1/*`).
//!
//! Grant minting (authenticated by Chipotle `BillingAuth` / `BillingOwnerAuth`):
//!   - `POST   /pq/v1/grants`                   — mint a single-use, audience- & tenant-bound op grant
//!
//! Direct TEE endpoints (authenticated by BOTH single-use op grant AND action CID EIP-191 sig):
//!   - `POST   /pq/v1/keys`                     — store a new wrappedSeed (`op: "put"`)
//!   - `POST   /pq/v1/keys/<key_id>/fetch`      — fetch wrappedSeed (`op: "fetch"` + optional `fetch_secret`)
//!   - `PUT    /pq/v1/keys/<key_id>`            — CAS-replace wrappedSeed during `rewrap` (`op: "update"`)
//!   - `POST   /pq/v1/keys/<key_id>/delete`     — hard-delete wrappedSeed (`op: "delete"`)
//!   - `POST   /pq/v1/keys/<key_id>/actions`    — action-signed allowlist successor path (`op: "rotate_actions"`)
//!
//! Account-management endpoints (authenticated by Chipotle `BillingAuth` / `BillingOwnerAuth`):
//!   - `GET    /pq/v1/keys`                     — list key metadata (never returns wrappedSeed or fetch_secret)
//!   - `PATCH  /pq/v1/keys/<key_id>/actions`    — owner updates allowlisted action CIDs (unless `lock_allowlist`)
//!   - `DELETE /pq/v1/keys/<key_id>`            — owner hard-deletes a key (unless `lock_owner_delete`)

use std::io::Cursor;
use std::sync::Arc;

use base64::Engine;
use lit_billing_core::billing_auth::{
    AuthError, AuthResolver, BillingAuth, BillingOwnerAuth, owner::key_controls_wallet,
};
use rocket::data::{Data, ToByteUnit};
use rocket::http::{ContentType, Status};
use rocket::request::Request;
use rocket::response::{self, Responder, Response};
use rocket::{Route, State, delete, get, patch, post, put, routes};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::crypto::{
    NONCE_LEN, OpGrantClaims, canonical_json, check_expiry_window, constant_time_eq_str,
    decode_hex_secret_32, decrypt_envelope, encrypt_envelope, is_lower_hex, is_valid_token_label,
    mint_op_grant, normalize_address, random_hex, recover_eip191_signer, sha256_hex,
    verify_op_grant,
};
use super::db::{
    self, ActionOpError, InsertKeyError, NewKeyEnvelope, OwnerMutateOutcome, RotateActionsByAction,
    UpdateKeyEnvelope,
};
use super::rate_limit::{PqStoreIpRateLimit, PqStoreRateLimiter};
use super::{
    MAX_ALLOWED_ACTIONS_PER_KEY, MAX_PUBLIC_KEY_BYTES, MAX_WRAPPED_CT_BYTES, MIN_PUBLIC_KEY_BYTES,
    MIN_WRAPPED_CT_BYTES, PROTOCOL_VERSION, PqStoreConfig, now_unix,
};
use crate::config::Config;

pub fn routes() -> Vec<Route> {
    routes![
        mint_grant,
        create_key,
        fetch_key,
        update_key,
        delete_key_by_action,
        rotate_actions_by_action,
        list_keys,
        update_actions_by_owner,
        delete_key_by_owner,
    ]
}

const ALLOWED_ALGS: &[&str] = &["X-Wing", "ML-KEM-768", "ML-KEM-1024"];
const SUPPORTED_AUTH_ALG: &str = "eip191-secp256k1";
const ALLOWED_WRAPPED_SEED_KEYS: &[&str] = &[
    "v",
    "alg",
    "mode",
    "wrapSource",
    "pkpId",
    "keyId",
    "authorizedDecryptor",
    "pkpMac",
    "iv",
    "ct",
];

/// JSON response with `Cache-Control: no-store`.
pub struct ApiReply {
    status: Status,
    body: Value,
}

impl ApiReply {
    fn ok(status: Status, body: Value) -> Self {
        Self { status, body }
    }

    fn err(status: Status, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            body: json!({
                "ok": false,
                "error": code,
                "message": message.into(),
            }),
        }
    }
}

impl<'r> Responder<'r, 'static> for ApiReply {
    fn respond_to(self, _: &'r Request<'_>) -> response::Result<'static> {
        let bytes = serde_json::to_vec(&self.body).unwrap_or_else(|_| b"{}".to_vec());
        Response::build()
            .status(self.status)
            .header(ContentType::JSON)
            .raw_header("Cache-Control", "no-store")
            .sized_body(bytes.len(), Cursor::new(bytes))
            .ok()
    }
}

// ---------------------------------------------------------------------------
// Request DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct MintGrantRequest {
    op: String,
    action_address: String,
    #[serde(default)]
    key_id: Option<String>,
    #[serde(default)]
    pkp_id: Option<String>,
    #[serde(default)]
    allow_lock: bool,
}

#[derive(Debug, Deserialize)]
struct ActionAuth {
    alg: String,
    expires_at: i64,
    signature: String,
}

#[derive(Debug, Deserialize)]
struct CreateKeyRequest {
    grant: String,
    key_id: String,
    pkp_id: String,
    alg: String,
    mode: String,
    wrap_source: String,
    public_key: String,
    wrapped_seed: Value,
    #[serde(default)]
    fetch_secret_sha256: Option<String>,
    #[serde(default)]
    lock_allowlist: bool,
    #[serde(default)]
    lock_owner_delete: bool,
    #[serde(default)]
    expires_at: Option<i64>,
    auth: ActionAuth,
}

#[derive(Debug, Deserialize)]
struct FetchKeyRequest {
    grant: String,
    #[serde(default)]
    fetch_secret: Option<String>,
    auth: ActionAuth,
}

#[derive(Debug, Deserialize)]
struct UpdateKeyRequest {
    grant: String,
    pkp_id: String,
    mode: String,
    wrap_source: String,
    prev_wrapped_seed_sha256: String,
    wrapped_seed: Value,
    auth: ActionAuth,
}

#[derive(Debug, Deserialize)]
struct DeleteByActionRequest {
    grant: String,
    auth: ActionAuth,
}

#[derive(Debug, Deserialize)]
struct RotateActionsByActionRequest {
    grant: String,
    allowed_action_addresses: Vec<String>,
    auth: ActionAuth,
}

#[derive(Debug, Deserialize)]
struct UpdateActionsRequest {
    allowed_action_addresses: Vec<String>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn require_store_config(cfg: &Config) -> Result<&PqStoreConfig, ApiReply> {
    cfg.pq_store.as_ref().ok_or_else(|| {
        ApiReply::err(
            Status::ServiceUnavailable,
            "pq_store_disabled",
            "Post-quantum key store is not configured on this service.",
        )
    })
}

async fn check_account_rate_limit(
    limiter: &PqStoreRateLimiter,
    owner_wallet: &str,
) -> Result<(), ApiReply> {
    if !limiter.check_account(owner_wallet).await {
        return Err(ApiReply::err(
            Status::TooManyRequests,
            "rate_limited",
            "Account rate limit exceeded — please slow down.",
        ));
    }
    Ok(())
}

async fn read_json_body<T: serde::de::DeserializeOwned>(
    data: Data<'_>,
    max_bytes: usize,
) -> Result<T, ApiReply> {
    // Read one byte past the limit so oversized bodies return 413 instead of truncating.
    let limit = (max_bytes + 1).bytes();
    let bytes =
        data.open(limit).into_bytes().await.map_err(|_| {
            ApiReply::err(Status::BadRequest, "invalid_body", "Could not read body.")
        })?;
    if !bytes.is_complete() || bytes.value.len() > max_bytes {
        return Err(ApiReply::err(
            Status::PayloadTooLarge,
            "payload_too_large",
            format!("Request body exceeds {max_bytes} bytes."),
        ));
    }
    serde_json::from_slice(&bytes.value).map_err(|_| {
        ApiReply::err(
            Status::BadRequest,
            "invalid_json",
            "Request body is not valid JSON matching the expected schema.",
        )
    })
}

/// Resolve BOTH `ApiKey` and `WalletSigned` credentials to the account's
/// canonical on-chain billing wallet address via `AccountConfig`.
///
/// - Rejects unregistered wallets (closing free-wallet quota abuse).
/// - Unifies ChainSecured accounts so `X-Wallet-Auth` (admin wallet) and
///   `X-Api-Key` (usage key) resolve to the exact same `owner_wallet`.
async fn resolve_owner_wallet(
    auth: &BillingAuth,
    resolver: &Arc<dyn AuthResolver>,
) -> Result<String, ApiReply> {
    let key_or_hash = match auth {
        BillingAuth::WalletSigned {
            api_key_hash_hex, ..
        } => api_key_hash_hex.as_str(),
        BillingAuth::ApiKey(key) => key.as_str(),
    };
    let identity = match resolver.resolve_api_key(key_or_hash).await {
        Ok(id) => id,
        Err(AuthError::Transient(msg)) => {
            tracing::warn!("pq_store: on-chain account resolver transient error: {msg}");
            return Err(ApiReply::err(
                Status::ServiceUnavailable,
                "auth_unavailable",
                "Account resolver temporarily unavailable.",
            ));
        }
        Err(_) => {
            return Err(ApiReply::err(
                Status::Unauthorized,
                "unauthorized",
                "Credentials could not be resolved to an on-chain Lit account.",
            ));
        }
    };
    normalize_address(&identity.wallet_address_hex).map_err(|_| {
        ApiReply::err(
            Status::InternalServerError,
            "invalid_account_wallet",
            "Resolved account wallet address is malformed.",
        )
    })
}

fn is_account_owner(auth: &BillingAuth, canonical_owner_wallet: &str) -> bool {
    match auth {
        // WalletSigned has already passed EIP-712 / EIP-1271 verification AND
        // on-chain AccountConfig resolution via `resolve_owner_wallet`.
        BillingAuth::WalletSigned { .. } => true,
        // For API keys, only the master key controls the billing wallet;
        // execute-only usage keys encode a distinct keypair.
        BillingAuth::ApiKey(key) => key_controls_wallet(key, canonical_owner_wallet),
    }
}

fn validate_auth_alg(alg: &str) -> Result<(), ApiReply> {
    if alg == SUPPORTED_AUTH_ALG {
        Ok(())
    } else {
        Err(ApiReply::err(
            Status::BadRequest,
            "unsupported_auth_alg",
            "Unsupported auth.alg; expected 'eip191-secp256k1'.",
        ))
    }
}

fn validate_alg(alg: &str) -> Result<(), ApiReply> {
    if ALLOWED_ALGS.contains(&alg) {
        Ok(())
    } else {
        Err(ApiReply::err(
            Status::BadRequest,
            "invalid_alg",
            "alg must be 'X-Wing', 'ML-KEM-768', or 'ML-KEM-1024'.",
        ))
    }
}

fn validate_label(field: &'static str, value: &str) -> Result<(), ApiReply> {
    if is_valid_token_label(value) {
        Ok(())
    } else {
        Err(ApiReply::err(
            Status::BadRequest,
            "invalid_descriptor",
            format!("{field} must be 1..=64 lowercase ASCII descriptor characters."),
        ))
    }
}

fn validate_public_key(public_key: &str) -> Result<(), ApiReply> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(public_key)
        .map_err(|_| {
            ApiReply::err(
                Status::BadRequest,
                "invalid_public_key",
                "public_key must be valid standard base64.",
            )
        })?;
    if !(MIN_PUBLIC_KEY_BYTES..=MAX_PUBLIC_KEY_BYTES).contains(&decoded.len()) {
        return Err(ApiReply::err(
            Status::BadRequest,
            "invalid_public_key",
            format!(
                "public_key decoded length must be between {MIN_PUBLIC_KEY_BYTES} and {MAX_PUBLIC_KEY_BYTES} bytes."
            ),
        ));
    }
    Ok(())
}

fn validate_allowed_actions(raw_list: &[String]) -> Result<Vec<String>, ApiReply> {
    if raw_list.is_empty() || raw_list.len() > MAX_ALLOWED_ACTIONS_PER_KEY {
        return Err(ApiReply::err(
            Status::BadRequest,
            "invalid_actions",
            format!(
                "allowed_action_addresses must contain 1 to {MAX_ALLOWED_ACTIONS_PER_KEY} addresses."
            ),
        ));
    }
    let mut normalized = Vec::with_capacity(raw_list.len());
    for raw in raw_list {
        let addr = normalize_address(raw).map_err(|_| {
            ApiReply::err(
                Status::BadRequest,
                "invalid_action_address",
                "Every entry in allowed_action_addresses must be a valid EVM address.",
            )
        })?;
        if !normalized.contains(&addr) {
            normalized.push(addr);
        }
    }
    Ok(normalized)
}

/// Strictly validate a `wrapped_seed` JSON envelope without rigidly pinning
/// inner `v` or `alg` on `update` (so future PQ-root rewraps need no server
/// migration). Rejects unknown fields, invalid base64, out-of-range IV/CT sizes,
/// malformed `authorizedDecryptor`, or invalid `pkpMac`.
fn validate_wrapped_seed_binding(
    wrapped_seed: &Value,
    expected_key_id: &str,
    expected_pkp_id: &str,
    expected_alg: Option<&str>,
    expected_mode: &str,
    expected_wrap_source: &str,
) -> Result<String, ApiReply> {
    let obj = wrapped_seed.as_object().ok_or_else(|| {
        ApiReply::err(
            Status::BadRequest,
            "invalid_wrapped_seed",
            "wrapped_seed must be a JSON object.",
        )
    })?;

    for key in obj.keys() {
        if !ALLOWED_WRAPPED_SEED_KEYS.contains(&key.as_str()) {
            return Err(ApiReply::err(
                Status::BadRequest,
                "invalid_wrapped_seed",
                format!("wrapped_seed contains unexpected field '{key}'."),
            ));
        }
    }

    let ws_v = obj.get("v").and_then(Value::as_u64);
    let ws_alg = obj.get("alg").and_then(Value::as_str);
    let ws_mode = obj.get("mode").and_then(Value::as_str);
    let ws_wrap_source = obj.get("wrapSource").and_then(Value::as_str);
    let ws_key_id = obj.get("keyId").and_then(Value::as_str);
    let ws_pkp_raw = obj.get("pkpId").and_then(Value::as_str);
    let ws_pkp_mac = obj.get("pkpMac").and_then(Value::as_str);
    let ws_iv = obj.get("iv").and_then(Value::as_str);
    let ws_ct = obj.get("ct").and_then(Value::as_str);

    if ws_v.is_none_or(|v| !(1..=9_007_199_254_740_991).contains(&v))
        || ws_mode != Some(expected_mode)
        || ws_wrap_source != Some(expected_wrap_source)
        || ws_key_id != Some(expected_key_id)
    {
        return Err(ApiReply::err(
            Status::BadRequest,
            "invalid_wrapped_seed",
            "wrapped_seed fields do not match request metadata.",
        ));
    }

    match (expected_alg, ws_alg) {
        (Some(exp), Some(actual)) if actual == exp => {}
        (None, Some(actual))
            if !actual.is_empty()
                && actual.len() <= 64
                && actual.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'+')
                }) => {}
        _ => {
            return Err(ApiReply::err(
                Status::BadRequest,
                "invalid_wrapped_seed",
                "wrapped_seed.alg is missing or invalid.",
            ));
        }
    }

    let ws_pkp = ws_pkp_raw
        .and_then(|s| normalize_address(s).ok())
        .ok_or_else(|| {
            ApiReply::err(
                Status::BadRequest,
                "invalid_wrapped_seed",
                "wrapped_seed.pkpId must be a valid EVM address.",
            )
        })?;
    if ws_pkp != expected_pkp_id {
        return Err(ApiReply::err(
            Status::BadRequest,
            "invalid_wrapped_seed",
            "wrapped_seed.pkpId does not match pkp_id.",
        ));
    }

    // authorizedDecryptor must be null or a canonical lowercase EVM address.
    match obj.get("authorizedDecryptor") {
        None | Some(Value::Null) => {}
        Some(Value::String(raw)) => match normalize_address(raw) {
            Ok(norm) if norm == *raw => {}
            _ => {
                return Err(ApiReply::err(
                    Status::BadRequest,
                    "invalid_wrapped_seed",
                    "wrapped_seed.authorizedDecryptor must be null or a lowercase 0x EVM address.",
                ));
            }
        },
        _ => {
            return Err(ApiReply::err(
                Status::BadRequest,
                "invalid_wrapped_seed",
                "wrapped_seed.authorizedDecryptor must be null or an EVM address string.",
            ));
        }
    }

    // pkpMac must be 64 lowercase hex characters (32-byte HMAC-SHA256).
    if ws_pkp_mac.is_none_or(|m| !is_lower_hex(m, 32)) {
        return Err(ApiReply::err(
            Status::BadRequest,
            "invalid_wrapped_seed",
            "wrapped_seed.pkpMac must be 64 lowercase hex characters.",
        ));
    }

    let iv_bytes = ws_iv
        .and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok())
        .ok_or_else(|| {
            ApiReply::err(
                Status::BadRequest,
                "invalid_wrapped_seed",
                "wrapped_seed.iv must be valid standard base64.",
            )
        })?;
    if iv_bytes.len() != NONCE_LEN {
        return Err(ApiReply::err(
            Status::BadRequest,
            "invalid_wrapped_seed",
            "wrapped_seed.iv must decode to 12 bytes.",
        ));
    }

    let ct_bytes = ws_ct
        .and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok())
        .ok_or_else(|| {
            ApiReply::err(
                Status::BadRequest,
                "invalid_wrapped_seed",
                "wrapped_seed.ct must be valid standard base64.",
            )
        })?;
    if !(MIN_WRAPPED_CT_BYTES..=MAX_WRAPPED_CT_BYTES).contains(&ct_bytes.len()) {
        return Err(ApiReply::err(
            Status::BadRequest,
            "invalid_wrapped_seed",
            format!(
                "wrapped_seed.ct must decode to {MIN_WRAPPED_CT_BYTES}..={MAX_WRAPPED_CT_BYTES} bytes."
            ),
        ));
    }

    canonical_json(wrapped_seed).map_err(|_| {
        ApiReply::err(
            Status::BadRequest,
            "invalid_wrapped_seed",
            "wrapped_seed must be canonical JSON (safe integers, no floats).",
        )
    })
}

fn log_db_error(op: &'static str, err: &anyhow::Error) {
    let code = err
        .downcast_ref::<sqlx::Error>()
        .and_then(|e| e.as_database_error())
        .and_then(|d| d.code().map(|c| c.to_string()));
    match code {
        Some(sqlstate) => tracing::warn!(op, sqlstate = %sqlstate, "pq_store db operation failed"),
        None => tracing::warn!(op, "pq_store db operation failed"),
    }
}

// ---------------------------------------------------------------------------
// 1. POST /pq/v1/grants — Mint a single-use, audience- & tenant-bound op grant
// ---------------------------------------------------------------------------

#[post("/pq/v1/grants", data = "<data>")]
#[allow(clippy::too_many_arguments)]
async fn mint_grant(
    _ip_rl: PqStoreIpRateLimit,
    auth: BillingAuth,
    data: Data<'_>,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    resolver: &State<Arc<dyn AuthResolver>>,
    limiter: &State<PqStoreRateLimiter>,
) -> ApiReply {
    let store_cfg = match require_store_config(cfg) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let req: MintGrantRequest = match read_json_body(data, store_cfg.max_body_bytes).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let owner_wallet = match resolve_owner_wallet(&auth, resolver).await {
        Ok(w) => w,
        Err(r) => return r,
    };
    if let Err(r) = check_account_rate_limit(limiter, &owner_wallet).await {
        return r;
    }

    let op = req.op.trim();
    if !matches!(op, "put" | "fetch" | "update" | "delete" | "rotate_actions") {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_op",
            "op must be one of 'put', 'fetch', 'update', 'delete', or 'rotate_actions'.",
        );
    }

    let is_owner = is_account_owner(&auth, &owner_wallet);
    // Only account owners (master key or ChainSecured admin wallet) can create,
    // overwrite, rotate allowlists, or delete keys. Execute-only usage keys may
    // only mint `fetch` grants for keys owned by their account.
    if op != "fetch" && !is_owner {
        return ApiReply::err(
            Status::Forbidden,
            "owner_required",
            "Account owner credentials are required to mint this grant.",
        );
    }

    let action_address = match normalize_address(&req.action_address) {
        Ok(a) => a,
        Err(_) => {
            return ApiReply::err(
                Status::BadRequest,
                "invalid_action_address",
                "action_address must be a valid EVM address.",
            );
        }
    };

    let (key_id, pkp_id, allow_lock, ttl) = if op == "put" {
        if req.key_id.is_some() {
            return ApiReply::err(
                Status::BadRequest,
                "unexpected_key_id",
                "key_id must be omitted when minting a 'put' grant.",
            );
        }
        let pkp_id = match req.pkp_id {
            Some(ref raw) if !raw.trim().is_empty() => match normalize_address(raw) {
                Ok(a) => Some(a),
                Err(_) => {
                    return ApiReply::err(
                        Status::BadRequest,
                        "invalid_pkp_id",
                        "pkp_id must be a valid EVM address.",
                    );
                }
            },
            _ => None,
        };
        (None, pkp_id, req.allow_lock, store_cfg.put_grant_ttl_secs)
    } else {
        if req.allow_lock {
            return ApiReply::err(
                Status::BadRequest,
                "invalid_allow_lock",
                "allow_lock is only valid for 'put' grants.",
            );
        }
        let Some(ref raw_key_id) = req.key_id else {
            return ApiReply::err(
                Status::BadRequest,
                "missing_key_id",
                "key_id is required for this grant op.",
            );
        };
        if !is_lower_hex(raw_key_id, 16) {
            return ApiReply::err(
                Status::BadRequest,
                "invalid_key_id",
                "key_id must be 32 lowercase hex characters.",
            );
        }
        // Verify this account owns the key AND `action_address` is allowlisted.
        match db::is_action_authorized_for_owner_key(
            pool,
            raw_key_id,
            &owner_wallet,
            &action_address,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => {
                return ApiReply::err(
                    Status::Forbidden,
                    "forbidden",
                    "Not authorized to mint a grant for this key and action.",
                );
            }
            Err(err) => {
                log_db_error("mint_grant_auth_check", &err);
                return ApiReply::err(
                    Status::ServiceUnavailable,
                    "storage_unavailable",
                    "Could not verify key authorization.",
                );
            }
        }
        (
            Some(raw_key_id.clone()),
            None,
            false,
            store_cfg.op_grant_ttl_secs,
        )
    };

    let now = now_unix();
    let claims = OpGrantClaims {
        v: PROTOCOL_VERSION,
        grant_id: random_hex(16),
        op: op.to_string(),
        owner_wallet: owner_wallet.clone(),
        action_address: action_address.clone(),
        key_id: key_id.clone(),
        pkp_id: pkp_id.clone(),
        aud: store_cfg.audience.clone(),
        allow_lock,
        expires_at: now + ttl,
    };
    let grant_key = match store_cfg.active_grant_key() {
        Ok(k) => k,
        Err(_) => {
            return ApiReply::err(
                Status::InternalServerError,
                "grant_mint_failed",
                "Grant signing key is unavailable.",
            );
        }
    };
    let token = match mint_op_grant(grant_key, &claims) {
        Ok(t) => t,
        Err(_) => {
            return ApiReply::err(
                Status::InternalServerError,
                "grant_mint_failed",
                "Failed to mint operation grant.",
            );
        }
    };

    ApiReply::ok(
        Status::Ok,
        json!({
            "ok": true,
            "grant": token,
            "grant_id": claims.grant_id,
            "op": claims.op,
            "owner_wallet": owner_wallet,
            "action_address": action_address,
            "key_id": key_id,
            "pkp_id": pkp_id,
            "aud": claims.aud,
            "allow_lock": allow_lock,
            "expires_at": claims.expires_at,
        }),
    )
}

// ---------------------------------------------------------------------------
// 2. POST /pq/v1/keys — Direct TEE post during `keygen`
// ---------------------------------------------------------------------------

#[post("/pq/v1/keys", data = "<data>")]
async fn create_key(
    _ip_rl: PqStoreIpRateLimit,
    data: Data<'_>,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    limiter: &State<PqStoreRateLimiter>,
) -> ApiReply {
    let store_cfg = match require_store_config(cfg) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let req: CreateKeyRequest = match read_json_body(data, store_cfg.max_body_bytes).await {
        Ok(r) => r,
        Err(r) => return r,
    };

    let now = now_unix();
    let grant = match verify_op_grant(&store_cfg.grant_keys, &req.grant, &store_cfg.audience, now) {
        Ok(g) if g.op == "put" && g.key_id.is_none() => g,
        _ => {
            return ApiReply::err(
                Status::Unauthorized,
                "invalid_grant",
                "Operation grant is invalid, expired, or wrong op.",
            );
        }
    };
    if let Err(r) = check_account_rate_limit(limiter, &grant.owner_wallet).await {
        return r;
    }

    if !is_lower_hex(&req.key_id, 16) {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_key_id",
            "key_id must be 32 lowercase hex characters.",
        );
    }
    let pkp_id = match normalize_address(&req.pkp_id) {
        Ok(a) => a,
        Err(_) => {
            return ApiReply::err(
                Status::BadRequest,
                "invalid_pkp_id",
                "pkp_id must be a valid EVM address.",
            );
        }
    };
    if let Some(ref pinned_pkp) = grant.pkp_id
        && pinned_pkp != &pkp_id
    {
        return ApiReply::err(
            Status::Forbidden,
            "pkp_mismatch",
            "pkp_id does not match the grant's pinned pkp_id.",
        );
    }
    if let Err(r) = validate_alg(&req.alg) {
        return r;
    }
    if let Err(r) = validate_label("mode", &req.mode) {
        return r;
    }
    if let Err(r) = validate_label("wrap_source", &req.wrap_source) {
        return r;
    }
    if let Err(r) = validate_public_key(&req.public_key) {
        return r;
    }
    let fetch_secret_sha256 = match req.fetch_secret_sha256 {
        Some(ref h) => {
            if !is_lower_hex(h, 32) {
                return ApiReply::err(
                    Status::BadRequest,
                    "invalid_fetch_secret_sha256",
                    "fetch_secret_sha256 must be 64 lowercase hex characters.",
                );
            }
            Some(h.as_str())
        }
        None => None,
    };
    if (req.lock_allowlist || req.lock_owner_delete) && !grant.allow_lock {
        return ApiReply::err(
            Status::Forbidden,
            "lock_not_permitted",
            "Creating a locked key requires a put grant minted with allow_lock=true.",
        );
    }
    if let Some(exp) = req.expires_at
        && (exp <= now + 60 || exp.unsigned_abs() > 9_007_199_254_740_991)
    {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_expires_at",
            "expires_at must be a future unix timestamp (> now + 60).",
        );
    }

    let wrapped_canonical = match validate_wrapped_seed_binding(
        &req.wrapped_seed,
        &req.key_id,
        &pkp_id,
        Some(&req.alg),
        &req.mode,
        &req.wrap_source,
    ) {
        Ok(c) => c,
        Err(r) => return r,
    };

    if let Err(r) = validate_auth_alg(&req.auth.alg) {
        return r;
    }
    if !check_expiry_window(req.auth.expires_at, now) {
        return ApiReply::err(
            Status::Unauthorized,
            "auth_expired",
            "Action signature timestamp is expired or out of bounds.",
        );
    }

    let public_key_sha256 = sha256_hex(req.public_key.as_bytes());
    let wrapped_sha256 = sha256_hex(wrapped_canonical.as_bytes());
    let signed_payload = match canonical_json(&json!({
        "v": PROTOCOL_VERSION,
        "domain": "lit-pq-store/put/v1",
        "aud": store_cfg.audience,
        "grantId": grant.grant_id,
        "keyId": req.key_id,
        "pkpId": pkp_id,
        "alg": req.alg,
        "mode": req.mode,
        "wrapSource": req.wrap_source,
        "publicKeySha256": public_key_sha256,
        "wrappedSeedSha256": wrapped_sha256,
        "fetchSecretSha256": fetch_secret_sha256,
        "lockAllowlist": req.lock_allowlist,
        "lockOwnerDelete": req.lock_owner_delete,
        "keyExpiresAt": req.expires_at,
        "expiresAt": req.auth.expires_at,
    })) {
        Ok(s) => s,
        Err(_) => {
            return ApiReply::err(
                Status::BadRequest,
                "invalid_auth_payload",
                "Could not canonicalize auth payload.",
            );
        }
    };

    let signer = match recover_eip191_signer(&signed_payload, &req.auth.signature) {
        Ok(addr) => format!("{addr:#x}"),
        Err(_) => {
            return ApiReply::err(
                Status::Unauthorized,
                "invalid_signature",
                "Action identity signature verification failed.",
            );
        }
    };
    if signer != grant.action_address {
        return ApiReply::err(
            Status::Forbidden,
            "action_mismatch",
            "Action identity does not match the grant.",
        );
    }

    let active_key = match store_cfg.active_envelope_key() {
        Ok(k) => k,
        Err(_) => {
            return ApiReply::err(
                Status::InternalServerError,
                "encryption_failed",
                "Active envelope encryption key is unavailable.",
            );
        }
    };
    let (nonce, ciphertext) = match encrypt_envelope(
        active_key,
        store_cfg.active_key_version,
        &req.key_id,
        &grant.owner_wallet,
        wrapped_canonical.as_bytes(),
    ) {
        Ok(pair) => pair,
        Err(_) => {
            return ApiReply::err(
                Status::InternalServerError,
                "encryption_failed",
                "Failed to encrypt envelope at rest.",
            );
        }
    };

    let allowed_actions = vec![grant.action_address.clone()];
    let new_key = NewKeyEnvelope {
        grant_id: &grant.grant_id,
        grant_expires_at: grant.expires_at,
        key_id: &req.key_id,
        owner_wallet: &grant.owner_wallet,
        pkp_id: &pkp_id,
        alg: &req.alg,
        mode: &req.mode,
        wrap_source: &req.wrap_source,
        public_key: &req.public_key,
        allowed_action_addresses: &allowed_actions,
        enc_key_version: store_cfg.active_key_version,
        wrapped_seed_sha256: &wrapped_sha256,
        wrapped_seed_nonce: &nonce,
        wrapped_seed_ciphertext: &ciphertext,
        fetch_secret_sha256,
        lock_allowlist: req.lock_allowlist,
        lock_owner_delete: req.lock_owner_delete,
        key_expires_at: req.expires_at,
        now,
        max_keys_per_account: store_cfg.max_keys_per_account,
        max_locked_keys_per_account: store_cfg.max_locked_keys_per_account,
    };

    match db::insert_key_with_grant(pool, &new_key).await {
        Ok(()) => ApiReply::ok(
            Status::Created,
            json!({
                "ok": true,
                "key_id": req.key_id,
                "owner_wallet": grant.owner_wallet,
                "pkp_id": pkp_id,
                "alg": req.alg,
                "mode": req.mode,
                "wrap_source": req.wrap_source,
                "enc_key_version": store_cfg.active_key_version,
                "wrapped_seed_sha256": wrapped_sha256,
                "has_fetch_secret": fetch_secret_sha256.is_some(),
                "lock_allowlist": req.lock_allowlist,
                "lock_owner_delete": req.lock_owner_delete,
                "expires_at": req.expires_at,
                "allowed_action_addresses": allowed_actions,
                "created_at": now,
            }),
        ),
        Err(InsertKeyError::GrantAlreadyUsed) => ApiReply::err(
            Status::Conflict,
            "grant_already_used",
            "Operation grant has already been redeemed.",
        ),
        Err(InsertKeyError::DuplicateKeyId) => ApiReply::err(
            Status::Conflict,
            "duplicate_key_id",
            "A key with this key_id already exists.",
        ),
        Err(InsertKeyError::AccountLimitReached) => ApiReply::err(
            Status::TooManyRequests,
            "account_key_limit",
            "Account has reached the maximum stored PQ keys limit.",
        ),
        Err(InsertKeyError::LockedAccountLimitReached) => ApiReply::err(
            Status::TooManyRequests,
            "locked_key_limit",
            "Account has reached the maximum locked PQ keys limit.",
        ),
        Err(InsertKeyError::Db(err)) => {
            log_db_error("create_key", &err);
            ApiReply::err(
                Status::ServiceUnavailable,
                "storage_unavailable",
                "Could not store key envelope.",
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 3. POST /pq/v1/keys/<key_id>/fetch — Direct TEE fetch during decrypt/rewrap
// ---------------------------------------------------------------------------

#[post("/pq/v1/keys/<key_id>/fetch", data = "<data>")]
async fn fetch_key(
    _ip_rl: PqStoreIpRateLimit,
    key_id: &str,
    data: Data<'_>,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    limiter: &State<PqStoreRateLimiter>,
) -> ApiReply {
    let store_cfg = match require_store_config(cfg) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !is_lower_hex(key_id, 16) {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_key_id",
            "key_id must be 32 lowercase hex characters.",
        );
    }
    let req: FetchKeyRequest = match read_json_body(data, store_cfg.max_body_bytes).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    if let Err(r) = validate_auth_alg(&req.auth.alg) {
        return r;
    }
    let now = now_unix();
    if !check_expiry_window(req.auth.expires_at, now) {
        return ApiReply::err(
            Status::Unauthorized,
            "auth_expired",
            "Action signature timestamp is expired or out of bounds.",
        );
    }

    let grant = match verify_op_grant(&store_cfg.grant_keys, &req.grant, &store_cfg.audience, now) {
        Ok(g) if g.op == "fetch" && g.key_id.as_deref() == Some(key_id) => g,
        _ => {
            return ApiReply::err(
                Status::Unauthorized,
                "invalid_grant",
                "Operation grant is invalid, expired, or wrong op/key.",
            );
        }
    };
    if let Err(r) = check_account_rate_limit(limiter, &grant.owner_wallet).await {
        return r;
    }

    let signed_payload = match canonical_json(&json!({
        "v": PROTOCOL_VERSION,
        "domain": "lit-pq-store/fetch/v1",
        "aud": store_cfg.audience,
        "grantId": grant.grant_id,
        "keyId": key_id,
        "expiresAt": req.auth.expires_at,
    })) {
        Ok(s) => s,
        Err(_) => {
            return ApiReply::err(
                Status::BadRequest,
                "invalid_auth_payload",
                "Could not canonicalize auth payload.",
            );
        }
    };

    let signer = match recover_eip191_signer(&signed_payload, &req.auth.signature) {
        Ok(addr) => format!("{addr:#x}"),
        Err(_) => {
            return ApiReply::err(
                Status::Unauthorized,
                "invalid_signature",
                "Action identity signature verification failed.",
            );
        }
    };
    if signer != grant.action_address {
        return ApiReply::err(
            Status::Forbidden,
            "forbidden",
            "Not authorized to access this key.",
        );
    }

    let row = match db::fetch_key_with_grant(
        pool,
        &grant.grant_id,
        grant.expires_at,
        key_id,
        &grant.owner_wallet,
        &signer,
    )
    .await
    {
        Ok(row) => row,
        Err(ActionOpError::GrantAlreadyUsed) => {
            return ApiReply::err(
                Status::Conflict,
                "grant_already_used",
                "Operation grant has already been redeemed.",
            );
        }
        Err(ActionOpError::Forbidden) | Err(ActionOpError::CasConflict) => {
            return ApiReply::err(
                Status::Forbidden,
                "forbidden",
                "Not authorized to access this key.",
            );
        }
        Err(ActionOpError::Db(err)) => {
            log_db_error("fetch_key", &err);
            return ApiReply::err(
                Status::ServiceUnavailable,
                "storage_unavailable",
                "Could not load key envelope.",
            );
        }
    };

    // Enforce optional non-EC per-key fetch secret and the pre-Q-Day EC-fetch kill switch.
    match row.fetch_secret_sha256.as_deref() {
        Some(expected_hash) => {
            let valid = req
                .fetch_secret
                .as_deref()
                .and_then(|s| decode_hex_secret_32(s).ok())
                .map(|bytes| sha256_hex(&bytes))
                .is_some_and(|got| constant_time_eq_str(&got, expected_hash));
            if !valid {
                return ApiReply::err(
                    Status::Forbidden,
                    "forbidden",
                    "Not authorized to access this key.",
                );
            }
        }
        None if store_cfg.disable_ec_fetch && req.auth.alg == SUPPORTED_AUTH_ALG => {
            return ApiReply::err(
                Status::Forbidden,
                "ec_fetch_disabled",
                "EC-only fetch authentication is disabled on this store; configure a non-EC fetch secret or PQ action credential.",
            );
        }
        None => {}
    }

    let Some(env_key) = store_cfg.envelope_key_for(row.enc_key_version) else {
        tracing::error!(
            enc_key_version = row.enc_key_version,
            "pq_store: missing envelope decryption key version in keyring"
        );
        return ApiReply::err(
            Status::InternalServerError,
            "decryption_failed",
            "Envelope encryption key version is not configured.",
        );
    };

    let plaintext = match decrypt_envelope(
        env_key,
        row.enc_key_version,
        &row.key_id,
        &row.owner_wallet,
        &row.wrapped_seed_nonce,
        &row.wrapped_seed_ciphertext,
    ) {
        Ok(p) => p,
        Err(_) => {
            tracing::error!("pq_store: failed to decrypt stored at-rest envelope");
            return ApiReply::err(
                Status::InternalServerError,
                "decryption_failed",
                "Stored envelope integrity check failed.",
            );
        }
    };
    let wrapped_seed: Value = match serde_json::from_slice(&plaintext) {
        Ok(v) => v,
        Err(_) => {
            return ApiReply::err(
                Status::InternalServerError,
                "corrupt_envelope",
                "Stored envelope JSON could not be decoded.",
            );
        }
    };

    ApiReply::ok(
        Status::Ok,
        json!({
            "ok": true,
            "key_id": row.key_id,
            "pkp_id": row.pkp_id,
            "alg": row.alg,
            "mode": row.mode,
            "wrap_source": row.wrap_source,
            "enc_key_version": row.enc_key_version,
            "wrapped_seed_sha256": row.wrapped_seed_sha256,
            "lock_allowlist": row.lock_allowlist,
            "lock_owner_delete": row.lock_owner_delete,
            "expires_at": row.expires_at,
            "wrapped_seed": wrapped_seed,
        }),
    )
}

// ---------------------------------------------------------------------------
// 4. PUT /pq/v1/keys/<key_id> — Direct TEE atomic CAS overwrite during `rewrap`
// ---------------------------------------------------------------------------

#[put("/pq/v1/keys/<key_id>", data = "<data>")]
async fn update_key(
    _ip_rl: PqStoreIpRateLimit,
    key_id: &str,
    data: Data<'_>,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    limiter: &State<PqStoreRateLimiter>,
) -> ApiReply {
    let store_cfg = match require_store_config(cfg) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !is_lower_hex(key_id, 16) {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_key_id",
            "key_id must be 32 lowercase hex characters.",
        );
    }
    let req: UpdateKeyRequest = match read_json_body(data, store_cfg.max_body_bytes).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    if let Err(r) = validate_auth_alg(&req.auth.alg) {
        return r;
    }
    let pkp_id = match normalize_address(&req.pkp_id) {
        Ok(a) => a,
        Err(_) => {
            return ApiReply::err(
                Status::BadRequest,
                "invalid_pkp_id",
                "pkp_id must be a valid EVM address.",
            );
        }
    };
    if let Err(r) = validate_label("mode", &req.mode) {
        return r;
    }
    if let Err(r) = validate_label("wrap_source", &req.wrap_source) {
        return r;
    }
    if !is_lower_hex(&req.prev_wrapped_seed_sha256, 32) {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_prev_hash",
            "prev_wrapped_seed_sha256 must be 64 lowercase hex characters.",
        );
    }

    let now = now_unix();
    if !check_expiry_window(req.auth.expires_at, now) {
        return ApiReply::err(
            Status::Unauthorized,
            "auth_expired",
            "Action signature timestamp is expired or out of bounds.",
        );
    }

    let grant = match verify_op_grant(&store_cfg.grant_keys, &req.grant, &store_cfg.audience, now) {
        Ok(g) if g.op == "update" && g.key_id.as_deref() == Some(key_id) => g,
        _ => {
            return ApiReply::err(
                Status::Unauthorized,
                "invalid_grant",
                "Operation grant is invalid, expired, or wrong op/key.",
            );
        }
    };
    if let Err(r) = check_account_rate_limit(limiter, &grant.owner_wallet).await {
        return r;
    }

    let wrapped_canonical = match validate_wrapped_seed_binding(
        &req.wrapped_seed,
        key_id,
        &pkp_id,
        None,
        &req.mode,
        &req.wrap_source,
    ) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let wrapped_sha256 = sha256_hex(wrapped_canonical.as_bytes());
    let signed_payload = match canonical_json(&json!({
        "v": PROTOCOL_VERSION,
        "domain": "lit-pq-store/update/v1",
        "aud": store_cfg.audience,
        "grantId": grant.grant_id,
        "keyId": key_id,
        "pkpId": pkp_id,
        "mode": req.mode,
        "wrapSource": req.wrap_source,
        "prevWrappedSeedSha256": req.prev_wrapped_seed_sha256,
        "wrappedSeedSha256": wrapped_sha256,
        "expiresAt": req.auth.expires_at,
    })) {
        Ok(s) => s,
        Err(_) => {
            return ApiReply::err(
                Status::BadRequest,
                "invalid_auth_payload",
                "Could not canonicalize auth payload.",
            );
        }
    };

    let signer = match recover_eip191_signer(&signed_payload, &req.auth.signature) {
        Ok(addr) => format!("{addr:#x}"),
        Err(_) => {
            return ApiReply::err(
                Status::Unauthorized,
                "invalid_signature",
                "Action identity signature verification failed.",
            );
        }
    };
    if signer != grant.action_address {
        return ApiReply::err(
            Status::Forbidden,
            "forbidden",
            "Not authorized to update this key.",
        );
    }

    let active_key = match store_cfg.active_envelope_key() {
        Ok(k) => k,
        Err(_) => {
            return ApiReply::err(
                Status::InternalServerError,
                "encryption_failed",
                "Active envelope encryption key is unavailable.",
            );
        }
    };
    let (nonce, ciphertext) = match encrypt_envelope(
        active_key,
        store_cfg.active_key_version,
        key_id,
        &grant.owner_wallet,
        wrapped_canonical.as_bytes(),
    ) {
        Ok(pair) => pair,
        Err(_) => {
            return ApiReply::err(
                Status::InternalServerError,
                "encryption_failed",
                "Failed to encrypt updated envelope at rest.",
            );
        }
    };

    let upd = UpdateKeyEnvelope {
        grant_id: &grant.grant_id,
        grant_expires_at: grant.expires_at,
        key_id,
        owner_wallet: &grant.owner_wallet,
        action_address: &signer,
        prev_wrapped_seed_sha256: &req.prev_wrapped_seed_sha256,
        pkp_id: &pkp_id,
        mode: &req.mode,
        wrap_source: &req.wrap_source,
        enc_key_version: store_cfg.active_key_version,
        wrapped_seed_sha256: &wrapped_sha256,
        wrapped_seed_nonce: &nonce,
        wrapped_seed_ciphertext: &ciphertext,
        now,
    };

    match db::update_key_with_grant(pool, &upd).await {
        Ok(()) => ApiReply::ok(
            Status::Ok,
            json!({
                "ok": true,
                "key_id": key_id,
                "pkp_id": pkp_id,
                "mode": req.mode,
                "wrap_source": req.wrap_source,
                "enc_key_version": store_cfg.active_key_version,
                "wrapped_seed_sha256": wrapped_sha256,
                "updated_at": now,
            }),
        ),
        Err(ActionOpError::GrantAlreadyUsed) => ApiReply::err(
            Status::Conflict,
            "grant_already_used",
            "Operation grant has already been redeemed.",
        ),
        Err(ActionOpError::CasConflict) => ApiReply::err(
            Status::Conflict,
            "cas_conflict",
            "Key envelope changed concurrently (prev_wrapped_seed_sha256 mismatch); retry rewrap.",
        ),
        Err(ActionOpError::Forbidden) => ApiReply::err(
            Status::Forbidden,
            "forbidden",
            "Not authorized to update this key.",
        ),
        Err(ActionOpError::Db(err)) => {
            log_db_error("update_key_write", &err);
            ApiReply::err(
                Status::ServiceUnavailable,
                "storage_unavailable",
                "Could not update key envelope.",
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 5. POST /pq/v1/keys/<key_id>/delete — Direct TEE hard-delete
// ---------------------------------------------------------------------------

#[post("/pq/v1/keys/<key_id>/delete", data = "<data>")]
async fn delete_key_by_action(
    _ip_rl: PqStoreIpRateLimit,
    key_id: &str,
    data: Data<'_>,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    limiter: &State<PqStoreRateLimiter>,
) -> ApiReply {
    let store_cfg = match require_store_config(cfg) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !is_lower_hex(key_id, 16) {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_key_id",
            "key_id must be 32 lowercase hex characters.",
        );
    }
    let req: DeleteByActionRequest = match read_json_body(data, store_cfg.max_body_bytes).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    if let Err(r) = validate_auth_alg(&req.auth.alg) {
        return r;
    }
    let now = now_unix();
    if !check_expiry_window(req.auth.expires_at, now) {
        return ApiReply::err(
            Status::Unauthorized,
            "auth_expired",
            "Action signature timestamp is expired or out of bounds.",
        );
    }

    let grant = match verify_op_grant(&store_cfg.grant_keys, &req.grant, &store_cfg.audience, now) {
        Ok(g) if g.op == "delete" && g.key_id.as_deref() == Some(key_id) => g,
        _ => {
            return ApiReply::err(
                Status::Unauthorized,
                "invalid_grant",
                "Operation grant is invalid, expired, or wrong op/key.",
            );
        }
    };
    if let Err(r) = check_account_rate_limit(limiter, &grant.owner_wallet).await {
        return r;
    }

    let signed_payload = match canonical_json(&json!({
        "v": PROTOCOL_VERSION,
        "domain": "lit-pq-store/delete/v1",
        "aud": store_cfg.audience,
        "grantId": grant.grant_id,
        "keyId": key_id,
        "expiresAt": req.auth.expires_at,
    })) {
        Ok(s) => s,
        Err(_) => {
            return ApiReply::err(
                Status::BadRequest,
                "invalid_auth_payload",
                "Could not canonicalize auth payload.",
            );
        }
    };

    let signer = match recover_eip191_signer(&signed_payload, &req.auth.signature) {
        Ok(addr) => format!("{addr:#x}"),
        Err(_) => {
            return ApiReply::err(
                Status::Unauthorized,
                "invalid_signature",
                "Action identity signature verification failed.",
            );
        }
    };
    if signer != grant.action_address {
        return ApiReply::err(
            Status::Forbidden,
            "forbidden",
            "Not authorized to delete this key.",
        );
    }

    match db::delete_key_by_action_with_grant(
        pool,
        &grant.grant_id,
        grant.expires_at,
        key_id,
        &grant.owner_wallet,
        &signer,
    )
    .await
    {
        Ok(()) => ApiReply::ok(
            Status::Ok,
            json!({ "ok": true, "deleted": true, "key_id": key_id }),
        ),
        Err(ActionOpError::GrantAlreadyUsed) => ApiReply::err(
            Status::Conflict,
            "grant_already_used",
            "Operation grant has already been redeemed.",
        ),
        Err(ActionOpError::Forbidden) | Err(ActionOpError::CasConflict) => ApiReply::err(
            Status::Forbidden,
            "forbidden",
            "Not authorized to delete this key.",
        ),
        Err(ActionOpError::Db(err)) => {
            log_db_error("delete_key_action_write", &err);
            ApiReply::err(
                Status::ServiceUnavailable,
                "storage_unavailable",
                "Could not delete key envelope.",
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 6. POST /pq/v1/keys/<key_id>/actions — Action-signed allowlist successor path
// ---------------------------------------------------------------------------

#[post("/pq/v1/keys/<key_id>/actions", data = "<data>")]
async fn rotate_actions_by_action(
    _ip_rl: PqStoreIpRateLimit,
    key_id: &str,
    data: Data<'_>,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    limiter: &State<PqStoreRateLimiter>,
) -> ApiReply {
    let store_cfg = match require_store_config(cfg) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !is_lower_hex(key_id, 16) {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_key_id",
            "key_id must be 32 lowercase hex characters.",
        );
    }
    let req: RotateActionsByActionRequest =
        match read_json_body(data, store_cfg.max_body_bytes).await {
            Ok(r) => r,
            Err(r) => return r,
        };
    let normalized = match validate_allowed_actions(&req.allowed_action_addresses) {
        Ok(list) => list,
        Err(r) => return r,
    };
    if let Err(r) = validate_auth_alg(&req.auth.alg) {
        return r;
    }
    let now = now_unix();
    if !check_expiry_window(req.auth.expires_at, now) {
        return ApiReply::err(
            Status::Unauthorized,
            "auth_expired",
            "Action signature timestamp is expired or out of bounds.",
        );
    }

    let grant = match verify_op_grant(&store_cfg.grant_keys, &req.grant, &store_cfg.audience, now) {
        Ok(g) if g.op == "rotate_actions" && g.key_id.as_deref() == Some(key_id) => g,
        _ => {
            return ApiReply::err(
                Status::Unauthorized,
                "invalid_grant",
                "Operation grant is invalid, expired, or wrong op/key.",
            );
        }
    };
    if let Err(r) = check_account_rate_limit(limiter, &grant.owner_wallet).await {
        return r;
    }

    let signed_payload = match canonical_json(&json!({
        "v": PROTOCOL_VERSION,
        "domain": "lit-pq-store/rotate-actions/v1",
        "aud": store_cfg.audience,
        "grantId": grant.grant_id,
        "keyId": key_id,
        "allowedActionAddresses": normalized,
        "expiresAt": req.auth.expires_at,
    })) {
        Ok(s) => s,
        Err(_) => {
            return ApiReply::err(
                Status::BadRequest,
                "invalid_auth_payload",
                "Could not canonicalize auth payload.",
            );
        }
    };

    let signer = match recover_eip191_signer(&signed_payload, &req.auth.signature) {
        Ok(addr) => format!("{addr:#x}"),
        Err(_) => {
            return ApiReply::err(
                Status::Unauthorized,
                "invalid_signature",
                "Action identity signature verification failed.",
            );
        }
    };
    if signer != grant.action_address {
        return ApiReply::err(
            Status::Forbidden,
            "forbidden",
            "Not authorized to rotate allowed actions for this key.",
        );
    }

    let rot = RotateActionsByAction {
        grant_id: &grant.grant_id,
        grant_expires_at: grant.expires_at,
        key_id,
        owner_wallet: &grant.owner_wallet,
        action_address: &signer,
        new_allowed_actions: &normalized,
        now,
    };
    match db::rotate_actions_by_action_with_grant(pool, &rot).await {
        Ok(()) => ApiReply::ok(
            Status::Ok,
            json!({
                "ok": true,
                "key_id": key_id,
                "allowed_action_addresses": normalized,
                "updated_at": now,
            }),
        ),
        Err(ActionOpError::GrantAlreadyUsed) => ApiReply::err(
            Status::Conflict,
            "grant_already_used",
            "Operation grant has already been redeemed.",
        ),
        Err(ActionOpError::Forbidden) | Err(ActionOpError::CasConflict) => ApiReply::err(
            Status::Forbidden,
            "forbidden",
            "Not authorized to rotate allowed actions for this key.",
        ),
        Err(ActionOpError::Db(err)) => {
            log_db_error("rotate_actions_by_action", &err);
            ApiReply::err(
                Status::ServiceUnavailable,
                "storage_unavailable",
                "Could not update allowed actions.",
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 7. GET /pq/v1/keys — Account metadata list (NEVER returns wrapped_seed)
// ---------------------------------------------------------------------------

#[get("/pq/v1/keys")]
async fn list_keys(
    _ip_rl: PqStoreIpRateLimit,
    auth: BillingAuth,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    resolver: &State<Arc<dyn AuthResolver>>,
    limiter: &State<PqStoreRateLimiter>,
) -> ApiReply {
    if let Err(r) = require_store_config(cfg) {
        return r;
    }
    let owner_wallet = match resolve_owner_wallet(&auth, resolver).await {
        Ok(w) => w,
        Err(r) => return r,
    };
    if let Err(r) = check_account_rate_limit(limiter, &owner_wallet).await {
        return r;
    }
    match db::list_keys_for_owner(pool, &owner_wallet).await {
        Ok(keys) => ApiReply::ok(Status::Ok, json!({ "ok": true, "keys": keys })),
        Err(err) => {
            log_db_error("list_keys", &err);
            ApiReply::err(
                Status::ServiceUnavailable,
                "storage_unavailable",
                "Could not list stored keys.",
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 8. PATCH /pq/v1/keys/<key_id>/actions — Owner updates allowed action CIDs
// ---------------------------------------------------------------------------

#[patch("/pq/v1/keys/<key_id>/actions", data = "<data>")]
#[allow(clippy::too_many_arguments)]
async fn update_actions_by_owner(
    _ip_rl: PqStoreIpRateLimit,
    key_id: &str,
    auth: BillingOwnerAuth,
    data: Data<'_>,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    resolver: &State<Arc<dyn AuthResolver>>,
    limiter: &State<PqStoreRateLimiter>,
) -> ApiReply {
    let store_cfg = match require_store_config(cfg) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !is_lower_hex(key_id, 16) {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_key_id",
            "key_id must be 32 lowercase hex characters.",
        );
    }
    let req: UpdateActionsRequest = match read_json_body(data, store_cfg.max_body_bytes).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let normalized = match validate_allowed_actions(&req.allowed_action_addresses) {
        Ok(list) => list,
        Err(r) => return r,
    };
    let owner_wallet = match resolve_owner_wallet(&auth, resolver).await {
        Ok(w) => w,
        Err(r) => return r,
    };
    if let Err(r) = check_account_rate_limit(limiter, &owner_wallet).await {
        return r;
    }
    let now = now_unix();
    match db::update_allowed_actions_by_owner(pool, key_id, &owner_wallet, &normalized, now).await {
        Ok(OwnerMutateOutcome::Updated) => ApiReply::ok(
            Status::Ok,
            json!({
                "ok": true,
                "key_id": key_id,
                "allowed_action_addresses": normalized,
                "updated_at": now,
            }),
        ),
        Ok(OwnerMutateOutcome::Locked) => ApiReply::err(
            Status::Forbidden,
            "key_locked",
            "Key allowlist is locked; use the action-signed successor endpoint to rotate allowed CIDs.",
        ),
        Ok(OwnerMutateOutcome::NotFound) => ApiReply::err(
            Status::NotFound,
            "not_found",
            "Key not found for this account.",
        ),
        Err(err) => {
            log_db_error("update_actions_by_owner", &err);
            ApiReply::err(
                Status::ServiceUnavailable,
                "storage_unavailable",
                "Could not update allowed actions.",
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 9. DELETE /pq/v1/keys/<key_id> — Owner permanently destroys wrappedSeed
// ---------------------------------------------------------------------------

#[delete("/pq/v1/keys/<key_id>")]
async fn delete_key_by_owner(
    _ip_rl: PqStoreIpRateLimit,
    key_id: &str,
    auth: BillingOwnerAuth,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    resolver: &State<Arc<dyn AuthResolver>>,
    limiter: &State<PqStoreRateLimiter>,
) -> ApiReply {
    if let Err(r) = require_store_config(cfg) {
        return r;
    }
    if !is_lower_hex(key_id, 16) {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_key_id",
            "key_id must be 32 lowercase hex characters.",
        );
    }
    let owner_wallet = match resolve_owner_wallet(&auth, resolver).await {
        Ok(w) => w,
        Err(r) => return r,
    };
    if let Err(r) = check_account_rate_limit(limiter, &owner_wallet).await {
        return r;
    }
    let now = now_unix();
    match db::delete_key_for_owner(pool, key_id, &owner_wallet, now).await {
        Ok(OwnerMutateOutcome::Updated) => ApiReply::ok(
            Status::Ok,
            json!({ "ok": true, "deleted": true, "key_id": key_id }),
        ),
        Ok(OwnerMutateOutcome::Locked) => ApiReply::err(
            Status::Forbidden,
            "key_locked",
            "Owner deletion is locked for this key.",
        ),
        Ok(OwnerMutateOutcome::NotFound) => ApiReply::err(
            Status::NotFound,
            "not_found",
            "Key not found for this account.",
        ),
        Err(err) => {
            log_db_error("delete_key_owner", &err);
            ApiReply::err(
                Status::ServiceUnavailable,
                "storage_unavailable",
                "Could not delete key.",
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use alloy::signers::SignerSync;
    use alloy::signers::local::PrivateKeySigner;
    use alloy_primitives::keccak256;
    use async_trait::async_trait;
    use lit_billing_core::billing_auth::{ResolvedIdentity, WalletAuthPayload};
    use rocket::http::Header;
    use rocket::local::asynchronous::Client;

    use super::super::PqStoreConfigInput;

    const TEST_AUD: &str = "https://payments.litprotocol.com";

    struct MapResolver {
        /// Maps raw API key OR precomputed `0x{keccak256(wallet)}` hash -> canonical billing wallet.
        by_key_or_hash: HashMap<String, String>,
        /// Wallet returned by `verify_wallet_auth`.
        wallet_auth_signer: Option<alloy_primitives::Address>,
    }

    impl MapResolver {
        fn for_owner(owner: &PrivateKeySigner) -> Self {
            let addr = format!("{:#x}", owner.address());
            let mut m = HashMap::new();
            m.insert(master_api_key_for(owner), addr.clone());
            let hash = format!("0x{}", hex::encode(keccak256(owner.address().as_slice())));
            m.insert(hash, addr);
            Self {
                by_key_or_hash: m,
                wallet_auth_signer: Some(owner.address()),
            }
        }

        fn with_usage_key(mut self, usage_key: String, billing_wallet: String) -> Self {
            self.by_key_or_hash.insert(usage_key, billing_wallet);
            self
        }

        fn with_chain_secured_admin(
            mut self,
            admin: &PrivateKeySigner,
            billing_wallet: String,
        ) -> Self {
            let hash = format!("0x{}", hex::encode(keccak256(admin.address().as_slice())));
            self.by_key_or_hash.insert(hash, billing_wallet);
            self.wallet_auth_signer = Some(admin.address());
            self
        }
    }

    #[async_trait]
    impl AuthResolver for MapResolver {
        async fn verify_wallet_auth(
            &self,
            _: &WalletAuthPayload,
        ) -> Result<ResolvedIdentity, AuthError> {
            let Some(addr) = self.wallet_auth_signer else {
                return Err(AuthError::BadCredentials("no wallet".into()));
            };
            let hash = format!("0x{}", hex::encode(keccak256(addr.as_slice())));
            Ok(ResolvedIdentity {
                wallet_address_hex: format!("{addr:#x}"),
                api_key_hash_hex: hash,
            })
        }

        async fn resolve_api_key(&self, api_key: &str) -> Result<ResolvedIdentity, AuthError> {
            let Some(wallet) = self.by_key_or_hash.get(api_key) else {
                return Err(AuthError::BadCredentials(
                    "account not found on chain".into(),
                ));
            };
            Ok(ResolvedIdentity {
                wallet_address_hex: wallet.clone(),
                api_key_hash_hex: "0x00".into(),
            })
        }
    }

    fn base_test_config(pq_store: Option<PqStoreConfig>) -> Config {
        Config {
            database_url: "postgres://unused".into(),
            magic_link_signing_key: vec![0u8; 32],
            resend_api_key: "unused".into(),
            mail_from: "unused".into(),
            resend_api_base_url: crate::mail::DEFAULT_RESEND_API_BASE_URL.into(),
            public_base_url: TEST_AUD.into(),
            stripe_secret_key: "unused".into(),
            stripe_publishable_key: "unused".into(),
            max_grant_cents: 0,
            max_daily_per_operator_cents: 0,
            litkey_discount_basis_points: 0,
            litkey_chain: None,
            lit_api_server_base_url: "http://unused".into(),
            lit_api_server_extra_base_urls: Vec::new(),
            lit_internal_shared_secret: "unused".into(),
            lit_accounts_rpc_url: "http://localhost:8545".into(),
            lit_accounts_chain_id: 175188,
            lit_accounts_contract_address: alloy_primitives::Address::ZERO,
            stripe_webhook_secret: "unused".into(),
            reconciler_interval_secs: 900,
            enterprise_billing_interval_secs: 3600,
            stripe_dashboard_base: "https://dashboard.stripe.com".into(),
            cors_allowed_origins: vec!["http://localhost".into()],
            gas_funder: None,
            dashboard_auth: None,
            pq_store,
        }
    }

    fn master_api_key_for(signer: &PrivateKeySigner) -> String {
        base64::engine::general_purpose::STANDARD.encode(signer.credential().to_bytes())
    }

    fn test_store_cfg() -> PqStoreConfig {
        let key = base64::engine::general_purpose::STANDARD.encode([0x77u8; 32]);
        PqStoreConfig::parse(PqStoreConfigInput {
            raw_key: &key,
            active_key_version: 1,
            previous_keys_raw: None,
            audience_raw: TEST_AUD,
            max_keys_per_account: 10,
            max_locked_keys_per_account: 2,
            max_body_bytes: 16_384,
            put_grant_ttl_secs: 300,
            op_grant_ttl_secs: 60,
            disable_ec_fetch: false,
        })
        .unwrap()
    }

    fn sample_public_key_b64() -> String {
        base64::engine::general_purpose::STANDARD.encode([0x42u8; 1216])
    }

    fn sample_wrapped_seed(
        key_id: &str,
        pkp_id: &str,
        mode: &str,
        wrap_source: &str,
        authorized_decryptor: Option<&str>,
    ) -> Value {
        json!({
            "v": 1,
            "alg": "X-Wing",
            "mode": mode,
            "wrapSource": wrap_source,
            "pkpId": pkp_id,
            "keyId": key_id,
            "authorizedDecryptor": authorized_decryptor,
            "pkpMac": "ab".repeat(32),
            "iv": base64::engine::general_purpose::STANDARD.encode([0x11u8; 12]),
            "ct": base64::engine::general_purpose::STANDARD.encode([0x22u8; 48]),
        })
    }

    fn sign_canonical(signer: &PrivateKeySigner, payload: &Value) -> String {
        let msg = canonical_json(payload).unwrap();
        let sig = signer.sign_message_sync(msg.as_bytes()).unwrap();
        format!("0x{}", hex::encode(sig.as_bytes()))
    }

    fn mock_wallet_auth_header() -> Header<'static> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(
            serde_json::to_vec(&json!({ "typed_data": {}, "signature": "fixture" })).unwrap(),
        );
        Header::new("X-Wallet-Auth", encoded)
    }

    fn disabled_limiter() -> PqStoreRateLimiter {
        PqStoreRateLimiter::build(false, 1000.0, 1000.0, 1000.0, 1000.0, 60)
    }

    #[tokio::test]
    async fn disabled_store_fails_closed_with_503() {
        let owner = PrivateKeySigner::random();
        let owner_addr = format!("{:#x}", owner.address());
        let resolver: Arc<dyn AuthResolver> = Arc::new(MapResolver::for_owner(&owner));
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/nonexistent")
            .unwrap();
        let rocket = rocket::build()
            .manage(base_test_config(None))
            .manage(pool)
            .manage(resolver)
            .manage(disabled_limiter())
            .mount("/", routes());
        let client = Client::tracked(rocket).await.unwrap();

        let resp = client
            .post("/pq/v1/grants")
            .header(Header::new("X-Api-Key", master_api_key_for(&owner)))
            .body(json!({ "op": "put", "action_address": owner_addr }).to_string())
            .dispatch()
            .await;
        assert_eq!(resp.status(), Status::ServiceUnavailable);
        assert_eq!(resp.headers().get_one("Cache-Control"), Some("no-store"));

        let resp2 = client
            .post("/pq/v1/keys/00112233445566778899aabbccddeeff/fetch")
            .body(r#"{"grant":"x.y","auth":{"alg":"eip191-secp256k1","expires_at":1,"signature":"0x00"}}"#)
            .dispatch()
            .await;
        assert_eq!(resp2.status(), Status::ServiceUnavailable);
    }

    #[tokio::test]
    async fn mint_put_grant_rejects_usage_keys_and_unregistered_wallets() {
        let owner = PrivateKeySigner::random();
        let usage = PrivateKeySigner::random();
        let unregistered = PrivateKeySigner::random();
        let action = PrivateKeySigner::random();
        let pkp = PrivateKeySigner::random();

        let owner_addr = format!("{:#x}", owner.address());
        let action_addr = format!("{:#x}", action.address());
        let pkp_addr = format!("{:#x}", pkp.address());
        let usage_key = master_api_key_for(&usage);

        // 1. Registered owner + usage key sharing owner_addr.
        let store_cfg = test_store_cfg();
        let resolver: Arc<dyn AuthResolver> = Arc::new(
            MapResolver::for_owner(&owner).with_usage_key(usage_key.clone(), owner_addr.clone()),
        );
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/nonexistent")
            .unwrap();
        let rocket = rocket::build()
            .manage(base_test_config(Some(store_cfg.clone())))
            .manage(pool.clone())
            .manage(resolver)
            .manage(disabled_limiter())
            .mount("/", routes());
        let client = Client::tracked(rocket).await.unwrap();

        // Usage key MUST NOT mint a `put` grant or call owner PATCH/DELETE (P1-6, P2-8).
        let usage_resp = client
            .post("/pq/v1/grants")
            .header(Header::new("X-Api-Key", usage_key.clone()))
            .body(json!({ "op": "put", "action_address": action_addr }).to_string())
            .dispatch()
            .await;
        assert_eq!(usage_resp.status(), Status::Forbidden);

        let usage_patch = client
            .patch("/pq/v1/keys/00112233445566778899aabbccddeeff/actions")
            .header(Header::new("X-Api-Key", usage_key.clone()))
            .body(json!({ "allowed_action_addresses": [action_addr] }).to_string())
            .dispatch()
            .await;
        assert_eq!(usage_patch.status(), Status::Forbidden);

        let usage_del = client
            .delete("/pq/v1/keys/00112233445566778899aabbccddeeff")
            .header(Header::new("X-Api-Key", usage_key))
            .dispatch()
            .await;
        assert_eq!(usage_del.status(), Status::Forbidden);

        // Master key CAN mint a `put` grant with allow_lock=true.
        let owner_resp = client
            .post("/pq/v1/grants")
            .header(Header::new("X-Api-Key", master_api_key_for(&owner)))
            .body(
                json!({
                    "op": "put",
                    "action_address": action_addr,
                    "pkp_id": pkp_addr,
                    "allow_lock": true,
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(owner_resp.status(), Status::Ok);
        let body: Value = owner_resp.into_json().await.unwrap();
        let token = body["grant"].as_str().unwrap();
        let claims = verify_op_grant(&store_cfg.grant_keys, token, TEST_AUD, now_unix()).unwrap();
        assert_eq!(claims.op, "put");
        assert_eq!(claims.owner_wallet, owner_addr);
        assert_eq!(claims.action_address, action_addr);
        assert_eq!(claims.pkp_id.as_deref(), Some(pkp_addr.as_str()));
        assert_eq!(claims.aud, TEST_AUD);
        assert!(claims.allow_lock);

        // 2. Unregistered wallet signing X-Wallet-Auth MUST be rejected with 401 (P1-6).
        let unreg_resolver: Arc<dyn AuthResolver> = Arc::new(MapResolver {
            by_key_or_hash: HashMap::new(),
            wallet_auth_signer: Some(unregistered.address()),
        });
        let rocket2 = rocket::build()
            .manage(base_test_config(Some(store_cfg.clone())))
            .manage(pool.clone())
            .manage(unreg_resolver)
            .manage(disabled_limiter())
            .mount("/", routes());
        let client2 = Client::tracked(rocket2).await.unwrap();
        let unreg_resp = client2
            .post("/pq/v1/grants")
            .header(mock_wallet_auth_header())
            .body(json!({ "op": "put", "action_address": action_addr }).to_string())
            .dispatch()
            .await;
        assert_eq!(unreg_resp.status(), Status::Unauthorized);

        // 3. ChainSecured admin wallet resolves to the canonical billing wallet (P2-4).
        let cs_admin = PrivateKeySigner::random();
        let cs_resolver: Arc<dyn AuthResolver> = Arc::new(
            MapResolver::for_owner(&owner).with_chain_secured_admin(&cs_admin, owner_addr.clone()),
        );
        let rocket3 = rocket::build()
            .manage(base_test_config(Some(store_cfg)))
            .manage(pool)
            .manage(cs_resolver)
            .manage(disabled_limiter())
            .mount("/", routes());
        let client3 = Client::tracked(rocket3).await.unwrap();
        let cs_resp = client3
            .post("/pq/v1/grants")
            .header(mock_wallet_auth_header())
            .body(json!({ "op": "put", "action_address": action_addr }).to_string())
            .dispatch()
            .await;
        assert_eq!(cs_resp.status(), Status::Ok);
        let cs_body: Value = cs_resp.into_json().await.unwrap();
        assert_eq!(cs_body["owner_wallet"].as_str(), Some(owner_addr.as_str()));
    }

    #[tokio::test]
    async fn negative_validation_oversized_body_rate_limit_and_strict_envelope() {
        let owner = PrivateKeySigner::random();
        let action = PrivateKeySigner::random();
        let pkp = PrivateKeySigner::random();
        let owner_addr = format!("{:#x}", owner.address());
        let action_addr = format!("{:#x}", action.address());
        let pkp_addr = format!("{:#x}", pkp.address());
        let store_cfg = test_store_cfg();
        let resolver: Arc<dyn AuthResolver> = Arc::new(MapResolver::for_owner(&owner));
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/nonexistent")
            .unwrap();

        // Mount strict rate limiter (IP burst=6, account burst=6).
        let rl = PqStoreRateLimiter::build(true, 6.0, 0.0, 6.0, 0.0, 60);
        let rocket = rocket::build()
            .manage(base_test_config(Some(store_cfg.clone())))
            .manage(pool)
            .manage(resolver)
            .manage(rl)
            .mount("/", routes())
            .register(
                "/",
                rocket::catchers![crate::portal::rate_limit::too_many_requests],
            );
        let client = Client::tracked(rocket).await.unwrap();

        // Mint valid put grant directly via crypto helper for negative `create_key` checks.
        let now = now_unix();
        let put_grant = mint_op_grant(
            store_cfg.active_grant_key().unwrap(),
            &OpGrantClaims {
                v: PROTOCOL_VERSION,
                grant_id: random_hex(16),
                op: "put".into(),
                owner_wallet: owner_addr.clone(),
                action_address: action_addr.clone(),
                key_id: None,
                pkp_id: Some(pkp_addr.clone()),
                aud: TEST_AUD.into(),
                allow_lock: false,
                expires_at: now + 300,
            },
        )
        .unwrap();

        // 1. Oversized body -> 413 PayloadTooLarge.
        let oversized = "x".repeat(store_cfg.max_body_bytes + 128);
        let r_big = client.post("/pq/v1/keys").body(oversized).dispatch().await;
        assert_eq!(r_big.status(), Status::PayloadTooLarge);

        // 2. Wrong PKP pin -> 403.
        let other_pkp = format!("{:#x}", PrivateKeySigner::random().address());
        let key_id = random_hex(16);
        let r_pkp = client
            .post("/pq/v1/keys")
            .body(
                json!({
                    "grant": put_grant,
                    "key_id": key_id,
                    "pkp_id": other_pkp,
                    "alg": "X-Wing",
                    "mode": "pkp-only",
                    "wrap_source": "dstack-k256-pkp/v1",
                    "public_key": sample_public_key_b64(),
                    "wrapped_seed": sample_wrapped_seed(&key_id, &other_pkp, "pkp-only", "dstack-k256-pkp/v1", None),
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": now + 60, "signature": "0x00" },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_pkp.status(), Status::Forbidden);

        // 3. Unknown field in wrapped_seed -> 400 (P2-2).
        let mut bad_ws =
            sample_wrapped_seed(&key_id, &pkp_addr, "pkp-only", "dstack-k256-pkp/v1", None);
        bad_ws["smuggled"] = json!("evil");
        let r_ws = client
            .post("/pq/v1/keys")
            .body(
                json!({
                    "grant": put_grant,
                    "key_id": key_id,
                    "pkp_id": pkp_addr,
                    "alg": "X-Wing",
                    "mode": "pkp-only",
                    "wrap_source": "dstack-k256-pkp/v1",
                    "public_key": sample_public_key_b64(),
                    "wrapped_seed": bad_ws,
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": now + 60, "signature": "0x00" },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_ws.status(), Status::BadRequest);

        // 4. Attempting lock_allowlist without allow_lock in grant -> 403.
        let r_lock = client
            .post("/pq/v1/keys")
            .body(
                json!({
                    "grant": put_grant,
                    "key_id": key_id,
                    "pkp_id": pkp_addr,
                    "alg": "X-Wing",
                    "mode": "pkp-only",
                    "wrap_source": "dstack-k256-pkp/v1",
                    "public_key": sample_public_key_b64(),
                    "wrapped_seed": sample_wrapped_seed(&key_id, &pkp_addr, "pkp-only", "dstack-k256-pkp/v1", None),
                    "lock_allowlist": true,
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": now + 60, "signature": "0x00" },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_lock.status(), Status::Forbidden);

        // 5. Expired action timestamp -> 401.
        let r_exp = client
            .post("/pq/v1/keys")
            .body(
                json!({
                    "grant": put_grant,
                    "key_id": key_id,
                    "pkp_id": pkp_addr,
                    "alg": "X-Wing",
                    "mode": "pkp-only",
                    "wrap_source": "dstack-k256-pkp/v1",
                    "public_key": sample_public_key_b64(),
                    "wrapped_seed": sample_wrapped_seed(&key_id, &pkp_addr, "pkp-only", "dstack-k256-pkp/v1", None),
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": now - 600, "signature": "0x00" },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_exp.status(), Status::Unauthorized);

        // 6. Wrong audience in action signature (P0-1) -> 403 action_mismatch.
        let ws = sample_wrapped_seed(&key_id, &pkp_addr, "pkp-only", "dstack-k256-pkp/v1", None);
        let ws_canon = canonical_json(&ws).unwrap();
        let pk_b64 = sample_public_key_b64();
        let grant_claims =
            verify_op_grant(&store_cfg.grant_keys, &put_grant, TEST_AUD, now).unwrap();
        let wrong_aud_sig = sign_canonical(
            &action,
            &json!({
                "v": PROTOCOL_VERSION,
                "domain": "lit-pq-store/put/v1",
                "aud": "https://attacker.example",
                "grantId": grant_claims.grant_id,
                "keyId": key_id,
                "pkpId": pkp_addr,
                "alg": "X-Wing",
                "mode": "pkp-only",
                "wrapSource": "dstack-k256-pkp/v1",
                "publicKeySha256": sha256_hex(pk_b64.as_bytes()),
                "wrappedSeedSha256": sha256_hex(ws_canon.as_bytes()),
                "fetchSecretSha256": null,
                "lockAllowlist": false,
                "lockOwnerDelete": false,
                "keyExpiresAt": null,
                "expiresAt": now + 60,
            }),
        );
        let r_aud = client
            .post("/pq/v1/keys")
            .body(
                json!({
                    "grant": put_grant,
                    "key_id": key_id,
                    "pkp_id": pkp_addr,
                    "alg": "X-Wing",
                    "mode": "pkp-only",
                    "wrap_source": "dstack-k256-pkp/v1",
                    "public_key": pk_b64,
                    "wrapped_seed": ws,
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": now + 60, "signature": wrong_aud_sig },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_aud.status(), Status::Forbidden);

        // 7. 7th request from same IP hits per-IP rate limit -> 429 TooManyRequests!
        let r_429 = client.post("/pq/v1/keys").body("{}").dispatch().await;
        assert_eq!(r_429.status(), Status::TooManyRequests);
    }

    #[tokio::test]
    async fn full_postgres_lifecycle_grants_cas_fetch_secret_locks_and_keyring_rotation() {
        let Ok(db_url) = std::env::var("DATABASE_URL") else {
            return;
        };
        if db_url.trim().is_empty() {
            return;
        }
        let pool = crate::db::connect(&db_url).await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();

        let owner = PrivateKeySigner::random();
        let usage = PrivateKeySigner::random();
        let other_tenant = PrivateKeySigner::random();
        let action1 = PrivateKeySigner::random();
        let action2 = PrivateKeySigner::random();
        let pkp1 = PrivateKeySigner::random();
        let pkp2 = PrivateKeySigner::random();

        let owner_addr = format!("{:#x}", owner.address());
        let other_addr = format!("{:#x}", other_tenant.address());
        let action1_addr = format!("{:#x}", action1.address());
        let action2_addr = format!("{:#x}", action2.address());
        let pkp1_addr = format!("{:#x}", pkp1.address());
        let pkp2_addr = format!("{:#x}", pkp2.address());
        let owner_key = master_api_key_for(&owner);
        let usage_key = master_api_key_for(&usage);
        let other_key = master_api_key_for(&other_tenant);

        let resolver: Arc<dyn AuthResolver> = Arc::new(
            MapResolver::for_owner(&owner)
                .with_usage_key(usage_key.clone(), owner_addr.clone())
                .with_usage_key(other_key.clone(), other_addr.clone()),
        );
        let store_cfg = test_store_cfg();
        let rocket = rocket::build()
            .manage(base_test_config(Some(store_cfg.clone())))
            .manage(pool.clone())
            .manage(resolver.clone())
            .manage(disabled_limiter())
            .mount("/", routes());
        let client = Client::tracked(rocket).await.unwrap();

        // 1. Owner mints `put` grant with allow_lock=true pinned to action1 + pkp1.
        let put_grant_resp: Value = client
            .post("/pq/v1/grants")
            .header(Header::new("X-Api-Key", owner_key.clone()))
            .body(
                json!({
                    "op": "put",
                    "action_address": action1_addr,
                    "pkp_id": pkp1_addr,
                    "allow_lock": true,
                })
                .to_string(),
            )
            .dispatch()
            .await
            .into_json()
            .await
            .unwrap();
        let put_grant = put_grant_resp["grant"].as_str().unwrap().to_string();
        let put_grant_id = put_grant_resp["grant_id"].as_str().unwrap().to_string();

        // 2. Direct TEE POST /pq/v1/keys with fetch_secret_sha256 + locked flags.
        let key_id = random_hex(16);
        let fetch_secret_bytes = [0x99u8; 32];
        let fetch_secret_hex = format!("0x{}", hex::encode(fetch_secret_bytes));
        let fetch_secret_hash = sha256_hex(&fetch_secret_bytes);
        let pk_b64 = sample_public_key_b64();
        let ws1 = sample_wrapped_seed(&key_id, &pkp1_addr, "pkp-only", "dstack-k256-pkp/v1", None);
        let ws1_canon = canonical_json(&ws1).unwrap();
        let ws1_sha = sha256_hex(ws1_canon.as_bytes());
        let exp = now_unix() + 60;
        let put_sig = sign_canonical(
            &action1,
            &json!({
                "v": 1,
                "domain": "lit-pq-store/put/v1",
                "aud": TEST_AUD,
                "grantId": put_grant_id,
                "keyId": key_id,
                "pkpId": pkp1_addr,
                "alg": "X-Wing",
                "mode": "pkp-only",
                "wrapSource": "dstack-k256-pkp/v1",
                "publicKeySha256": sha256_hex(pk_b64.as_bytes()),
                "wrappedSeedSha256": ws1_sha,
                "fetchSecretSha256": fetch_secret_hash,
                "lockAllowlist": true,
                "lockOwnerDelete": true,
                "keyExpiresAt": null,
                "expiresAt": exp,
            }),
        );
        let put_body = json!({
            "grant": put_grant,
            "key_id": key_id,
            "pkp_id": pkp1_addr,
            "alg": "X-Wing",
            "mode": "pkp-only",
            "wrap_source": "dstack-k256-pkp/v1",
            "public_key": pk_b64,
            "wrapped_seed": ws1,
            "fetch_secret_sha256": fetch_secret_hash,
            "lock_allowlist": true,
            "lock_owner_delete": true,
            "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": exp, "signature": put_sig },
        });
        let r_create = client
            .post("/pq/v1/keys")
            .body(put_body.to_string())
            .dispatch()
            .await;
        assert_eq!(r_create.status(), Status::Created);

        // Replaying the same put grant MUST fail with 409.
        let r_replay = client
            .post("/pq/v1/keys")
            .body(put_body.to_string())
            .dispatch()
            .await;
        assert_eq!(r_replay.status(), Status::Conflict);

        // 3. Cross-tenant account CANNOT mint fetch or delete grant for victim's key (P0-2).
        let r_other = client
            .post("/pq/v1/grants")
            .header(Header::new("X-Api-Key", other_key))
            .body(
                json!({ "op": "fetch", "key_id": key_id, "action_address": action1_addr })
                    .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_other.status(), Status::Forbidden);

        // 4. Owner's usage key CAN mint a `fetch` grant.
        let fg1: Value = client
            .post("/pq/v1/grants")
            .header(Header::new("X-Api-Key", usage_key.clone()))
            .body(
                json!({ "op": "fetch", "key_id": key_id, "action_address": action1_addr })
                    .to_string(),
            )
            .dispatch()
            .await
            .into_json()
            .await
            .unwrap();
        let fetch_sig1 = sign_canonical(
            &action1,
            &json!({
                "v": 1,
                "domain": "lit-pq-store/fetch/v1",
                "aud": TEST_AUD,
                "grantId": fg1["grant_id"],
                "keyId": key_id,
                "expiresAt": exp,
            }),
        );
        // Wrong fetch_secret -> 403 (and burns grant).
        let r_bad_fs = client
            .post(format!("/pq/v1/keys/{key_id}/fetch"))
            .body(
                json!({
                    "grant": fg1["grant"],
                    "fetch_secret": format!("0x{}", "00".repeat(32)),
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": exp, "signature": fetch_sig1 },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_bad_fs.status(), Status::Forbidden);

        // Reusing burned fetch grant -> 409!
        let r_reused_fg = client
            .post(format!("/pq/v1/keys/{key_id}/fetch"))
            .body(
                json!({
                    "grant": fg1["grant"],
                    "fetch_secret": fetch_secret_hex,
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": exp, "signature": fetch_sig1 },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_reused_fg.status(), Status::Conflict);

        // Fresh fetch grant + right fetch_secret -> 200 OK.
        let fg2: Value = client
            .post("/pq/v1/grants")
            .header(Header::new("X-Api-Key", usage_key))
            .body(
                json!({ "op": "fetch", "key_id": key_id, "action_address": action1_addr })
                    .to_string(),
            )
            .dispatch()
            .await
            .into_json()
            .await
            .unwrap();
        let fetch_sig2 = sign_canonical(
            &action1,
            &json!({
                "v": 1,
                "domain": "lit-pq-store/fetch/v1",
                "aud": TEST_AUD,
                "grantId": fg2["grant_id"],
                "keyId": key_id,
                "expiresAt": exp,
            }),
        );
        let r_fetch = client
            .post(format!("/pq/v1/keys/{key_id}/fetch"))
            .body(
                json!({
                    "grant": fg2["grant"],
                    "fetch_secret": fetch_secret_hex,
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": exp, "signature": fetch_sig2 },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_fetch.status(), Status::Ok);
        let fetched: Value = r_fetch.into_json().await.unwrap();
        assert_eq!(
            fetched["wrapped_seed_sha256"].as_str(),
            Some(ws1_sha.as_str())
        );
        assert_eq!(fetched["wrap_source"].as_str(), Some("dstack-k256-pkp/v1"));

        // 5. CAS PUT with stale prev_wrapped_seed_sha256 -> 409 cas_conflict (P1-5).
        let ws2 = sample_wrapped_seed(&key_id, &pkp2_addr, "split", "dstack-slh-dsa-pkp/v2", None);
        let ws2_sha = sha256_hex(canonical_json(&ws2).unwrap().as_bytes());
        let ug1: Value = client
            .post("/pq/v1/grants")
            .header(Header::new("X-Api-Key", owner_key.clone()))
            .body(
                json!({ "op": "update", "key_id": key_id, "action_address": action1_addr })
                    .to_string(),
            )
            .dispatch()
            .await
            .into_json()
            .await
            .unwrap();
        let stale_hash = "00".repeat(32);
        let upd_sig_stale = sign_canonical(
            &action1,
            &json!({
                "v": 1,
                "domain": "lit-pq-store/update/v1",
                "aud": TEST_AUD,
                "grantId": ug1["grant_id"],
                "keyId": key_id,
                "pkpId": pkp2_addr,
                "mode": "split",
                "wrapSource": "dstack-slh-dsa-pkp/v2",
                "prevWrappedSeedSha256": stale_hash,
                "wrappedSeedSha256": ws2_sha,
                "expiresAt": exp,
            }),
        );
        let r_cas_fail = client
            .put(format!("/pq/v1/keys/{key_id}"))
            .body(
                json!({
                    "grant": ug1["grant"],
                    "pkp_id": pkp2_addr,
                    "mode": "split",
                    "wrap_source": "dstack-slh-dsa-pkp/v2",
                    "prev_wrapped_seed_sha256": stale_hash,
                    "wrapped_seed": ws2,
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": exp, "signature": upd_sig_stale },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_cas_fail.status(), Status::Conflict);

        // Correct prev_wrapped_seed_sha256 -> 200 OK (and migrates wrap_source to future PQ root!).
        let upd_sig_ok = sign_canonical(
            &action1,
            &json!({
                "v": 1,
                "domain": "lit-pq-store/update/v1",
                "aud": TEST_AUD,
                "grantId": ug1["grant_id"],
                "keyId": key_id,
                "pkpId": pkp2_addr,
                "mode": "split",
                "wrapSource": "dstack-slh-dsa-pkp/v2",
                "prevWrappedSeedSha256": ws1_sha,
                "wrappedSeedSha256": ws2_sha,
                "expiresAt": exp,
            }),
        );
        let r_upd_ok = client
            .put(format!("/pq/v1/keys/{key_id}"))
            .body(
                json!({
                    "grant": ug1["grant"],
                    "pkp_id": pkp2_addr,
                    "mode": "split",
                    "wrap_source": "dstack-slh-dsa-pkp/v2",
                    "prev_wrapped_seed_sha256": ws1_sha,
                    "wrapped_seed": ws2,
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": exp, "signature": upd_sig_ok },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_upd_ok.status(), Status::Ok);

        // 6. Locked key blocks owner PATCH and owner DELETE (Comment 4).
        let r_owner_patch = client
            .patch(format!("/pq/v1/keys/{key_id}/actions"))
            .header(Header::new("X-Api-Key", owner_key.clone()))
            .body(json!({ "allowed_action_addresses": [action2_addr] }).to_string())
            .dispatch()
            .await;
        assert_eq!(r_owner_patch.status(), Status::Forbidden);

        let r_owner_del = client
            .delete(format!("/pq/v1/keys/{key_id}"))
            .header(Header::new("X-Api-Key", owner_key.clone()))
            .dispatch()
            .await;
        assert_eq!(r_owner_del.status(), Status::Forbidden);

        // 7. Action-signed successor path rotates locked key from action1 -> action2.
        let rg: Value = client
            .post("/pq/v1/grants")
            .header(Header::new("X-Api-Key", owner_key.clone()))
            .body(
                json!({ "op": "rotate_actions", "key_id": key_id, "action_address": action1_addr })
                    .to_string(),
            )
            .dispatch()
            .await
            .into_json()
            .await
            .unwrap();
        let rot_sig = sign_canonical(
            &action1,
            &json!({
                "v": 1,
                "domain": "lit-pq-store/rotate-actions/v1",
                "aud": TEST_AUD,
                "grantId": rg["grant_id"],
                "keyId": key_id,
                "allowedActionAddresses": [action2_addr],
                "expiresAt": exp,
            }),
        );
        let r_rot = client
            .post(format!("/pq/v1/keys/{key_id}/actions"))
            .body(
                json!({
                    "grant": rg["grant"],
                    "allowed_action_addresses": [action2_addr],
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": exp, "signature": rot_sig },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_rot.status(), Status::Ok);

        // 8. Keyring rotation + background re-encrypt from v1 -> v2 (P1-4).
        let key1 = base64::engine::general_purpose::STANDARD.encode([0x77u8; 32]);
        let key2 = base64::engine::general_purpose::STANDARD.encode([0x88u8; 32]);
        let rotated_cfg = PqStoreConfig::parse(PqStoreConfigInput {
            raw_key: &key2,
            active_key_version: 2,
            previous_keys_raw: Some(&format!("1:{key1}")),
            audience_raw: TEST_AUD,
            max_keys_per_account: 10,
            max_locked_keys_per_account: 2,
            max_body_bytes: 16_384,
            put_grant_ttl_secs: 300,
            op_grant_ttl_secs: 60,
            disable_ec_fetch: true, // Also test disable_ec_fetch=true!
        })
        .unwrap();
        let reenc = db::reencrypt_stale_envelopes(&pool, &rotated_cfg, 100)
            .await
            .unwrap();
        assert!(reenc >= 1);

        // Mount rotated_cfg with disable_ec_fetch=true; key WITH fetch_secret still fetches!
        let rocket_v2 = rocket::build()
            .manage(base_test_config(Some(rotated_cfg)))
            .manage(pool.clone())
            .manage(resolver)
            .manage(disabled_limiter())
            .mount("/", routes());
        let client_v2 = Client::tracked(rocket_v2).await.unwrap();

        let fg_v2: Value = client_v2
            .post("/pq/v1/grants")
            .header(Header::new("X-Api-Key", owner_key.clone()))
            .body(
                json!({ "op": "fetch", "key_id": key_id, "action_address": action2_addr })
                    .to_string(),
            )
            .dispatch()
            .await
            .into_json()
            .await
            .unwrap();
        let fetch_sig_v2 = sign_canonical(
            &action2,
            &json!({
                "v": 1,
                "domain": "lit-pq-store/fetch/v1",
                "aud": TEST_AUD,
                "grantId": fg_v2["grant_id"],
                "keyId": key_id,
                "expiresAt": exp,
            }),
        );
        let r_fetch_v2 = client_v2
            .post(format!("/pq/v1/keys/{key_id}/fetch"))
            .body(
                json!({
                    "grant": fg_v2["grant"],
                    "fetch_secret": fetch_secret_hex,
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": exp, "signature": fetch_sig_v2 },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_fetch_v2.status(), Status::Ok);
        let body_v2: Value = r_fetch_v2.into_json().await.unwrap();
        assert_eq!(body_v2["enc_key_version"], json!(2));

        // 9. GET /pq/v1/keys lists metadata including lock flags and has_fetch_secret, never wrapped_seed.
        let list_body: Value = client_v2
            .get("/pq/v1/keys")
            .header(Header::new("X-Api-Key", owner_key.clone()))
            .dispatch()
            .await
            .into_json()
            .await
            .unwrap();
        let entry = list_body["keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["key_id"] == key_id)
            .unwrap();
        assert_eq!(entry["has_fetch_secret"], json!(true));
        assert_eq!(entry["lock_allowlist"], json!(true));
        assert_eq!(entry["lock_owner_delete"], json!(true));
        assert!(entry.get("wrapped_seed").is_none());
        assert!(entry.get("fetch_secret_sha256").is_none());

        // 10. Action-signed delete by action2 erases the locked key cleanly.
        let dg: Value = client_v2
            .post("/pq/v1/grants")
            .header(Header::new("X-Api-Key", owner_key.clone()))
            .body(
                json!({ "op": "delete", "key_id": key_id, "action_address": action2_addr })
                    .to_string(),
            )
            .dispatch()
            .await
            .into_json()
            .await
            .unwrap();
        let del_sig = sign_canonical(
            &action2,
            &json!({
                "v": 1,
                "domain": "lit-pq-store/delete/v1",
                "aud": TEST_AUD,
                "grantId": dg["grant_id"],
                "keyId": key_id,
                "expiresAt": exp,
            }),
        );
        let r_del = client_v2
            .post(format!("/pq/v1/keys/{key_id}/delete"))
            .body(
                json!({
                    "grant": dg["grant"],
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": exp, "signature": del_sig },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_del.status(), Status::Ok);

        // 11. disable_ec_fetch=true MUST reject an EC-only key (no fetch_secret_sha256) with 403.
        let pg_ec: Value = client_v2
            .post("/pq/v1/grants")
            .header(Header::new("X-Api-Key", owner_key.clone()))
            .body(
                json!({ "op": "put", "action_address": action1_addr, "pkp_id": pkp1_addr })
                    .to_string(),
            )
            .dispatch()
            .await
            .into_json()
            .await
            .unwrap();
        let ec_key_id = random_hex(16);
        let ws_ec = sample_wrapped_seed(
            &ec_key_id,
            &pkp1_addr,
            "pkp-only",
            "dstack-k256-pkp/v1",
            None,
        );
        let ws_ec_sha = sha256_hex(canonical_json(&ws_ec).unwrap().as_bytes());
        let put_sig_ec = sign_canonical(
            &action1,
            &json!({
                "v": 1,
                "domain": "lit-pq-store/put/v1",
                "aud": TEST_AUD,
                "grantId": pg_ec["grant_id"],
                "keyId": ec_key_id,
                "pkpId": pkp1_addr,
                "alg": "X-Wing",
                "mode": "pkp-only",
                "wrapSource": "dstack-k256-pkp/v1",
                "publicKeySha256": sha256_hex(pk_b64.as_bytes()),
                "wrappedSeedSha256": ws_ec_sha,
                "fetchSecretSha256": null,
                "lockAllowlist": false,
                "lockOwnerDelete": false,
                "keyExpiresAt": null,
                "expiresAt": exp,
            }),
        );
        let r_ec_create = client_v2
            .post("/pq/v1/keys")
            .body(
                json!({
                    "grant": pg_ec["grant"],
                    "key_id": ec_key_id,
                    "pkp_id": pkp1_addr,
                    "alg": "X-Wing",
                    "mode": "pkp-only",
                    "wrap_source": "dstack-k256-pkp/v1",
                    "public_key": pk_b64,
                    "wrapped_seed": ws_ec,
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": exp, "signature": put_sig_ec },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_ec_create.status(), Status::Created);

        let fg_ec: Value = client_v2
            .post("/pq/v1/grants")
            .header(Header::new("X-Api-Key", owner_key.clone()))
            .body(
                json!({ "op": "fetch", "key_id": ec_key_id, "action_address": action1_addr })
                    .to_string(),
            )
            .dispatch()
            .await
            .into_json()
            .await
            .unwrap();
        let fetch_sig_ec = sign_canonical(
            &action1,
            &json!({
                "v": 1,
                "domain": "lit-pq-store/fetch/v1",
                "aud": TEST_AUD,
                "grantId": fg_ec["grant_id"],
                "keyId": ec_key_id,
                "expiresAt": exp,
            }),
        );
        let r_ec_fetch = client_v2
            .post(format!("/pq/v1/keys/{ec_key_id}/fetch"))
            .body(
                json!({
                    "grant": fg_ec["grant"],
                    "auth": { "alg": SUPPORTED_AUTH_ALG, "expires_at": exp, "signature": fetch_sig_ec },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(r_ec_fetch.status(), Status::Forbidden);
        let ec_err: Value = r_ec_fetch.into_json().await.unwrap();
        assert_eq!(ec_err["error"].as_str(), Some("ec_fetch_disabled"));

        // Owner DELETE works on unlocked key!
        let r_unlock_del = client_v2
            .delete(format!("/pq/v1/keys/{ec_key_id}"))
            .header(Header::new("X-Api-Key", owner_key))
            .dispatch()
            .await;
        assert_eq!(r_unlock_del.status(), Status::Ok);
    }
}
