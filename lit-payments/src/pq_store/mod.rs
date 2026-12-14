//! Post-quantum key-envelope storage service (`/pq/v1/*`).
//!
//! Stores tiny (~300 B) TEE-wrapped PQ key seeds (`wrappedSeed`) in Postgres,
//! encrypted a second time at rest under Railway's versioned pure-symmetric
//! 256-bit `PQ_STORE_ENCRYPTION_KEY` keyring (zero elliptic-curve dependency).
//!
//! - The Lit Action generates a truly random X-Wing / ML-KEM seed inside the
//!   Chipotle TEE, wraps it under the Vault PKP (plus an optional independent
//!   non-EC secret), and POSTs `wrappedSeed` directly to `POST /pq/v1/keys`.
//!   `wrappedSeed` never touches the client's machine unless explicitly opted in.
//! - Every action-signed operation (`put`, `fetch`, `update`, `delete`,
//!   `rotate_actions`) requires BOTH:
//!     1. A short-lived, audience-bound, tenant-bound, single-use operation
//!        grant minted via `POST /pq/v1/grants` and atomically redeemed inside
//!        Postgres (`pq_store_used_grants`), AND
//!     2. A fresh audience-bound EIP-191 signature from an allowlisted Lit
//!        Action CID identity (`Lit.Actions.getLitActionPrivateKey()`), with
//!        explicit `auth.alg` tagging for future PQ action credentials.
//! - Optional per-key non-EC `fetch_secret_sha256` and `PQ_STORE_DISABLE_EC_FETCH`
//!   let operators enforce EC-root-independent fetch authentication before Q-Day.
//! - Optional owner-consented lock flags (`lock_allowlist`, `lock_owner_delete`)
//!   with an action-signed successor path (`POST /pq/v1/keys/<key_id>/actions`)
//!   prevent owner allowlist injection or unilateral deletion while preserving
//!   CID/PQ migration.
//!
//! The feature is off unless `PQ_STORE_ENCRYPTION_KEY` is configured; every
//! `/pq/v1/*` request then fails closed with `503 Service Unavailable`.

pub mod crypto;
pub mod db;
pub mod rate_limit;
pub mod routes;

pub use rate_limit::{PqStoreIpRateLimit, PqStoreRateLimiter};

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use sqlx::PgPool;
use url::Url;

/// Protocol version bound in canonical signed payloads and grant claims.
pub const PROTOCOL_VERSION: u64 = 1;
/// Maximum allowed validity horizon for action-signed requests (seconds).
pub const MAX_SIG_TTL_SECONDS: i64 = 120;
/// Allowed clock skew on request timestamps (seconds).
pub const CLOCK_SKEW_SECONDS: i64 = 30;
/// Maximum number of action addresses allowlisted per key row.
pub const MAX_ALLOWED_ACTIONS_PER_KEY: usize = 16;
/// Minimum decoded length of a PQ public key (ML-KEM-768 = 1184 B).
pub const MIN_PUBLIC_KEY_BYTES: usize = 1184;
/// Maximum decoded length of a PQ public key (ML-KEM-1024 = 1568 B).
pub const MAX_PUBLIC_KEY_BYTES: usize = 1568;
/// Minimum decoded length of wrappedSeed `ct` (32 B seed + 16 B GCM tag).
pub const MIN_WRAPPED_CT_BYTES: usize = 48;
/// Maximum decoded length of wrappedSeed `ct` (headroom for future PQ seeds).
pub const MAX_WRAPPED_CT_BYTES: usize = 256;
/// Interval between background purges of expired redeemed grants (seconds).
const GRANT_PURGE_INTERVAL_SECS: u64 = 3600;

#[derive(Clone)]
pub struct PqStoreConfig {
    /// Active key version used for newly encrypted/updated rows.
    pub active_key_version: i32,
    /// Keyring mapping `enc_key_version -> 32-byte AES-256-GCM envelope subkey`.
    /// Always contains `active_key_version`, plus any previous versions from
    /// `PQ_STORE_PREVIOUS_ENCRYPTION_KEYS` for zero-downtime key rotation.
    pub envelope_keys: BTreeMap<i32, [u8; 32]>,
    /// HMAC-SHA256 keys for verifying op grants (active key first, followed by
    /// previous keys so in-flight grants survive key rotation).
    pub grant_keys: Vec<[u8; 32]>,
    /// Canonical origin (`scheme://host[:port]`) bound as `aud` in grants and
    /// every action-signed payload.
    pub audience: String,
    /// Per-account cap on stored key envelopes (prevents DB bloat).
    pub max_keys_per_account: i64,
    /// Per-account cap on locked (`lock_allowlist || lock_owner_delete`) keys.
    pub max_locked_keys_per_account: i64,
    /// Maximum JSON request body size in bytes.
    pub max_body_bytes: usize,
    /// Lifetime of a minted `put` grant in seconds (30..=300).
    pub put_grant_ttl_secs: i64,
    /// Lifetime of a minted `fetch`/`update`/`delete`/`rotate_actions` grant (15..=60).
    pub op_grant_ttl_secs: i64,
    /// Emergency/pre-Q-Day switch: reject `fetch` requests authenticated solely
    /// by EC (`eip191-secp256k1`) unless the key also enforces a non-EC
    /// `fetch_secret_sha256`.
    pub disable_ec_fetch: bool,
}

impl std::fmt::Debug for PqStoreConfig {
    /// Redacts key material from all logs and debug formatting.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let versions: Vec<i32> = self.envelope_keys.keys().copied().collect();
        f.debug_struct("PqStoreConfig")
            .field("active_key_version", &self.active_key_version)
            .field("key_versions", &versions)
            .field("audience", &self.audience)
            .field("max_keys_per_account", &self.max_keys_per_account)
            .field(
                "max_locked_keys_per_account",
                &self.max_locked_keys_per_account,
            )
            .field("max_body_bytes", &self.max_body_bytes)
            .field("put_grant_ttl_secs", &self.put_grant_ttl_secs)
            .field("op_grant_ttl_secs", &self.op_grant_ttl_secs)
            .field("disable_ec_fetch", &self.disable_ec_fetch)
            .finish_non_exhaustive()
    }
}

pub struct PqStoreConfigInput<'a> {
    pub raw_key: &'a str,
    pub active_key_version: i32,
    pub previous_keys_raw: Option<&'a str>,
    pub audience_raw: &'a str,
    pub max_keys_per_account: i64,
    pub max_locked_keys_per_account: i64,
    pub max_body_bytes: i64,
    pub put_grant_ttl_secs: i64,
    pub op_grant_ttl_secs: i64,
    pub disable_ec_fetch: bool,
}

impl PqStoreConfig {
    /// Returns `Ok(None)` when `PQ_STORE_ENCRYPTION_KEY` is unset (feature off).
    /// Fails loudly at startup if set to an invalid value.
    pub fn from_env(default_public_base_url: &str) -> Result<Option<Self>> {
        let Some(raw_key) = env_trimmed("PQ_STORE_ENCRYPTION_KEY") else {
            return Ok(None);
        };
        let active_key_version = optional_i64("PQ_STORE_KEY_VERSION", 1)?;
        let active_key_version = i32::try_from(active_key_version)
            .context("PQ_STORE_KEY_VERSION must fit in a 32-bit integer")?;
        let previous_keys_raw = env_trimmed("PQ_STORE_PREVIOUS_ENCRYPTION_KEYS");
        let audience_raw =
            env_trimmed("PQ_STORE_AUDIENCE").unwrap_or_else(|| default_public_base_url.to_string());
        let max_keys_per_account = optional_i64("PQ_STORE_MAX_KEYS_PER_ACCOUNT", 500)?;
        let max_locked_keys_per_account = optional_i64("PQ_STORE_MAX_LOCKED_KEYS_PER_ACCOUNT", 50)?;
        let max_body_bytes = optional_i64("PQ_STORE_MAX_BODY_BYTES", 16_384)?;
        let put_grant_ttl_secs = optional_i64("PQ_STORE_GRANT_TTL_SECONDS", 300)?;
        let op_grant_ttl_secs = optional_i64("PQ_STORE_OP_GRANT_TTL_SECONDS", 60)?;
        let disable_ec_fetch = optional_bool("PQ_STORE_DISABLE_EC_FETCH", false);

        Self::parse(PqStoreConfigInput {
            raw_key: &raw_key,
            active_key_version,
            previous_keys_raw: previous_keys_raw.as_deref(),
            audience_raw: &audience_raw,
            max_keys_per_account,
            max_locked_keys_per_account,
            max_body_bytes,
            put_grant_ttl_secs,
            op_grant_ttl_secs,
            disable_ec_fetch,
        })
        .map(Some)
    }

    pub fn parse(input: PqStoreConfigInput<'_>) -> Result<Self> {
        if input.active_key_version < 1 {
            bail!(
                "PQ_STORE_KEY_VERSION must be >= 1; got {}",
                input.active_key_version
            );
        }
        let audience = normalize_origin(input.audience_raw)
            .context("PQ_STORE_AUDIENCE / PUBLIC_BASE_URL must be a valid http(s) origin")?;
        if input.max_keys_per_account <= 0 {
            bail!(
                "PQ_STORE_MAX_KEYS_PER_ACCOUNT must be > 0; got {}",
                input.max_keys_per_account
            );
        }
        if input.max_locked_keys_per_account < 0
            || input.max_locked_keys_per_account > input.max_keys_per_account
        {
            bail!(
                "PQ_STORE_MAX_LOCKED_KEYS_PER_ACCOUNT must be between 0 and max_keys_per_account ({}); got {}",
                input.max_keys_per_account,
                input.max_locked_keys_per_account
            );
        }
        if !(1024..=262_144).contains(&input.max_body_bytes) {
            bail!(
                "PQ_STORE_MAX_BODY_BYTES must be between 1024 and 262144; got {}",
                input.max_body_bytes
            );
        }
        if !(30..=300).contains(&input.put_grant_ttl_secs) {
            bail!(
                "PQ_STORE_GRANT_TTL_SECONDS must be between 30 and 300; got {}",
                input.put_grant_ttl_secs
            );
        }
        if !(15..=60).contains(&input.op_grant_ttl_secs) {
            bail!(
                "PQ_STORE_OP_GRANT_TTL_SECONDS must be between 15 and 60; got {}",
                input.op_grant_ttl_secs
            );
        }

        let active_master = decode_master_key(input.raw_key)?;
        let active_env_key =
            crypto::derive_subkey(&active_master, b"lit-pq-store/envelope-aes256gcm/v1")?;
        let active_grant_key =
            crypto::derive_subkey(&active_master, b"lit-pq-store/upload-grant-hmac/v1")?;

        let mut envelope_keys = BTreeMap::new();
        envelope_keys.insert(input.active_key_version, active_env_key);
        let mut grant_keys = vec![active_grant_key];

        if let Some(prev_raw) = input.previous_keys_raw {
            for entry in prev_raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let (ver_str, key_str) = entry.split_once(':').ok_or_else(|| {
                    anyhow!(
                        "PQ_STORE_PREVIOUS_ENCRYPTION_KEYS entries must have format '<version>:<key>'"
                    )
                })?;
                let ver: i32 = ver_str
                    .trim()
                    .parse()
                    .context("invalid key version in PQ_STORE_PREVIOUS_ENCRYPTION_KEYS")?;
                if ver < 1 {
                    bail!("previous key version must be >= 1; got {ver}");
                }
                if envelope_keys.contains_key(&ver) {
                    bail!("duplicate key version {ver} in PQ_STORE_PREVIOUS_ENCRYPTION_KEYS");
                }
                let prev_master = decode_master_key(key_str)?;
                let prev_env =
                    crypto::derive_subkey(&prev_master, b"lit-pq-store/envelope-aes256gcm/v1")?;
                let prev_grant =
                    crypto::derive_subkey(&prev_master, b"lit-pq-store/upload-grant-hmac/v1")?;
                envelope_keys.insert(ver, prev_env);
                grant_keys.push(prev_grant);
            }
        }

        Ok(Self {
            active_key_version: input.active_key_version,
            envelope_keys,
            grant_keys,
            audience,
            max_keys_per_account: input.max_keys_per_account,
            max_locked_keys_per_account: input.max_locked_keys_per_account,
            max_body_bytes: input.max_body_bytes as usize,
            put_grant_ttl_secs: input.put_grant_ttl_secs,
            op_grant_ttl_secs: input.op_grant_ttl_secs,
            disable_ec_fetch: input.disable_ec_fetch,
        })
    }

    pub fn active_envelope_key(&self) -> Result<&[u8; 32]> {
        self.envelope_keys
            .get(&self.active_key_version)
            .ok_or_else(|| anyhow!("active key version {} missing", self.active_key_version))
    }

    pub fn envelope_key_for(&self, version: i32) -> Option<&[u8; 32]> {
        self.envelope_keys.get(&version)
    }

    pub fn active_grant_key(&self) -> Result<&[u8; 32]> {
        self.grant_keys
            .first()
            .ok_or_else(|| anyhow!("active grant key missing"))
    }
}

/// Normalize an HTTP(S) origin string (`scheme://host[:port]`), rejecting
/// credentials, non-root paths, queries, and fragments.
pub fn normalize_origin(raw: &str) -> Result<String> {
    let parsed = Url::parse(raw.trim()).context("parsing origin URL")?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => bail!("unsupported origin scheme {other:?}"),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("origin URL must not contain userinfo");
    }
    if parsed.path() != "/" && !parsed.path().is_empty() {
        bail!("origin URL must not contain a path component");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        bail!("origin URL must not contain query or fragment");
    }
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" {
        bail!("origin URL has no valid host");
    }
    Ok(origin)
}

/// Spawn a periodic background task that purges expired consumed grants from
/// `pq_store_used_grants`, leaving a `CLOCK_SKEW_SECONDS` margin so grants
/// still inside the skew window cannot be replayed.
pub fn spawn_grant_purger(pool: PgPool) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(GRANT_PURGE_INTERVAL_SECS));
        // Skip immediate tick; startup already ran a boot purge.
        interval.tick().await;
        loop {
            interval.tick().await;
            let cutoff = now_unix() - CLOCK_SKEW_SECONDS;
            match db::purge_expired_grants(&pool, cutoff).await {
                Ok(n) if n > 0 => {
                    tracing::info!(purged = n, "pq_store: purged expired redeemed grants");
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!("pq_store: periodic expired grant purge failed: {e}");
                }
            }
        }
    });
}

fn decode_master_key(raw: &str) -> Result<Vec<u8>> {
    let trimmed = raw.trim();
    let hex_candidate = trimmed.strip_prefix("0x").unwrap_or(trimmed);
    if hex_candidate.len() >= 64
        && hex_candidate.len().is_multiple_of(2)
        && hex_candidate.bytes().all(|b| b.is_ascii_hexdigit())
    {
        let bytes = hex::decode(hex_candidate).context("decoding PQ_STORE_ENCRYPTION_KEY hex")?;
        if bytes.len() >= 32 {
            return Ok(bytes);
        }
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(trimmed))
        .context("PQ_STORE_ENCRYPTION_KEY must be base64 or hex decoding to at least 32 bytes")?;
    if bytes.len() < 32 {
        bail!(
            "PQ_STORE_ENCRYPTION_KEY decodes to {} bytes; need at least 32. \
             Generate one with `openssl rand -base64 32`.",
            bytes.len()
        );
    }
    Ok(bytes)
}

pub fn now_unix() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

fn env_trimmed(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn optional_i64(name: &str, default: i64) -> Result<i64> {
    match env_trimmed(name) {
        Some(v) => v
            .parse::<i64>()
            .with_context(|| format!("env var {name} must be an integer; got {v:?}")),
        None => Ok(default),
    }
}

fn optional_bool(name: &str, default: bool) -> bool {
    match env_trimmed(name) {
        Some(v) => matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"),
        None => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keyring_and_redacts_debug() {
        let k1 = base64::engine::general_purpose::STANDARD.encode([0x11u8; 32]);
        let k2 = base64::engine::general_purpose::STANDARD.encode([0x22u8; 32]);
        let prev = format!("1:{k1}");
        let cfg = PqStoreConfig::parse(PqStoreConfigInput {
            raw_key: &k2,
            active_key_version: 2,
            previous_keys_raw: Some(&prev),
            audience_raw: "https://payments.litprotocol.com/",
            max_keys_per_account: 500,
            max_locked_keys_per_account: 50,
            max_body_bytes: 16_384,
            put_grant_ttl_secs: 300,
            op_grant_ttl_secs: 60,
            disable_ec_fetch: false,
        })
        .unwrap();

        assert_eq!(cfg.active_key_version, 2);
        assert_eq!(cfg.audience, "https://payments.litprotocol.com");
        assert!(cfg.envelope_key_for(1).is_some());
        assert!(cfg.envelope_key_for(2).is_some());
        assert_ne!(cfg.envelope_key_for(1), cfg.envelope_key_for(2));
        assert_eq!(cfg.grant_keys.len(), 2);

        let debug = format!("{cfg:?}");
        assert!(!debug.contains("envelope_keys"));
        assert!(!debug.contains("grant_keys"));
        assert!(debug.contains("https://payments.litprotocol.com"));
    }

    #[test]
    fn rejects_invalid_origins_and_duplicate_versions() {
        let k1 = base64::engine::general_purpose::STANDARD.encode([0x11u8; 32]);
        assert!(normalize_origin("https://payments.litprotocol.com/subpath").is_err());
        assert!(normalize_origin("https://user:pass@payments.litprotocol.com").is_err());
        assert!(normalize_origin("https://payments.litprotocol.com?x=1").is_err());
        assert!(normalize_origin("ftp://payments.litprotocol.com").is_err());
        assert_eq!(
            normalize_origin("http://127.0.0.1:8080/").unwrap(),
            "http://127.0.0.1:8080"
        );

        let dup = format!("2:{k1}");
        assert!(
            PqStoreConfig::parse(PqStoreConfigInput {
                raw_key: &k1,
                active_key_version: 2,
                previous_keys_raw: Some(&dup),
                audience_raw: "https://payments.litprotocol.com",
                max_keys_per_account: 500,
                max_locked_keys_per_account: 50,
                max_body_bytes: 16_384,
                put_grant_ttl_secs: 300,
                op_grant_ttl_secs: 60,
                disable_ec_fetch: false,
            })
            .is_err()
        );
    }

    #[test]
    fn rejects_short_key_and_invalid_bounds() {
        let short = base64::engine::general_purpose::STANDARD.encode([0x11u8; 16]);
        let ok = base64::engine::general_purpose::STANDARD.encode([0x22u8; 32]);
        let make = |raw_key: &str, max_keys, max_locked, max_body, put_ttl, op_ttl| {
            PqStoreConfig::parse(PqStoreConfigInput {
                raw_key,
                active_key_version: 1,
                previous_keys_raw: None,
                audience_raw: "https://payments.litprotocol.com",
                max_keys_per_account: max_keys,
                max_locked_keys_per_account: max_locked,
                max_body_bytes: max_body,
                put_grant_ttl_secs: put_ttl,
                op_grant_ttl_secs: op_ttl,
                disable_ec_fetch: false,
            })
        };
        assert!(make(&short, 500, 50, 16_384, 300, 60).is_err());
        assert!(make(&ok, 0, 0, 16_384, 300, 60).is_err());
        assert!(make(&ok, 10, 11, 16_384, 300, 60).is_err());
        assert!(make(&ok, 500, 50, 512, 300, 60).is_err());
        assert!(make(&ok, 500, 50, 16_384, 10, 60).is_err());
        assert!(make(&ok, 500, 50, 16_384, 300, 90).is_err());
    }
}
