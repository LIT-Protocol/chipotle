//! Per-client-IP and per-account token-bucket rate limiting for `/pq/v1/*`.
//!
//! Mirrors `portal::rate_limit::PreviewRateLimiter`:
//! - Per-IP guard (`PqStoreIpRateLimit`) runs before body read, ECDSA recovery,
//!   or Postgres access so unauthenticated floods cannot burn CPU/DB capacity.
//! - Per-account check (`PqStoreRateLimiter::check_account`) runs once the
//!   canonical `owner_wallet` is known (from billing auth or a verified grant).
//!
//! Configuration (env vars, all optional):
//! - `PQ_STORE_RATE_LIMIT_ENABLED`          — `false` disables both limits (default `true`)
//! - `PQ_STORE_IP_RATE_LIMIT_BURST`         — per-IP burst capacity (default 60)
//! - `PQ_STORE_IP_RATE_LIMIT_PER_MIN`       — per-IP refill/min (default 60)
//! - `PQ_STORE_ACCOUNT_RATE_LIMIT_BURST`    — per-account burst capacity (default 120)
//! - `PQ_STORE_ACCOUNT_RATE_LIMIT_PER_MIN`  — per-account refill/min (default 120)
//! - `PQ_STORE_RATE_LIMIT_IDLE_SECS`        — idle eviction TTL (default 3600)

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use moka::future::Cache;
use rocket::http::Status;
use rocket::request::{FromRequest, Outcome, Request};
use tokio::sync::Mutex;

const DEFAULT_IP_BURST: f64 = 60.0;
const DEFAULT_IP_PER_MIN: f64 = 60.0;
const DEFAULT_ACCOUNT_BURST: f64 = 120.0;
const DEFAULT_ACCOUNT_PER_MIN: f64 = 120.0;
const DEFAULT_IDLE_SECS: u64 = 3600;
const MAX_TRACKED_KEYS: u64 = 100_000;

#[derive(Debug)]
struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn full(capacity: f64, now: Instant) -> Self {
        Self {
            tokens: capacity,
            last_refill: now,
        }
    }

    fn try_consume(&mut self, capacity: f64, refill_per_sec: f64, now: Instant) -> bool {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens = (self.tokens + elapsed * refill_per_sec).min(capacity);
        self.last_refill = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Combined per-IP and per-account token-bucket rate limiter for `/pq/v1/*`.
#[derive(Clone)]
pub struct PqStoreRateLimiter {
    enabled: bool,
    ip_capacity: f64,
    ip_refill_per_sec: f64,
    account_capacity: f64,
    account_refill_per_sec: f64,
    ip_buckets: Cache<IpAddr, Arc<Mutex<TokenBucket>>>,
    no_ip_bucket: Arc<Mutex<TokenBucket>>,
    account_buckets: Cache<String, Arc<Mutex<TokenBucket>>>,
}

impl PqStoreRateLimiter {
    pub fn new() -> Self {
        let enabled = std::env::var("PQ_STORE_RATE_LIMIT_ENABLED")
            .ok()
            .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "false" | "0" | "no"))
            .unwrap_or(true);

        let ip_capacity = env_f64("PQ_STORE_IP_RATE_LIMIT_BURST", DEFAULT_IP_BURST).max(1.0);
        let ip_per_min = env_f64("PQ_STORE_IP_RATE_LIMIT_PER_MIN", DEFAULT_IP_PER_MIN).max(0.0);
        let account_capacity =
            env_f64("PQ_STORE_ACCOUNT_RATE_LIMIT_BURST", DEFAULT_ACCOUNT_BURST).max(1.0);
        let account_per_min = env_f64(
            "PQ_STORE_ACCOUNT_RATE_LIMIT_PER_MIN",
            DEFAULT_ACCOUNT_PER_MIN,
        )
        .max(0.0);
        let idle_secs = std::env::var("PQ_STORE_RATE_LIMIT_IDLE_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_IDLE_SECS);

        tracing::info!(
            enabled,
            ip_capacity,
            ip_per_min,
            account_capacity,
            account_per_min,
            idle_secs,
            "pq_store rate limiter initialized"
        );

        Self::build(
            enabled,
            ip_capacity,
            ip_per_min / 60.0,
            account_capacity,
            account_per_min / 60.0,
            idle_secs,
        )
    }

    pub fn build(
        enabled: bool,
        ip_capacity: f64,
        ip_refill_per_sec: f64,
        account_capacity: f64,
        account_refill_per_sec: f64,
        idle_secs: u64,
    ) -> Self {
        let idle_secs = idle_secs.max(1);
        let ip_buckets = Cache::builder()
            .max_capacity(MAX_TRACKED_KEYS)
            .time_to_idle(Duration::from_secs(idle_secs))
            .build();
        let account_buckets = Cache::builder()
            .max_capacity(MAX_TRACKED_KEYS)
            .time_to_idle(Duration::from_secs(idle_secs))
            .build();
        Self {
            enabled,
            ip_capacity,
            ip_refill_per_sec,
            account_capacity,
            account_refill_per_sec,
            ip_buckets,
            no_ip_bucket: Arc::new(Mutex::new(TokenBucket::full(ip_capacity, Instant::now()))),
            account_buckets,
        }
    }

    pub async fn check_ip(&self, ip: Option<IpAddr>) -> bool {
        if !self.enabled {
            return true;
        }
        let now = Instant::now();
        let bucket = match ip {
            Some(ip) => {
                let capacity = self.ip_capacity;
                self.ip_buckets
                    .get_with(ip, async move {
                        Arc::new(Mutex::new(TokenBucket::full(capacity, now)))
                    })
                    .await
            }
            None => self.no_ip_bucket.clone(),
        };
        let mut guard = bucket.lock().await;
        guard.try_consume(self.ip_capacity, self.ip_refill_per_sec, now)
    }

    pub async fn check_account(&self, owner_wallet: &str) -> bool {
        if !self.enabled {
            return true;
        }
        let now = Instant::now();
        let capacity = self.account_capacity;
        let bucket = self
            .account_buckets
            .get_with(owner_wallet.to_string(), async move {
                Arc::new(Mutex::new(TokenBucket::full(capacity, now)))
            })
            .await;
        let mut guard = bucket.lock().await;
        guard.try_consume(self.account_capacity, self.account_refill_per_sec, now)
    }
}

impl Default for PqStoreRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

fn env_f64(key: &str, default: f64) -> f64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Request guard enforcing the per-IP token bucket on every `/pq/v1/*` route.
pub struct PqStoreIpRateLimit;

#[rocket::async_trait]
impl<'r> FromRequest<'r> for PqStoreIpRateLimit {
    type Error = ();

    async fn from_request(req: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        let Some(limiter) = req.rocket().state::<PqStoreRateLimiter>() else {
            return Outcome::Success(PqStoreIpRateLimit);
        };
        if limiter.check_ip(req.client_ip()).await {
            Outcome::Success(PqStoreIpRateLimit)
        } else {
            tracing::warn!(
                client_ip = ?req.client_ip(),
                "pq_store throttled: per-IP rate limit exceeded"
            );
            Outcome::Error((Status::TooManyRequests, ()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[tokio::test]
    async fn ip_and_account_buckets_throttle_after_burst() {
        let limiter = PqStoreRateLimiter::build(true, 2.0, 0.0, 3.0, 0.0, 60);
        let ip1 = Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)));
        let ip2 = Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)));

        assert!(limiter.check_ip(ip1).await);
        assert!(limiter.check_ip(ip1).await);
        assert!(!limiter.check_ip(ip1).await);
        // Separate IP has its own bucket.
        assert!(limiter.check_ip(ip2).await);

        assert!(limiter.check_account("0xaaaa").await);
        assert!(limiter.check_account("0xaaaa").await);
        assert!(limiter.check_account("0xaaaa").await);
        assert!(!limiter.check_account("0xaaaa").await);
        assert!(limiter.check_account("0xbbbb").await);
    }
}
