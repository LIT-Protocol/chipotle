//! Cryptographic helpers for the PQ key-envelope store.
//!
//! - Domain-separated pure-symmetric subkey derivation (HMAC-SHA256)
//! - AES-256-GCM at-rest encryption of `wrappedSeed` (AAD binds `key_id` + `owner_wallet`)
//! - Stateless HMAC-SHA256 single-use upload grants (`POST /pq/v1/upload_grant` -> `POST /pq/v1/keys`)
//! - Canonical JSON serializer matching `action/pqVault.js` byte-for-byte
//! - EIP-191 signature verification for Lit Action CID-derived identity keys

use std::collections::BTreeMap;
use std::str::FromStr;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use alloy_primitives::{Address, Signature, eip191_hash_message};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::{CLOCK_SKEW_SECONDS, MAX_SIG_TTL_SECONDS};

pub const NONCE_LEN: usize = 12;

type HmacSha256 = Hmac<Sha256>;

/// Derive a 32-byte domain-separated subkey from the service's pure-symmetric master key.
pub fn derive_subkey(master_key: &[u8], domain: &[u8]) -> Result<[u8; 32]> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(master_key)
        .map_err(|e| anyhow!("invalid HMAC key: {e}"))?;
    mac.update(domain);
    let out = mac.finalize().into_bytes();
    let arr: [u8; 32] = out
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("unexpected HMAC output length"))?;
    Ok(arr)
}

/// Encrypt a serialized `wrappedSeed` JSON payload for at-rest storage in Postgres.
/// AAD binds `key_id` and `owner_wallet` so ciphertexts cannot be swapped across rows or accounts.
pub fn encrypt_envelope(
    envelope_key: &[u8; 32],
    key_id: &str,
    owner_wallet: &str,
    plaintext: &[u8],
) -> Result<(Vec<u8>, Vec<u8>)> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(envelope_key));
    let mut nonce = [0u8; NONCE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let aad = format!("lit-pq-store/at-rest/v1|{key_id}|{owner_wallet}");
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| anyhow!("pq_store envelope encryption failed"))?;
    Ok((nonce.to_vec(), ciphertext))
}

/// Decrypt a stored `wrappedSeed` JSON payload from Postgres.
pub fn decrypt_envelope(
    envelope_key: &[u8; 32],
    key_id: &str,
    owner_wallet: &str,
    nonce: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>> {
    if nonce.len() != NONCE_LEN {
        bail!("invalid envelope nonce length");
    }
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(envelope_key));
    let aad = format!("lit-pq-store/at-rest/v1|{key_id}|{owner_wallet}");
    cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| anyhow!("pq_store envelope decryption failed"))
}

/// Claims embedded inside an HMAC-signed, single-use upload grant minted by
/// `POST /pq/v1/upload_grant` and redeemed directly by the Lit Action inside the TEE.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadGrantClaims {
    pub v: u64,
    pub grant_id: String,
    pub owner_wallet: String,
    pub action_address: String,
    pub pkp_id: Option<String>,
    pub expires_at: i64,
}

/// Mint a signed upload grant token (`<base64url(json)>.<base64url(hmac_sha256)>`).
pub fn mint_upload_grant(grant_key: &[u8; 32], claims: &UploadGrantClaims) -> Result<String> {
    let payload_json = serde_json::to_vec(claims).context("serializing upload grant")?;
    let payload_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&payload_json);
    let sig = compute_grant_mac(grant_key, payload_b64.as_bytes())?;
    let sig_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig);
    Ok(format!("{payload_b64}.{sig_b64}"))
}

/// Verify an upload grant token's HMAC signature and expiry timestamp.
pub fn verify_upload_grant(
    grant_key: &[u8; 32],
    token: &str,
    now_secs: i64,
) -> Result<UploadGrantClaims> {
    let (payload_b64, sig_b64) = token
        .split_once('.')
        .ok_or_else(|| anyhow!("malformed upload grant"))?;
    if sig_b64.contains('.') {
        bail!("malformed upload grant");
    }
    let provided_sig = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| anyhow!("invalid upload grant signature encoding"))?;
    let expected_sig = compute_grant_mac(grant_key, payload_b64.as_bytes())?;
    if provided_sig.len() != expected_sig.len()
        || !bool::from(provided_sig.as_slice().ct_eq(expected_sig.as_slice()))
    {
        bail!("invalid upload grant signature");
    }
    let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| anyhow!("invalid upload grant payload encoding"))?;
    let claims: UploadGrantClaims =
        serde_json::from_slice(&payload_bytes).context("parsing upload grant claims")?;
    if claims.v != super::PROTOCOL_VERSION {
        bail!("unsupported upload grant version");
    }
    if claims.expires_at < now_secs - CLOCK_SKEW_SECONDS {
        bail!("upload grant expired");
    }
    Ok(claims)
}

fn compute_grant_mac(grant_key: &[u8; 32], payload_b64: &[u8]) -> Result<[u8; 32]> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(grant_key)
        .map_err(|e| anyhow!("invalid grant HMAC key: {e}"))?;
    mac.update(b"lit-pq-store/grant-v1:");
    mac.update(payload_b64);
    let out = mac.finalize().into_bytes();
    out.as_slice()
        .try_into()
        .map_err(|_| anyhow!("unexpected grant MAC length"))
}

/// Generate `n` cryptographically random bytes as lowercase hex.
pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

/// Lowercase hex SHA-256 of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Restricted canonical JSON matching `action/pqVault.js::canonical()` byte-for-byte:
/// - Object keys sorted by ASCII/Unicode code point
/// - Safe integers only (rejects floats)
/// - No whitespace
pub fn canonical_json(value: &Value) -> Result<String> {
    let mut out = String::new();
    write_canonical(value, &mut out)?;
    Ok(out)
}

fn write_canonical(value: &Value, out: &mut String) -> Result<()> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i.unsigned_abs() > 9_007_199_254_740_991 {
                    bail!("integer outside JS safe integer range");
                }
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                if u > 9_007_199_254_740_991 {
                    bail!("integer outside JS safe integer range");
                }
                out.push_str(&u.to_string());
            } else {
                bail!("non-integer numbers are not allowed in canonical JSON");
            }
        }
        Value::String(s) => {
            let escaped = serde_json::to_string(s).context("encoding canonical JSON string")?;
            out.push_str(&escaped);
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&str, &Value> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            out.push('{');
            for (i, (k, v)) in sorted.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let escaped_key =
                    serde_json::to_string(k).context("encoding canonical JSON key")?;
                out.push_str(&escaped_key);
                out.push(':');
                write_canonical(v, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Validate a request `expires_at` timestamp against `now_secs`.
pub fn check_expiry_window(expires_at: i64, now_secs: i64) -> bool {
    if expires_at <= now_secs - CLOCK_SKEW_SECONDS {
        return false;
    }
    if expires_at > now_secs + MAX_SIG_TTL_SECONDS + CLOCK_SKEW_SECONDS {
        return false;
    }
    true
}

/// Recover the Ethereum signer address from an EIP-191 personal_sign signature
/// (`ethers.Wallet.signMessage(message)`).
pub fn recover_eip191_signer(message: &str, signature_hex: &str) -> Result<Address> {
    let sig = Signature::from_str(signature_hex.trim())
        .map_err(|_| anyhow!("invalid EIP-191 signature format"))?;
    let digest = eip191_hash_message(message.as_bytes());
    sig.recover_address_from_prehash(&digest)
        .map_err(|_| anyhow!("failed to recover EIP-191 signer"))
}

/// Normalize a 0x EVM address to canonical lowercase `0x...` hex.
pub fn normalize_address(raw: &str) -> Result<String> {
    let addr = Address::from_str(raw.trim()).map_err(|_| anyhow!("invalid EVM address"))?;
    Ok(format!("{addr:#x}"))
}

/// True when `s` is exactly `len_bytes` lowercase hex characters (no `0x` prefix).
pub fn is_lower_hex(s: &str, len_bytes: usize) -> bool {
    s.len() == len_bytes * 2
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::signers::SignerSync;
    use alloy::signers::local::PrivateKeySigner;
    use serde_json::json;

    #[test]
    fn envelope_roundtrip_and_aad_binding() {
        let key = derive_subkey(&[0x33u8; 32], b"test-env").unwrap();
        let pt = br#"{"v":1,"mode":"pkp-only"}"#;
        let (nonce, ct) = encrypt_envelope(&key, "aabbcc", "0x1111", pt).unwrap();
        let dec = decrypt_envelope(&key, "aabbcc", "0x1111", &nonce, &ct).unwrap();
        assert_eq!(dec, pt);

        // Wrong key_id or owner_wallet AAD must fail.
        assert!(decrypt_envelope(&key, "other", "0x1111", &nonce, &ct).is_err());
        assert!(decrypt_envelope(&key, "aabbcc", "0x2222", &nonce, &ct).is_err());

        // Tampered ciphertext must fail.
        let mut tampered = ct.clone();
        tampered[0] ^= 0x01;
        assert!(decrypt_envelope(&key, "aabbcc", "0x1111", &nonce, &tampered).is_err());
    }

    #[test]
    fn upload_grant_mint_verify_expiry_and_tamper() {
        let key = derive_subkey(&[0x55u8; 32], b"test-grant").unwrap();
        let claims = UploadGrantClaims {
            v: 1,
            grant_id: "00112233445566778899aabbccddeeff".into(),
            owner_wallet: "0x1111111111111111111111111111111111111111".into(),
            action_address: "0x2222222222222222222222222222222222222222".into(),
            pkp_id: Some("0x3333333333333333333333333333333333333333".into()),
            expires_at: 1_700_000_300,
        };
        let token = mint_upload_grant(&key, &claims).unwrap();
        let verified = verify_upload_grant(&key, &token, 1_700_000_000).unwrap();
        assert_eq!(verified, claims);

        // Expired token fails.
        assert!(verify_upload_grant(&key, &token, 1_700_000_400).is_err());

        // Wrong key fails.
        let other = derive_subkey(&[0x66u8; 32], b"test-grant").unwrap();
        assert!(verify_upload_grant(&other, &token, 1_700_000_000).is_err());

        // Tampered payload fails.
        let mut bytes = token.into_bytes();
        bytes[0] = if bytes[0] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(bytes).unwrap();
        assert!(verify_upload_grant(&key, &tampered, 1_700_000_000).is_err());
    }

    #[test]
    fn canonical_json_sorts_keys_and_rejects_floats() {
        let v = json!({ "z": 1, "a": { "d": true, "b": null }, "m": [2, "x"] });
        assert_eq!(
            canonical_json(&v).unwrap(),
            r#"{"a":{"b":null,"d":true},"m":[2,"x"],"z":1}"#
        );
        assert!(canonical_json(&json!({ "f": 1.5 })).is_err());
    }

    #[test]
    fn eip191_recovers_action_signer() {
        let signer = PrivateKeySigner::random();
        let msg = canonical_json(&json!({
            "v": 1,
            "domain": "lit-pq-store/fetch/v1",
            "keyId": "00112233445566778899aabbccddeeff",
            "nonce": "ffeeddccbbaa99887766554433221100",
            "expiresAt": 1_700_000_100
        }))
        .unwrap();
        let sig = signer.sign_message_sync(msg.as_bytes()).unwrap();
        let sig_hex = format!("0x{}", hex::encode(sig.as_bytes()));
        let recovered = recover_eip191_signer(&msg, &sig_hex).unwrap();
        assert_eq!(recovered, signer.address());
    }
}
