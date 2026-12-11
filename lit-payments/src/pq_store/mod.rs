//! Post-quantum key-envelope storage service (`/pq/v1/*`).
//!
//! Stores tiny (~260 B) TEE-wrapped PQ key seeds (`wrappedSeed`) in Postgres,
//! encrypted a second time at rest under Railway's pure-symmetric 256-bit
//! `PQ_STORE_ENCRYPTION_KEY` (zero elliptic-curve dependency).
//!
//! - The Lit Action generates a truly random X-Wing / ML-KEM seed inside the
//!   Chipotle TEE, wraps it under the Vault PKP (plus an optional independent
//!   non-EC secret), and POSTs `wrappedSeed` directly to `POST /pq/v1/keys`
//!   using a short-lived, single-use upload grant bound to its CID identity.
//!   `wrappedSeed` never touches the client's machine.
//! - On decrypt/rewrap, only an allowlisted Lit Action CID identity (proven via
//!   a fresh EIP-191 signature from `Lit.Actions.getLitActionPrivateKey()`)
//!   can call `POST /pq/v1/keys/<key_id>/fetch`, `PUT /pq/v1/keys/<key_id>`,
//!   or `POST /pq/v1/keys/<key_id>/delete`.
//! - Account owners manage key metadata, action allowlists, and hard-deletion
//!   via `GET /pq/v1/keys`, `PATCH /pq/v1/keys/<key_id>/actions`, and
//!   `DELETE /pq/v1/keys/<key_id>` using the existing Chipotle `BillingAuth` /
//!   `BillingOwnerAuth` guards.
//!
//! The feature is off unless `PQ_STORE_ENCRYPTION_KEY` is configured; every
//! `/pq/v1/*` request then fails closed with `503 Service Unavailable`.

pub mod crypto;
pub mod db;
pub mod routes;

use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use moka::sync::Cache;

/// Protocol version bound in canonical signed payloads and at-rest AAD.
pub const PROTOCOL_VERSION: u64 = 1;
/// Maximum allowed validity horizon for action-signed requests (seconds).
pub const MAX_SIG_TTL_SECONDS: i64 = 120;
/// Allowed clock skew on request timestamps (seconds).
pub const CLOCK_SKEW_SECONDS: i64 = 30;
/// Maximum number of action addresses allowlisted per key row.
pub const MAX_ALLOWED_ACTIONS_PER_KEY: usize = 16;
/// Maximum serialized length of a `public_key` field.
pub const MAX_PUBLIC_KEY_LEN: usize = 4096;

#[derive(Clone)]
pub struct PqStoreConfig {
    /// 32-byte subkey for AES-256-GCM at-rest encryption of `wrappedSeed`.
    pub envelope_key: [u8; 32],
    /// 32-byte subkey for HMAC-SHA256 signing of single-use upload grants.
    pub grant_key: [u8; 32],
    /// Per-account cap on stored key envelopes (prevents DB bloat).
    pub max_keys_per_account: i64,
    /// Maximum JSON request body size in bytes.
    pub max_body_bytes: usize,
    /// Lifetime of a minted upload grant in seconds.
    pub grant_ttl_secs: i64,
}

impl std::fmt::Debug for PqStoreConfig {
    /// Redacts key material from all logs and debug formatting.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PqStoreConfig")
            .field("max_keys_per_account", &self.max_keys_per_account)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("grant_ttl_secs", &self.grant_ttl_secs)
            .finish_non_exhaustive()
    }
}

impl PqStoreConfig {
    /// Returns `Ok(None)` when `PQ_STORE_ENCRYPTION_KEY` is unset (feature off).
    /// Fails loudly at startup if set to an invalid value.
    pub fn from_env() -> Result<Option<Self>> {
        let Some(raw_key) = env_trimmed("PQ_STORE_ENCRYPTION_KEY") else {
            return Ok(None);
        };
        let max_keys_per_account = optional_i64("PQ_STORE_MAX_KEYS_PER_ACCOUNT", 500)?;
        let max_body_bytes = optional_i64("PQ_STORE_MAX_BODY_BYTES", 16_384)?;
        let grant_ttl_secs = optional_i64("PQ_STORE_GRANT_TTL_SECONDS", 300)?;
        Self::parse(
            &raw_key,
            max_keys_per_account,
            max_body_bytes,
            grant_ttl_secs,
        )
        .map(Some)
    }

    pub fn parse(
        raw_key: &str,
        max_keys_per_account: i64,
        max_body_bytes: i64,
        grant_ttl_secs: i64,
    ) -> Result<Self> {
        let master_bytes = decode_master_key(raw_key)?;
        if max_keys_per_account <= 0 {
            bail!("PQ_STORE_MAX_KEYS_PER_ACCOUNT must be > 0; got {max_keys_per_account}");
        }
        if !(1024..=262_144).contains(&max_body_bytes) {
            bail!("PQ_STORE_MAX_BODY_BYTES must be between 1024 and 262144; got {max_body_bytes}");
        }
        if !(30..=3600).contains(&grant_ttl_secs) {
            bail!("PQ_STORE_GRANT_TTL_SECONDS must be between 30 and 3600; got {grant_ttl_secs}");
        }
        let envelope_key =
            crypto::derive_subkey(&master_bytes, b"lit-pq-store/envelope-aes256gcm/v1")?;
        let grant_key = crypto::derive_subkey(&master_bytes, b"lit-pq-store/upload-grant-hmac/v1")?;
        Ok(Self {
            envelope_key,
            grant_key,
            max_keys_per_account,
            max_body_bytes: max_body_bytes as usize,
            grant_ttl_secs,
        })
    }
}

/// Short-lived in-memory replay cache for signed action requests (`fetch`, `update`, `delete`).
/// Entries expire after `MAX_SIG_TTL_SECONDS + 2 * CLOCK_SKEW_SECONDS` (180s), matching the
/// maximum window in which a valid signature could otherwise be replayed.
#[derive(Clone)]
pub struct NonceReplayCache {
    seen: Cache<String, ()>,
}

impl Default for NonceReplayCache {
    fn default() -> Self {
        Self::new()
    }
}

impl NonceReplayCache {
    pub fn new() -> Self {
        let ttl = Duration::from_secs((MAX_SIG_TTL_SECONDS + 2 * CLOCK_SKEW_SECONDS) as u64);
        let seen = Cache::builder()
            .max_capacity(100_000)
            .time_to_live(ttl)
            .build();
        Self { seen }
    }

    /// Returns `true` if this key has NOT been seen within the replay window and records it.
    /// Returns `false` if it was already consumed (replay).
    pub fn check_and_record(&self, replay_key: String) -> bool {
        let mut inserted = false;
        self.seen.entry(replay_key).or_insert_with(|| {
            inserted = true;
        });
        inserted
    }
}

fn decode_master_key(raw: &str) -> Result<Vec<u8>> {
    let trimmed = raw.trim();
    // Accept either 64+ hex chars (with optional 0x) or standard/URL-safe base64 >= 32 bytes.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_base64_and_hex_master_keys_and_redacts_debug() {
        let b64 = base64::engine::general_purpose::STANDARD.encode([0x42u8; 32]);
        let cfg = PqStoreConfig::parse(&b64, 500, 16_384, 300).unwrap();
        assert_ne!(cfg.envelope_key, cfg.grant_key);
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("envelope_key"));
        assert!(!debug.contains("grant_key"));

        let hex_key = format!("0x{}", "ab".repeat(32));
        let cfg2 = PqStoreConfig::parse(&hex_key, 100, 4096, 60).unwrap();
        assert_eq!(cfg2.max_keys_per_account, 100);
        assert_eq!(cfg2.grant_ttl_secs, 60);
    }

    #[test]
    fn rejects_short_key_and_invalid_bounds() {
        let short = base64::engine::general_purpose::STANDARD.encode([0x11u8; 16]);
        assert!(PqStoreConfig::parse(&short, 500, 16_384, 300).is_err());

        let ok = base64::engine::general_purpose::STANDARD.encode([0x22u8; 32]);
        assert!(PqStoreConfig::parse(&ok, 0, 16_384, 300).is_err());
        assert!(PqStoreConfig::parse(&ok, 500, 512, 300).is_err());
        assert!(PqStoreConfig::parse(&ok, 500, 16_384, 10).is_err());
    }

    #[test]
    fn nonce_replay_cache_accepts_once_and_rejects_second() {
        let cache = NonceReplayCache::new();
        assert!(cache.check_and_record("fetch:abc:123".into()));
        assert!(!cache.check_and_record("fetch:abc:123".into()));
        assert!(cache.check_and_record("fetch:abc:456".into()));
    }
}
