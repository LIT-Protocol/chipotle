use anyhow::{bail, Context, Result};

#[derive(Clone)]
pub struct Config {
    pub database_url: String,
    /// Trusted ingress peers (exact addresses or CIDR blocks); never inferred
    /// from request headers.
    pub trusted_proxy_ips: Vec<TrustedProxy>,
    /// Scales every per-peer rate limit. While no trusted proxy is configured,
    /// "the peer" is the ingress proxy and every client behind it shares one
    /// bucket, so the operator sizes those buckets for the whole service here.
    pub peer_limit_multiplier: i64,
    pub public_base_url: String,
    pub lit_api_url: String,
    pub lit_execution_key: String,
    pub chipotle_master_key: String,
    pub usage_key_encryption_key: [u8; 32],
    pub stripe_secret_key: String,
    pub stripe_webhook_secret: String,
    pub stripe_price_id: String,
    pub stripe_portal_configuration: String,
    pub stripe_api_url: String,
    pub contact_email: String,
    pub network: String,
    pub google_client_id: Option<String>,
    pub daily_execution_limit: i64,
    pub hourly_ip_execution_limit: i64,
    pub daily_vault_execution_limit: i64,
    pub secure_cookies: bool,
    pub web_dir: String,
}
impl Config {
    pub fn from_env() -> Result<Self> {
        let public_base_url = required("PUBLIC_BASE_URL")?;
        validate_origin(&public_base_url)?;
        let lit_api_url = optional("LIT_API_URL")
            .unwrap_or_else(|| "https://api.chipotle.litprotocol.com".into());
        validate_origin(&lit_api_url)?;
        let secure_cookies = public_base_url.starts_with("https://");
        let encryption_key = hex::decode(required("USAGE_KEY_ENCRYPTION_KEY")?)?;
        let usage_key_encryption_key: [u8; 32] = encryption_key
            .try_into()
            .map_err(|_| anyhow::anyhow!("USAGE_KEY_ENCRYPTION_KEY must be 32 bytes of hex"))?;
        let stripe_api_url =
            optional("KEYCHAIN_STRIPE_API_URL").unwrap_or_else(|| "https://api.stripe.com".into());
        if stripe_api_url != "https://api.stripe.com" {
            validate_origin(&stripe_api_url)?;
            if secure_cookies || !stripe_api_url.starts_with("http://") {
                bail!("Stripe API override is only allowed for loopback development");
            }
        }
        Ok(Self {
            database_url: required("DATABASE_URL")?,
            trusted_proxy_ips: optional("TRUSTED_PROXY_IPS")
                .unwrap_or_default()
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().parse())
                .collect::<Result<Vec<_>>>()?,
            peer_limit_multiplier: positive("PEER_LIMIT_MULTIPLIER", 1)?,
            public_base_url,
            lit_api_url,
            lit_execution_key: required("LIT_EXECUTION_KEY")?,
            chipotle_master_key: required("CHIPOTLE_MASTER_API_KEY")?,
            usage_key_encryption_key,
            stripe_secret_key: required("STRIPE_SECRET_KEY")?,
            stripe_webhook_secret: required("STRIPE_WEBHOOK_SECRET")?,
            stripe_price_id: required("STRIPE_PRICE_ID")?,
            stripe_portal_configuration: required("STRIPE_PORTAL_CONFIGURATION_ID")?,
            stripe_api_url,
            contact_email: optional("CONTACT_EMAIL")
                .unwrap_or_else(|| "support@litprotocol.com".into()),
            network: optional("LIT_NETWORK").unwrap_or_else(|| "chipotle-v1".into()),
            google_client_id: optional("GOOGLE_CLIENT_ID"),
            daily_execution_limit: positive("DAILY_EXECUTION_LIMIT", 10000)?,
            hourly_ip_execution_limit: positive("HOURLY_IP_EXECUTION_LIMIT", 200)?,
            daily_vault_execution_limit: positive("DAILY_VAULT_EXECUTION_LIMIT", 1000)?,
            secure_cookies,
            web_dir: optional("WEB_DIR").unwrap_or_else(|| "web/dist".into()),
        })
    }
}
impl Config {
    /// A per-peer limit scaled by `PEER_LIMIT_MULTIPLIER`.
    pub fn peer_limit(&self, base: i64) -> i64 {
        base.saturating_mul(self.peer_limit_multiplier)
    }
    pub fn trusts_proxy(&self, peer: std::net::IpAddr) -> bool {
        self.trusted_proxy_ips.iter().any(|p| p.contains(peer))
    }
}
/// One `TRUSTED_PROXY_IPS` entry: `203.0.113.7` or `100.64.0.0/10`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrustedProxy {
    network: std::net::IpAddr,
    prefix: u8,
}
impl TrustedProxy {
    pub fn contains(&self, peer: std::net::IpAddr) -> bool {
        use std::net::IpAddr::{V4, V6};
        // An IPv4 peer reported as an IPv4-mapped IPv6 address is the same host.
        let peer = match peer {
            V6(v6) => v6.to_ipv4_mapped().map(V4).unwrap_or(peer),
            v4 => v4,
        };
        let masked = |bits: u128, width: u32| match width - u32::from(self.prefix) {
            shift if shift >= 128 => 0,
            shift => bits >> shift,
        };
        match (self.network, peer) {
            (V4(net), V4(ip)) => {
                masked(u32::from(net).into(), 32) == masked(u32::from(ip).into(), 32)
            }
            (V6(net), V6(ip)) => masked(u128::from(net), 128) == masked(u128::from(ip), 128),
            _ => false,
        }
    }
}
impl std::str::FromStr for TrustedProxy {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        let (address, prefix) = match value.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (value, None),
        };
        let network: std::net::IpAddr = address
            .parse()
            .context("invalid TRUSTED_PROXY_IPS address")?;
        let width = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(prefix) => prefix
                .parse::<u8>()
                .ok()
                .filter(|p| *p <= width)
                .context("invalid TRUSTED_PROXY_IPS prefix length")?,
            None => width,
        };
        // A block wider than /8 (or /32 for IPv6) is almost certainly a typo that
        // would let most of the internet set its own client address.
        if prefix < if network.is_ipv4() { 8 } else { 32 } {
            bail!("TRUSTED_PROXY_IPS block is too wide");
        }
        Ok(Self { network, prefix })
    }
}
fn required(key: &str) -> Result<String> {
    optional(key).with_context(|| format!("missing {key}"))
}
fn optional(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.trim().is_empty())
}
fn positive(key: &str, default: i64) -> Result<i64> {
    let value = optional(key)
        .map(|s| s.parse::<i64>())
        .transpose()?
        .unwrap_or(default);
    if !(1..=1_000_000).contains(&value) {
        bail!("{key} must be 1..1000000");
    }
    Ok(value)
}
pub fn validate_origin(value: &str) -> Result<()> {
    let url = reqwest::Url::parse(value)?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if value.len() > 256
        || url.origin().ascii_serialization() != value
        || !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
    {
        bail!("expected HTTPS origin (HTTP is allowed only on loopback)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::TrustedProxy;
    #[test]
    fn trusted_proxies_match_exact_addresses_and_blocks() {
        let exact: TrustedProxy = "100.64.0.9".parse().unwrap();
        assert!(exact.contains("100.64.0.9".parse().unwrap()));
        assert!(exact.contains("::ffff:100.64.0.9".parse().unwrap()));
        assert!(!exact.contains("100.64.0.10".parse().unwrap()));
        let block: TrustedProxy = "100.64.0.0/10".parse().unwrap();
        assert!(block.contains("100.64.0.13".parse().unwrap()));
        assert!(block.contains("100.127.255.255".parse().unwrap()));
        assert!(!block.contains("100.128.0.0".parse().unwrap()));
        assert!(!block.contains("fd00::1".parse().unwrap()));
        let v6: TrustedProxy = "fd12:3456::/32".parse().unwrap();
        assert!(v6.contains("fd12:3456:1::9".parse().unwrap()));
        assert!(!v6.contains("fd12:3457::1".parse().unwrap()));
        for bad in [
            "0.0.0.0/0",
            "10.0.0.0/7",
            "10.0.0.0/33",
            "::/0",
            "x",
            "10.0.0.1/",
        ] {
            assert!(bad.parse::<TrustedProxy>().is_err(), "{bad}");
        }
    }
}
