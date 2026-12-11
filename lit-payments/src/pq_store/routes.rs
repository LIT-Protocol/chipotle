//! HTTP routes for the post-quantum key-envelope store (`/pq/v1/*`).
//!
//! Direct TEE endpoints (authenticated by Lit Action CID-derived EIP-191 signatures):
//!   - `POST /pq/v1/keys`                  — store a new wrappedSeed (requires single-use upload_grant)
//!   - `POST /pq/v1/keys/<key_id>/fetch`   — fetch wrappedSeed (allowlisted action_address only)
//!   - `PUT  /pq/v1/keys/<key_id>`         — atomically replace wrappedSeed during `rewrap`
//!   - `POST /pq/v1/keys/<key_id>/delete`  — hard-delete wrappedSeed (forward secrecy)
//!
//! Account-management endpoints (authenticated by Chipotle `BillingAuth` / `BillingOwnerAuth`):
//!   - `POST   /pq/v1/upload_grant`              — mint a short-lived, single-use TEE upload grant
//!   - `GET    /pq/v1/keys`                      — list key metadata (never returns wrappedSeed)
//!   - `PATCH  /pq/v1/keys/<key_id>/actions`     — update allowlisted action CID addresses
//!   - `DELETE /pq/v1/keys/<key_id>`             — hard-delete a key owned by the account

use std::io::Cursor;
use std::sync::Arc;

use lit_billing_core::billing_auth::{AuthError, AuthResolver, BillingAuth, BillingOwnerAuth};
use rocket::data::{Data, ToByteUnit};
use rocket::http::{ContentType, Status};
use rocket::request::Request;
use rocket::response::{self, Responder, Response};
use rocket::{Route, State, delete, get, patch, post, put, routes};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::crypto::{
    UploadGrantClaims, canonical_json, check_expiry_window, decrypt_envelope, encrypt_envelope,
    is_lower_hex, mint_upload_grant, normalize_address, random_hex, recover_eip191_signer,
    sha256_hex, verify_upload_grant,
};
use super::db::{self, InsertKeyError, NewKeyEnvelope};
use super::{
    MAX_ALLOWED_ACTIONS_PER_KEY, MAX_PUBLIC_KEY_LEN, NonceReplayCache, PROTOCOL_VERSION,
    PqStoreConfig, now_unix,
};
use crate::config::Config;

pub fn routes() -> Vec<Route> {
    routes![
        mint_grant,
        create_key,
        fetch_key,
        update_key,
        delete_key_by_action,
        list_keys,
        update_actions,
        delete_key_by_owner,
    ]
}

const ALLOWED_ALGS: &[&str] = &["X-Wing", "ML-KEM-768", "ML-KEM-1024"];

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
struct UploadGrantRequest {
    action_address: String,
    #[serde(default)]
    pkp_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PutAuth {
    expires_at: i64,
    signature: String,
}

#[derive(Debug, Deserialize)]
struct NoncedAuth {
    nonce: String,
    expires_at: i64,
    signature: String,
}

#[derive(Debug, Deserialize)]
struct CreateKeyRequest {
    upload_grant: String,
    key_id: String,
    pkp_id: String,
    alg: String,
    mode: String,
    public_key: String,
    wrapped_seed: Value,
    auth: PutAuth,
}

#[derive(Debug, Deserialize)]
struct FetchKeyRequest {
    auth: NoncedAuth,
}

#[derive(Debug, Deserialize)]
struct UpdateKeyRequest {
    pkp_id: String,
    mode: String,
    wrapped_seed: Value,
    auth: NoncedAuth,
}

#[derive(Debug, Deserialize)]
struct DeleteByActionRequest {
    auth: NoncedAuth,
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

async fn resolve_owner_wallet(
    auth: &BillingAuth,
    resolver: &Arc<dyn AuthResolver>,
) -> Result<String, ApiReply> {
    let raw = match auth {
        BillingAuth::WalletSigned {
            wallet_address_hex, ..
        } => wallet_address_hex.clone(),
        BillingAuth::ApiKey(key) => match resolver.resolve_api_key(key).await {
            Ok(identity) => identity.wallet_address_hex,
            Err(AuthError::Transient(msg)) => {
                tracing::warn!("pq_store: on-chain API key resolver transient error: {msg}");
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
                    "API key could not be resolved to an account.",
                ));
            }
        },
    };
    normalize_address(&raw).map_err(|_| {
        ApiReply::err(
            Status::InternalServerError,
            "invalid_account_wallet",
            "Resolved account wallet address is malformed.",
        )
    })
}

fn validate_wrapped_seed_binding(
    wrapped_seed: &Value,
    expected_key_id: &str,
    expected_pkp_id: &str,
    expected_alg: &str,
    expected_mode: &str,
) -> Result<String, ApiReply> {
    let obj = wrapped_seed.as_object().ok_or_else(|| {
        ApiReply::err(
            Status::BadRequest,
            "invalid_wrapped_seed",
            "wrapped_seed must be a JSON object.",
        )
    })?;
    let ws_v = obj.get("v").and_then(Value::as_u64);
    let ws_alg = obj.get("alg").and_then(Value::as_str);
    let ws_mode = obj.get("mode").and_then(Value::as_str);
    let ws_key_id = obj.get("keyId").and_then(Value::as_str);
    let ws_pkp_raw = obj.get("pkpId").and_then(Value::as_str);
    let ws_iv = obj.get("iv").and_then(Value::as_str);
    let ws_ct = obj.get("ct").and_then(Value::as_str);

    if ws_v != Some(PROTOCOL_VERSION)
        || ws_alg != Some(expected_alg)
        || ws_mode != Some(expected_mode)
        || ws_key_id != Some(expected_key_id)
        || ws_iv.is_none_or(str::is_empty)
        || ws_ct.is_none_or(str::is_empty)
    {
        return Err(ApiReply::err(
            Status::BadRequest,
            "invalid_wrapped_seed",
            "wrapped_seed fields do not match request metadata.",
        ));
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
    canonical_json(wrapped_seed).map_err(|_| {
        ApiReply::err(
            Status::BadRequest,
            "invalid_wrapped_seed",
            "wrapped_seed must be canonical JSON (safe integers, no floats).",
        )
    })
}

fn validate_mode(mode: &str) -> Result<(), ApiReply> {
    if mode == "pkp-only" || mode == "split" {
        Ok(())
    } else {
        Err(ApiReply::err(
            Status::BadRequest,
            "invalid_mode",
            "mode must be 'pkp-only' or 'split'.",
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
// 1. POST /pq/v1/upload_grant — Mint a single-use, action-pinned upload grant
// ---------------------------------------------------------------------------

#[post("/pq/v1/upload_grant", data = "<data>")]
async fn mint_grant(
    auth: BillingAuth,
    data: Data<'_>,
    cfg: &State<Config>,
    resolver: &State<Arc<dyn AuthResolver>>,
) -> ApiReply {
    let store_cfg = match require_store_config(cfg) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let req: UploadGrantRequest = match read_json_body(data, store_cfg.max_body_bytes).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let owner_wallet = match resolve_owner_wallet(&auth, resolver).await {
        Ok(w) => w,
        Err(r) => return r,
    };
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

    let now = now_unix();
    let claims = UploadGrantClaims {
        v: PROTOCOL_VERSION,
        grant_id: random_hex(16),
        owner_wallet: owner_wallet.clone(),
        action_address: action_address.clone(),
        pkp_id: pkp_id.clone(),
        expires_at: now + store_cfg.grant_ttl_secs,
    };
    let token = match mint_upload_grant(&store_cfg.grant_key, &claims) {
        Ok(t) => t,
        Err(_) => {
            return ApiReply::err(
                Status::InternalServerError,
                "grant_mint_failed",
                "Failed to mint upload grant.",
            );
        }
    };

    ApiReply::ok(
        Status::Ok,
        json!({
            "ok": true,
            "upload_grant": token,
            "grant_id": claims.grant_id,
            "owner_wallet": owner_wallet,
            "action_address": action_address,
            "pkp_id": pkp_id,
            "expires_at": claims.expires_at,
        }),
    )
}

// ---------------------------------------------------------------------------
// 2. POST /pq/v1/keys — Direct TEE post during `keygen`
// ---------------------------------------------------------------------------

#[post("/pq/v1/keys", data = "<data>")]
async fn create_key(data: Data<'_>, cfg: &State<Config>, pool: &State<PgPool>) -> ApiReply {
    let store_cfg = match require_store_config(cfg) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let req: CreateKeyRequest = match read_json_body(data, store_cfg.max_body_bytes).await {
        Ok(r) => r,
        Err(r) => return r,
    };

    let now = now_unix();
    let grant = match verify_upload_grant(&store_cfg.grant_key, &req.upload_grant, now) {
        Ok(g) => g,
        Err(_) => {
            return ApiReply::err(
                Status::Unauthorized,
                "invalid_upload_grant",
                "Upload grant is invalid or expired.",
            );
        }
    };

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
            "pkp_id does not match the upload grant's pinned pkp_id.",
        );
    }
    if let Err(r) = validate_alg(&req.alg) {
        return r;
    }
    if let Err(r) = validate_mode(&req.mode) {
        return r;
    }
    if req.public_key.is_empty() || req.public_key.len() > MAX_PUBLIC_KEY_LEN {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_public_key",
            "public_key is missing or exceeds maximum size.",
        );
    }
    let wrapped_canonical = match validate_wrapped_seed_binding(
        &req.wrapped_seed,
        &req.key_id,
        &pkp_id,
        &req.alg,
        &req.mode,
    ) {
        Ok(c) => c,
        Err(r) => return r,
    };

    if !check_expiry_window(req.auth.expires_at, now) {
        return ApiReply::err(
            Status::Unauthorized,
            "auth_expired",
            "Action signature timestamp is expired or out of bounds.",
        );
    }

    let wrapped_sha256 = sha256_hex(wrapped_canonical.as_bytes());
    let signed_payload = match canonical_json(&json!({
        "v": PROTOCOL_VERSION,
        "domain": "lit-pq-store/put/v1",
        "grantId": grant.grant_id,
        "keyId": req.key_id,
        "pkpId": pkp_id,
        "mode": req.mode,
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
            "action_mismatch",
            "Action identity does not match the upload grant.",
        );
    }

    let (nonce, ciphertext) = match encrypt_envelope(
        &store_cfg.envelope_key,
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
        public_key: &req.public_key,
        allowed_action_addresses: &allowed_actions,
        wrapped_seed_nonce: &nonce,
        wrapped_seed_ciphertext: &ciphertext,
        now,
        max_keys_per_account: store_cfg.max_keys_per_account,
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
                "allowed_action_addresses": allowed_actions,
                "created_at": now,
            }),
        ),
        Err(InsertKeyError::GrantAlreadyUsed) => ApiReply::err(
            Status::Conflict,
            "grant_already_used",
            "Upload grant has already been redeemed.",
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
    key_id: &str,
    data: Data<'_>,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    replay_cache: &State<NonceReplayCache>,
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
    if !is_lower_hex(&req.auth.nonce, 16) {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_nonce",
            "nonce must be 32 lowercase hex characters.",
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

    let signed_payload = match canonical_json(&json!({
        "v": PROTOCOL_VERSION,
        "domain": "lit-pq-store/fetch/v1",
        "keyId": key_id,
        "nonce": req.auth.nonce,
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

    let row = match db::get_key_row(pool, key_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            // Uniform 403 prevents key_id existence enumeration by unauthenticated callers.
            return ApiReply::err(
                Status::Forbidden,
                "forbidden",
                "Not authorized to access this key.",
            );
        }
        Err(err) => {
            log_db_error("fetch_key", &err);
            return ApiReply::err(
                Status::ServiceUnavailable,
                "storage_unavailable",
                "Could not load key envelope.",
            );
        }
    };

    if !row.allowed_action_addresses.iter().any(|a| a == &signer) {
        return ApiReply::err(
            Status::Forbidden,
            "forbidden",
            "Not authorized to access this key.",
        );
    }

    // Record nonce only AFTER verifying signature + allowlist so unauthenticated
    // callers cannot poison the replay cache for a valid nonce.
    if !replay_cache.check_and_record(format!("fetch:{key_id}:{}", req.auth.nonce)) {
        return ApiReply::err(
            Status::Conflict,
            "nonce_replayed",
            "Request nonce has already been used.",
        );
    }

    let plaintext = match decrypt_envelope(
        &store_cfg.envelope_key,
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
            "wrapped_seed": wrapped_seed,
        }),
    )
}

// ---------------------------------------------------------------------------
// 4. PUT /pq/v1/keys/<key_id> — Direct TEE atomic overwrite during `rewrap`
// ---------------------------------------------------------------------------

#[put("/pq/v1/keys/<key_id>", data = "<data>")]
async fn update_key(
    key_id: &str,
    data: Data<'_>,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    replay_cache: &State<NonceReplayCache>,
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
    if !is_lower_hex(&req.auth.nonce, 16) {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_nonce",
            "nonce must be 32 lowercase hex characters.",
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
    if let Err(r) = validate_mode(&req.mode) {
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

    let row = match db::get_key_row(pool, key_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            return ApiReply::err(
                Status::Forbidden,
                "forbidden",
                "Not authorized to update this key.",
            );
        }
        Err(err) => {
            log_db_error("update_key_read", &err);
            return ApiReply::err(
                Status::ServiceUnavailable,
                "storage_unavailable",
                "Could not load key envelope.",
            );
        }
    };

    let wrapped_canonical = match validate_wrapped_seed_binding(
        &req.wrapped_seed,
        key_id,
        &pkp_id,
        &row.alg,
        &req.mode,
    ) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let wrapped_sha256 = sha256_hex(wrapped_canonical.as_bytes());
    let signed_payload = match canonical_json(&json!({
        "v": PROTOCOL_VERSION,
        "domain": "lit-pq-store/update/v1",
        "keyId": key_id,
        "pkpId": pkp_id,
        "mode": req.mode,
        "wrappedSeedSha256": wrapped_sha256,
        "nonce": req.auth.nonce,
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
    if !row.allowed_action_addresses.iter().any(|a| a == &signer) {
        return ApiReply::err(
            Status::Forbidden,
            "forbidden",
            "Not authorized to update this key.",
        );
    }
    if !replay_cache.check_and_record(format!("update:{key_id}:{}", req.auth.nonce)) {
        return ApiReply::err(
            Status::Conflict,
            "nonce_replayed",
            "Request nonce has already been used.",
        );
    }

    let (nonce, ciphertext) = match encrypt_envelope(
        &store_cfg.envelope_key,
        &row.key_id,
        &row.owner_wallet,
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

    match db::update_key_envelope(pool, key_id, &pkp_id, &req.mode, &nonce, &ciphertext, now).await
    {
        Ok(true) => ApiReply::ok(
            Status::Ok,
            json!({
                "ok": true,
                "key_id": key_id,
                "pkp_id": pkp_id,
                "mode": req.mode,
                "updated_at": now,
            }),
        ),
        Ok(false) => ApiReply::err(
            Status::NotFound,
            "not_found",
            "Key was deleted before update completed.",
        ),
        Err(err) => {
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
// 5. POST /pq/v1/keys/<key_id>/delete — Direct TEE hard-delete (forward secrecy)
// ---------------------------------------------------------------------------

#[post("/pq/v1/keys/<key_id>/delete", data = "<data>")]
async fn delete_key_by_action(
    key_id: &str,
    data: Data<'_>,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    replay_cache: &State<NonceReplayCache>,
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
    if !is_lower_hex(&req.auth.nonce, 16) {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_nonce",
            "nonce must be 32 lowercase hex characters.",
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

    let signed_payload = match canonical_json(&json!({
        "v": PROTOCOL_VERSION,
        "domain": "lit-pq-store/delete/v1",
        "keyId": key_id,
        "nonce": req.auth.nonce,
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

    let row = match db::get_key_row(pool, key_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            return ApiReply::err(
                Status::Forbidden,
                "forbidden",
                "Not authorized to delete this key.",
            );
        }
        Err(err) => {
            log_db_error("delete_key_action_read", &err);
            return ApiReply::err(
                Status::ServiceUnavailable,
                "storage_unavailable",
                "Could not load key envelope.",
            );
        }
    };
    if !row.allowed_action_addresses.iter().any(|a| a == &signer) {
        return ApiReply::err(
            Status::Forbidden,
            "forbidden",
            "Not authorized to delete this key.",
        );
    }
    if !replay_cache.check_and_record(format!("delete:{key_id}:{}", req.auth.nonce)) {
        return ApiReply::err(
            Status::Conflict,
            "nonce_replayed",
            "Request nonce has already been used.",
        );
    }

    match db::delete_key_by_id(pool, key_id).await {
        Ok(_) => ApiReply::ok(
            Status::Ok,
            json!({ "ok": true, "deleted": true, "key_id": key_id }),
        ),
        Err(err) => {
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
// 6. GET /pq/v1/keys — Account metadata list (NEVER returns wrapped_seed)
// ---------------------------------------------------------------------------

#[get("/pq/v1/keys")]
async fn list_keys(
    auth: BillingAuth,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    resolver: &State<Arc<dyn AuthResolver>>,
) -> ApiReply {
    if let Err(r) = require_store_config(cfg) {
        return r;
    }
    let owner_wallet = match resolve_owner_wallet(&auth, resolver).await {
        Ok(w) => w,
        Err(r) => return r,
    };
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
// 7. PATCH /pq/v1/keys/<key_id>/actions — Owner updates allowed action CIDs
// ---------------------------------------------------------------------------

#[patch("/pq/v1/keys/<key_id>/actions", data = "<data>")]
async fn update_actions(
    key_id: &str,
    auth: BillingOwnerAuth,
    data: Data<'_>,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    resolver: &State<Arc<dyn AuthResolver>>,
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
    if req.allowed_action_addresses.is_empty()
        || req.allowed_action_addresses.len() > MAX_ALLOWED_ACTIONS_PER_KEY
    {
        return ApiReply::err(
            Status::BadRequest,
            "invalid_actions",
            format!(
                "allowed_action_addresses must contain 1 to {MAX_ALLOWED_ACTIONS_PER_KEY} addresses."
            ),
        );
    }
    let mut normalized = Vec::with_capacity(req.allowed_action_addresses.len());
    for raw in &req.allowed_action_addresses {
        let addr = match normalize_address(raw) {
            Ok(a) => a,
            Err(_) => {
                return ApiReply::err(
                    Status::BadRequest,
                    "invalid_action_address",
                    "Every entry in allowed_action_addresses must be a valid EVM address.",
                );
            }
        };
        if !normalized.contains(&addr) {
            normalized.push(addr);
        }
    }
    let owner_wallet = match resolve_owner_wallet(&auth, resolver).await {
        Ok(w) => w,
        Err(r) => return r,
    };
    let now = now_unix();
    match db::update_allowed_actions(pool, key_id, &owner_wallet, &normalized, now).await {
        Ok(true) => ApiReply::ok(
            Status::Ok,
            json!({
                "ok": true,
                "key_id": key_id,
                "allowed_action_addresses": normalized,
                "updated_at": now,
            }),
        ),
        Ok(false) => ApiReply::err(
            Status::NotFound,
            "not_found",
            "Key not found for this account.",
        ),
        Err(err) => {
            log_db_error("update_actions", &err);
            ApiReply::err(
                Status::ServiceUnavailable,
                "storage_unavailable",
                "Could not update allowed actions.",
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 8. DELETE /pq/v1/keys/<key_id> — Owner permanently destroys wrappedSeed
// ---------------------------------------------------------------------------

#[delete("/pq/v1/keys/<key_id>")]
async fn delete_key_by_owner(
    key_id: &str,
    auth: BillingOwnerAuth,
    cfg: &State<Config>,
    pool: &State<PgPool>,
    resolver: &State<Arc<dyn AuthResolver>>,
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
    match db::delete_key_for_owner(pool, key_id, &owner_wallet).await {
        Ok(true) => ApiReply::ok(
            Status::Ok,
            json!({ "ok": true, "deleted": true, "key_id": key_id }),
        ),
        Ok(false) => ApiReply::err(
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
    use super::*;
    use alloy::signers::SignerSync;
    use alloy::signers::local::PrivateKeySigner;
    use async_trait::async_trait;
    use base64::Engine;
    use lit_billing_core::billing_auth::{ResolvedIdentity, WalletAuthPayload};
    use rocket::http::Header;
    use rocket::local::asynchronous::Client;

    struct FixedKeyResolver {
        wallet: String,
    }

    #[async_trait]
    impl AuthResolver for FixedKeyResolver {
        async fn verify_wallet_auth(
            &self,
            _: &WalletAuthPayload,
        ) -> Result<ResolvedIdentity, AuthError> {
            Ok(ResolvedIdentity {
                wallet_address_hex: self.wallet.clone(),
                api_key_hash_hex: "0x00".into(),
            })
        }

        async fn resolve_api_key(&self, api_key: &str) -> Result<ResolvedIdentity, AuthError> {
            if api_key == "invalid" {
                return Err(AuthError::BadCredentials("bad".into()));
            }
            Ok(ResolvedIdentity {
                wallet_address_hex: self.wallet.clone(),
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
            public_base_url: "http://unused".into(),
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
        PqStoreConfig::parse(&key, 10, 16_384, 300).unwrap()
    }

    #[tokio::test]
    async fn disabled_store_fails_closed_with_503() {
        let owner = PrivateKeySigner::random();
        let owner_addr = format!("{:#x}", owner.address());
        let resolver: Arc<dyn AuthResolver> = Arc::new(FixedKeyResolver {
            wallet: owner_addr.clone(),
        });
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/nonexistent")
            .unwrap();
        let rocket = rocket::build()
            .manage(base_test_config(None))
            .manage(pool)
            .manage(resolver)
            .manage(NonceReplayCache::new())
            .mount("/", routes());
        let client = Client::tracked(rocket).await.unwrap();

        let resp = client
            .post("/pq/v1/upload_grant")
            .header(Header::new("X-Api-Key", master_api_key_for(&owner)))
            .body(json!({ "action_address": owner_addr }).to_string())
            .dispatch()
            .await;
        assert_eq!(resp.status(), Status::ServiceUnavailable);
        assert_eq!(resp.headers().get_one("Cache-Control"), Some("no-store"));

        let resp2 = client
            .post("/pq/v1/keys/00112233445566778899aabbccddeeff/fetch")
            .body(r#"{"auth":{"nonce":"00112233445566778899aabbccddeeff","expires_at":1,"signature":"0x00"}}"#)
            .dispatch()
            .await;
        assert_eq!(resp2.status(), Status::ServiceUnavailable);
    }

    #[tokio::test]
    async fn mint_grant_works_without_db_and_verifies_claims() {
        let owner = PrivateKeySigner::random();
        let action = PrivateKeySigner::random();
        let pkp = PrivateKeySigner::random();
        let owner_addr = format!("{:#x}", owner.address());
        let action_addr = format!("{:#x}", action.address());
        let pkp_addr = format!("{:#x}", pkp.address());
        let store_cfg = test_store_cfg();
        let resolver: Arc<dyn AuthResolver> = Arc::new(FixedKeyResolver {
            wallet: owner_addr.clone(),
        });
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/nonexistent")
            .unwrap();
        let rocket = rocket::build()
            .manage(base_test_config(Some(store_cfg.clone())))
            .manage(pool)
            .manage(resolver)
            .manage(NonceReplayCache::new())
            .mount("/", routes());
        let client = Client::tracked(rocket).await.unwrap();

        let resp = client
            .post("/pq/v1/upload_grant")
            .header(Header::new("X-Api-Key", master_api_key_for(&owner)))
            .body(
                json!({
                    "action_address": action_addr,
                    "pkp_id": pkp_addr,
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(resp.status(), Status::Ok);
        let body: Value = resp.into_json().await.unwrap();
        let token = body["upload_grant"].as_str().unwrap();
        let claims = verify_upload_grant(&store_cfg.grant_key, token, now_unix()).unwrap();
        assert_eq!(claims.owner_wallet, owner_addr);
        assert_eq!(claims.action_address, action_addr);
        assert_eq!(claims.pkp_id.as_deref(), Some(pkp_addr.as_str()));
    }

    #[tokio::test]
    async fn full_postgres_lifecycle_put_fetch_rewrap_allowlist_and_delete() {
        let Ok(db_url) = std::env::var("DATABASE_URL") else {
            return;
        };
        if db_url.trim().is_empty() {
            return;
        }
        let pool = crate::db::connect(&db_url).await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();

        let owner = PrivateKeySigner::random();
        let action1 = PrivateKeySigner::random();
        let action2 = PrivateKeySigner::random();
        let rogue_action = PrivateKeySigner::random();
        let pkp1 = PrivateKeySigner::random();
        let pkp2 = PrivateKeySigner::random();

        let owner_addr = format!("{:#x}", owner.address());
        let action1_addr = format!("{:#x}", action1.address());
        let action2_addr = format!("{:#x}", action2.address());
        let pkp1_addr = format!("{:#x}", pkp1.address());
        let pkp2_addr = format!("{:#x}", pkp2.address());
        let owner_key = master_api_key_for(&owner);

        let resolver: Arc<dyn AuthResolver> = Arc::new(FixedKeyResolver {
            wallet: owner_addr.clone(),
        });
        let rocket = rocket::build()
            .manage(base_test_config(Some(test_store_cfg())))
            .manage(pool.clone())
            .manage(resolver)
            .manage(NonceReplayCache::new())
            .mount("/", routes());
        let client = Client::tracked(rocket).await.unwrap();

        // 1. Mint upload grant pinned to action1 + pkp1
        let grant_resp: Value = client
            .post("/pq/v1/upload_grant")
            .header(Header::new("X-Api-Key", owner_key.clone()))
            .body(json!({ "action_address": action1_addr, "pkp_id": pkp1_addr }).to_string())
            .dispatch()
            .await
            .into_json()
            .await
            .unwrap();
        let upload_grant = grant_resp["upload_grant"].as_str().unwrap().to_string();
        let grant_id = grant_resp["grant_id"].as_str().unwrap().to_string();

        // 2. Direct TEE POST /pq/v1/keys signed by action1
        let key_id = random_hex(16);
        let wrapped_seed = json!({
            "v": 1,
            "alg": "X-Wing",
            "mode": "pkp-only",
            "pkpId": pkp1_addr,
            "keyId": key_id,
            "authorizedDecryptor": null,
            "iv": "AAAAAAAAAAAAAAAA",
            "ct": "BBBBBBBBBBBBBBBBBBBBBBBB"
        });
        let wrapped_canon = canonical_json(&wrapped_seed).unwrap();
        let expires_at = now_unix() + 60;
        let put_msg = canonical_json(&json!({
            "v": 1,
            "domain": "lit-pq-store/put/v1",
            "grantId": grant_id,
            "keyId": key_id,
            "pkpId": pkp1_addr,
            "mode": "pkp-only",
            "wrappedSeedSha256": sha256_hex(wrapped_canon.as_bytes()),
            "expiresAt": expires_at,
        }))
        .unwrap();
        let put_sig = format!(
            "0x{}",
            hex::encode(
                action1
                    .sign_message_sync(put_msg.as_bytes())
                    .unwrap()
                    .as_bytes()
            )
        );

        let create_body = json!({
            "upload_grant": upload_grant,
            "key_id": key_id,
            "pkp_id": pkp1_addr,
            "alg": "X-Wing",
            "mode": "pkp-only",
            "public_key": "cHVibGljLWtleQ==",
            "wrapped_seed": wrapped_seed,
            "auth": { "expires_at": expires_at, "signature": put_sig },
        });

        let create_resp = client
            .post("/pq/v1/keys")
            .body(create_body.to_string())
            .dispatch()
            .await;
        assert_eq!(create_resp.status(), Status::Created);

        // Replaying the same single-use grant fails with 409 Conflict.
        let replay_grant = client
            .post("/pq/v1/keys")
            .body(create_body.to_string())
            .dispatch()
            .await;
        assert_eq!(replay_grant.status(), Status::Conflict);

        // 3. Rogue action cannot fetch wrappedSeed (403)
        let rogue_nonce = random_hex(16);
        let rogue_msg = canonical_json(&json!({
            "v": 1,
            "domain": "lit-pq-store/fetch/v1",
            "keyId": key_id,
            "nonce": rogue_nonce,
            "expiresAt": expires_at,
        }))
        .unwrap();
        let rogue_sig = format!(
            "0x{}",
            hex::encode(
                rogue_action
                    .sign_message_sync(rogue_msg.as_bytes())
                    .unwrap()
                    .as_bytes()
            )
        );
        let rogue_resp = client
            .post(format!("/pq/v1/keys/{key_id}/fetch"))
            .body(
                json!({ "auth": { "nonce": rogue_nonce, "expires_at": expires_at, "signature": rogue_sig } })
                    .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(rogue_resp.status(), Status::Forbidden);

        // 4. action1 fetches wrappedSeed cleanly
        let fetch_nonce = random_hex(16);
        let fetch_msg = canonical_json(&json!({
            "v": 1,
            "domain": "lit-pq-store/fetch/v1",
            "keyId": key_id,
            "nonce": fetch_nonce,
            "expiresAt": expires_at,
        }))
        .unwrap();
        let fetch_sig = format!(
            "0x{}",
            hex::encode(
                action1
                    .sign_message_sync(fetch_msg.as_bytes())
                    .unwrap()
                    .as_bytes()
            )
        );
        let fetch_body = json!({
            "auth": { "nonce": fetch_nonce, "expires_at": expires_at, "signature": fetch_sig }
        })
        .to_string();
        let fetch_resp = client
            .post(format!("/pq/v1/keys/{key_id}/fetch"))
            .body(fetch_body.clone())
            .dispatch()
            .await;
        assert_eq!(fetch_resp.status(), Status::Ok);
        let fetched: Value = fetch_resp.into_json().await.unwrap();
        assert_eq!(fetched["wrapped_seed"], wrapped_seed);

        // Replaying the same fetch nonce fails with 409 Conflict.
        let fetch_replay = client
            .post(format!("/pq/v1/keys/{key_id}/fetch"))
            .body(fetch_body)
            .dispatch()
            .await;
        assert_eq!(fetch_replay.status(), Status::Conflict);

        // 5. GET /pq/v1/keys returns metadata ONLY (never wrapped_seed)
        let list_resp: Value = client
            .get("/pq/v1/keys")
            .header(Header::new("X-Api-Key", owner_key.clone()))
            .dispatch()
            .await
            .into_json()
            .await
            .unwrap();
        let keys = list_resp["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0]["key_id"], key_id);
        assert!(keys[0].get("wrapped_seed").is_none());

        // 6. Owner adds action2 via PATCH, then action2 performs PUT rewrap to pkp2 + split
        let patch_resp = client
            .patch(format!("/pq/v1/keys/{key_id}/actions"))
            .header(Header::new("X-Api-Key", owner_key.clone()))
            .body(json!({ "allowed_action_addresses": [action1_addr, action2_addr] }).to_string())
            .dispatch()
            .await;
        assert_eq!(patch_resp.status(), Status::Ok);

        let rewrapped_seed = json!({
            "v": 1,
            "alg": "X-Wing",
            "mode": "split",
            "pkpId": pkp2_addr,
            "keyId": key_id,
            "authorizedDecryptor": null,
            "iv": "CCCCCCCCCCCCCCCC",
            "ct": "DDDDDDDDDDDDDDDDDDDDDDDD"
        });
        let rewrapped_canon = canonical_json(&rewrapped_seed).unwrap();
        let upd_nonce = random_hex(16);
        let upd_msg = canonical_json(&json!({
            "v": 1,
            "domain": "lit-pq-store/update/v1",
            "keyId": key_id,
            "pkpId": pkp2_addr,
            "mode": "split",
            "wrappedSeedSha256": sha256_hex(rewrapped_canon.as_bytes()),
            "nonce": upd_nonce,
            "expiresAt": expires_at,
        }))
        .unwrap();
        let upd_sig = format!(
            "0x{}",
            hex::encode(
                action2
                    .sign_message_sync(upd_msg.as_bytes())
                    .unwrap()
                    .as_bytes()
            )
        );
        let upd_resp = client
            .put(format!("/pq/v1/keys/{key_id}"))
            .body(
                json!({
                    "pkp_id": pkp2_addr,
                    "mode": "split",
                    "wrapped_seed": rewrapped_seed,
                    "auth": { "nonce": upd_nonce, "expires_at": expires_at, "signature": upd_sig },
                })
                .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(upd_resp.status(), Status::Ok);

        // 7. Hard-delete via owner DELETE, then subsequent fetch returns 403
        let del_resp = client
            .delete(format!("/pq/v1/keys/{key_id}"))
            .header(Header::new("X-Api-Key", owner_key))
            .dispatch()
            .await;
        assert_eq!(del_resp.status(), Status::Ok);

        let fetch_after_del_nonce = random_hex(16);
        let msg_after = canonical_json(&json!({
            "v": 1,
            "domain": "lit-pq-store/fetch/v1",
            "keyId": key_id,
            "nonce": fetch_after_del_nonce,
            "expiresAt": expires_at,
        }))
        .unwrap();
        let sig_after = format!(
            "0x{}",
            hex::encode(
                action1
                    .sign_message_sync(msg_after.as_bytes())
                    .unwrap()
                    .as_bytes()
            )
        );
        let after_resp = client
            .post(format!("/pq/v1/keys/{key_id}/fetch"))
            .body(
                json!({ "auth": { "nonce": fetch_after_del_nonce, "expires_at": expires_at, "signature": sig_after } })
                    .to_string(),
            )
            .dispatch()
            .await;
        assert_eq!(after_resp.status(), Status::Forbidden);
    }
}
