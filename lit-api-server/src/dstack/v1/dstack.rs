//! Dstack attestation: fetch TDX quotes from the dstack agent.
//!
//! ## Simulator vs real TDX
//!
//! The dstack simulator does **not** return a real Intel TDX DCAP quote. It uses a
//! pre-built attestation bundle and a different format (e.g. hex encoding, non-standard
//! layout). Real TDX hardware returns a proper DCAP quote that parses with dcap-qvl
//! and tdx-quote.
//!
//! Because of this, the tests and quote parsing logic **switch by features**:
//! - **Production** (`--features production`): only accept real TDX quotes (base64,
//!   parseable by dcap-qvl/tdx-quote, zero report_data when None).
//! - **Dev** (`--features dstack`): accept simulator-style quotes (hex decode, pattern-scan fallback,
//!   relaxed report_data checks).

use dstack_sdk::dstack_client;
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
use zeroize::{Zeroize, Zeroizing};
const DSTACK_SOCKET_DEFAULT: &str = "/var/run/dstack.sock";

/// Returns the resolved socket path.
///
/// - **Production** (`--features production`): always
///   `/var/run/dstack.sock` (env override disabled).
/// - **Dev** (`--features dstack`): uses `DSTACK_SOCKET` env var if set, otherwise
///   defaults to `/var/run/dstack.sock`.
pub(super) fn resolve_socket_path() -> String {
    #[cfg(feature = "production")]
    {
        DSTACK_SOCKET_DEFAULT.to_string()
    }
    #[cfg(not(feature = "production"))]
    {
        std::env::var("DSTACK_SOCKET").unwrap_or_else(|_| DSTACK_SOCKET_DEFAULT.to_string())
    }
}

/// Get the socket path from the environment or default to `/var/run/dstack.sock`.
fn get_socket_path() -> Result<String, String> {
    let socket_path = resolve_socket_path();
    if !Path::new(&socket_path).exists() {
        let hint = if socket_path == DSTACK_SOCKET_DEFAULT {
            " — not running inside a dstack-enabled TEE; is the simulator running?"
        } else {
            " — simulator socket not found; is the simulator running?"
        };
        return Err(format!("dstack socket not found at {socket_path}{hint}"));
    }

    Ok(socket_path)
}

/// Check if the dstack socket is available (exists and is a Unix socket).
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn socket_available(path: &str) -> bool {
    Path::new(path)
        .metadata()
        .map(|m| m.file_type().is_socket())
        .unwrap_or(false)
}

/// Fetch a TDX quote from the dstack agent.
///
/// Connects via the dstack Unix socket. The path is taken from `DSTACK_SOCKET`
/// (default: `/var/run/dstack.sock`).
///
/// `report_data` is optional hex-encoded data to include in the quote.
/// When `None`, an empty `"0x"` value is sent.
///
/// Returns an error string if the endpoint is unavailable (e.g. not running
/// inside a dstack-enabled TEE and no simulator running).
pub async fn get_quote(
    report_data: Option<&str>,
) -> Result<dstack_client::GetQuoteResponse, String> {
    let socket_path = get_socket_path()?;
    let endpoint = Some(socket_path.as_str());
    let client = dstack_client::DstackClient::new(endpoint);
    // The dstack SDK takes raw bytes and hex-encodes them internally before sending
    // to the dstack socket. Callers pass a hex string (e.g. "0xdeadbeef"), so
    // decode it to actual bytes first. None/empty means all-zero report_data.
    let report_data_bytes: Vec<u8> = match report_data {
        None | Some("0x") | Some("") => vec![0u8; 64],
        Some(s) => {
            let hex_str = s.strip_prefix("0x").unwrap_or(s);
            hex::decode(hex_str).map_err(|e| format!("invalid hex in report_data '{s}': {e}"))?
        }
    };
    let quote = client
        .get_quote(report_data_bytes)
        .await
        .map_err(|e| format!("failed to get quote: {e}"))?;
    Ok(quote)
}

/// Preserve platform-specific Info fields, including null TDX measurements on AMD.
/// The SDK's typed InfoResponse still requires TDX measurement strings.
pub async fn get_info_document() -> Result<serde_json::Value, String> {
    info_document_at(&get_socket_path()?).await
}

async fn info_document_at(socket_path: &str) -> Result<serde_json::Value, String> {
    let client = reqwest::Client::builder()
        .unix_socket(socket_path.to_owned())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("failed to create info client: {e}"))?;
    let mut document: serde_json::Value = client
        .post("http://localhost/Info")
        .json(&serde_json::json!({}))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| format!("failed to get info: {e}"))?
        .json()
        .await
        .map_err(|e| format!("invalid info response: {e}"))?;
    if let Some(tcb) = document.get("tcb_info").and_then(serde_json::Value::as_str) {
        document["tcb_info"] =
            serde_json::from_str(tcb).map_err(|e| format!("invalid TCB info: {e}"))?;
    }
    Ok(document)
}

/// A secret from the dstack agent's v1 `GetSecret`, and the key epochs the
/// agent derived it under.
pub struct DstackSecret {
    pub secret: Zeroizing<Vec<u8>>,
    pub root_epoch: u32,
    pub app_epoch: u32,
}

/// Why `GetSecret` gave no secret.
///
/// The reasons are returned to the action, so they name no path, address or
/// transport detail of this server: those go to the log.
#[derive(Debug)]
pub enum GetSecretError {
    /// This deployment cannot serve secrets at all: there is no dstack agent,
    /// the agent predates `GetSecret`, or its current key root is not key
    /// format v2. Retrying cannot help.
    Unavailable(String),
    /// The key epochs the caller named serve no secrets, whatever the current
    /// ones do. Retrying with the same epochs cannot help.
    UnavailableAtEpoch(String),
    /// Anything else: a refused epoch, a transport error, a malformed answer.
    Failed(String),
}

impl std::fmt::Display for GetSecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(reason) | Self::UnavailableAtEpoch(reason) | Self::Failed(reason) => {
                f.write_str(reason)
            }
        }
    }
}

/// Derive a symmetric secret with the dstack agent's v1 `GetSecret`.
///
/// The agent serves it only from an app key seed, which a KMS root of key
/// format v2 provides, and answers 501 otherwise. That is what keeps a secret
/// from being derived under a key whose public key is published, so this
/// function must never fall back to `GetKey`.
///
/// Called over the socket directly, as `get_info_document` is: the pinned
/// `dstack-sdk` predates the v1 guest API.
pub async fn get_secret(
    domain: &str,
    length: u32,
    root_epoch: Option<u32>,
    app_epoch: Option<u32>,
) -> Result<DstackSecret, GetSecretError> {
    // Without a socket there is no agent to ask, now or on a retry. The
    // lookup error names the socket path, which the action has no use for.
    let socket_path = get_socket_path().map_err(|e| {
        tracing::warn!(error = %e, "GetSecret: no dstack socket");
        GetSecretError::Unavailable("this server has no dstack agent".to_string())
    })?;
    secret_at(&socket_path, domain, length, root_epoch, app_epoch).await
}

pub(super) async fn secret_at(
    socket_path: &str,
    domain: &str,
    length: u32,
    root_epoch: Option<u32>,
    app_epoch: Option<u32>,
) -> Result<DstackSecret, GetSecretError> {
    #[derive(serde::Deserialize)]
    struct Response {
        secret: String,
        root_epoch: Option<u32>,
        app_epoch: Option<u32>,
    }
    let failed = |reason: String| GetSecretError::Failed(reason);

    // A transport error names the socket and the URL. It is logged here and
    // the action is told only that the agent did not answer.
    let unanswered = |e: reqwest::Error| {
        tracing::warn!(error = %e, "GetSecret: the dstack agent did not answer");
        failed("the dstack agent did not answer".to_string())
    };

    let client = reqwest::Client::builder()
        .unix_socket(socket_path.to_owned())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(unanswered)?;
    let mut request = serde_json::json!({ "domain": domain, "length": length });
    if let Some(epoch) = root_epoch {
        request["root_epoch"] = epoch.into();
    }
    if let Some(epoch) = app_epoch {
        request["app_epoch"] = epoch.into();
    }
    let response = client
        .post("http://localhost/v1/GetSecret")
        .json(&request)
        .send()
        .await
        .map_err(unanswered)?;

    let status = response.status().as_u16();
    if !response.status().is_success() {
        // The agent's error text names lengths, epochs and key formats, never
        // key material.
        let body = response.text().await.unwrap_or_default();
        let reason = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|json| json.get("error")?.as_str().map(str::to_owned))
            .unwrap_or_else(|| "no reason given".to_string());
        return Err(match status {
            // 501: the key root has no app key seed. When the caller named an
            // epoch, that says nothing about the current one: an epoch from
            // before the move to key format v2 is refused the same way.
            501 if root_epoch.is_some() || app_epoch.is_some() => {
                GetSecretError::UnavailableAtEpoch(reason)
            }
            501 => GetSecretError::Unavailable(reason),
            // 404: no `/v1` mount or no such method, so the agent is older
            // than `GetSecret`.
            404 => {
                GetSecretError::Unavailable("the dstack agent does not serve GetSecret".to_string())
            }
            _ => failed(format!(
                "dstack refused the secret (HTTP {status}): {reason}"
            )),
        });
    }

    let mut response: Response = response.json().await.map_err(|e| {
        tracing::warn!(error = %e, "GetSecret: malformed answer");
        failed("the dstack agent sent a malformed secret response".to_string())
    })?;
    // Best effort: the HTTP client's own copy of the body is out of reach.
    let secret = hex::decode(&response.secret).map(Zeroizing::new);
    response.secret.zeroize();
    let secret = secret.map_err(|_| failed("secret response is not hex".to_string()))?;

    // Both epochs are mandatory, whether or not one was requested. dstack
    // documents that `GetSecret` always names them, zero included, and a
    // secret whose epochs are unknown cannot be found again after a key
    // rotation. Requiring them in every case also keeps one rule: an absent
    // epoch is never read as 0.
    let (Some(reported_root), Some(reported_app)) = (response.root_epoch, response.app_epoch)
    else {
        return Err(failed("secret response names no key epochs".to_string()));
    };
    // An agent that ignored a selector would hand back the current epochs'
    // secret under the name of the requested ones.
    if root_epoch.is_some_and(|epoch| epoch != reported_root)
        || app_epoch.is_some_and(|epoch| epoch != reported_app)
    {
        return Err(failed(
            "dstack derived the secret under other epochs than requested".to_string(),
        ));
    }
    if secret.len() != length as usize {
        return Err(failed("secret response has the wrong length".to_string()));
    }
    Ok(DstackSecret {
        secret,
        root_epoch: reported_root,
        app_epoch: reported_app,
    })
}

/// Fetch worker info from the dstack agent.
///
/// Connects via the dstack Unix socket. Returns app_id, instance_id, tcb_info,
/// compose_hash, etc. per [dstack HTTP API](https://github.com/Dstack-TEE/dstack/blob/master/sdk/curl/api.md).
/// Verifiers use `tcb_info.app_compose` and `compose_hash` for compose-hash verification.
#[cfg(test)]
pub async fn get_info() -> Result<dstack_client::InfoResponse, String> {
    let socket_path = get_socket_path()?;
    let endpoint = Some(socket_path.as_str());
    let client = dstack_client::DstackClient::new(endpoint);
    let info = client
        .info()
        .await
        .map_err(|e| format!("failed to get info: {e}"))?;
    Ok(info)
}

pub async fn get_key(path: &str, purpose: &str) -> Result<dstack_client::GetKeyResponse, String> {
    let socket_path = get_socket_path()?;
    let endpoint = Some(socket_path.as_str());
    let client = dstack_client::DstackClient::new(endpoint);
    let path = Some(path.to_string());
    let purpose = Some(purpose.to_string());
    let key_provider_info = client
        .get_key(path, purpose)
        .await
        .map_err(|e| format!("failed to get key provider info: {e}"))?;
    Ok(key_provider_info)
}

/// Decode quote string to bytes.
///
/// - **Production**: base64 only. Real TDX/gateway uses base64 for binary-in-text transport
///   (see [Intel TDX DCAP Quoting Library API](https://download.01.org/intel-sgx/latest/dcap-latest/linux/docs/Intel_TDX_DCAP_Quoting_Library_API.pdf) Appendix 3; quote is raw binary; base64 is standard for JSON/HTTP).
/// - **Dev/release**: try hex first (simulator returns hex), then base64.
///   TODO: VERIFY THIS IS CORRECT and production doesnt also return hex
#[cfg(test)]
fn decode_quote(quote_str: &str) -> Vec<u8> {
    let s = quote_str.trim();
    #[cfg(not(feature = "production"))]
    {
        let hex_str = s.strip_prefix("0x").unwrap_or(s);
        if hex_str.len() > 200
            && hex_str.chars().all(|c| c.is_ascii_hexdigit())
            && let Ok(decoded) = hex::decode(hex_str)
        {
            return decoded;
        }
    }
    base64_light::base64_decode(s)
}

/// Extract report_data (64 bytes) from a TDX quote.
///
/// - **Production**: only tdx-quote and dcap-qvl (real TDX quotes parse correctly).
/// - **Dev/release**: also scan for 64-byte window matching expected pattern (simulator fallback).
#[cfg(test)]
fn extract_report_data(quote_bytes: &[u8], _expected_prefix: Option<&[u8]>) -> Option<[u8; 64]> {
    match tdx_quote::Quote::from_bytes(quote_bytes) {
        Ok(parsed) => return Some(parsed.report_input_data()),
        Err(e) => eprintln!("warn: tdx_quote::Quote::from_bytes failed: {e}"),
    }
    match dcap_qvl::quote::Quote::parse(quote_bytes) {
        Ok(parsed) => {
            return Some(match &parsed.report {
                dcap_qvl::quote::Report::TD10(r) => r.report_data,
                dcap_qvl::quote::Report::TD15(r) => r.base.report_data,
                dcap_qvl::quote::Report::SgxEnclave(_) => return None,
            });
        }
        Err(e) => eprintln!("warn: dcap_qvl::quote::Quote::parse failed: {e}"),
    }
    // If neither parser succeeded, print a hex dump for inspection (help debug invalid TDX).
    eprintln!(
        "warn: quote is not valid TDX; raw quote (hex): {}",
        hex::encode(quote_bytes)
    );

    #[cfg(not(feature = "production"))]
    {
        for i in 0..quote_bytes.len().saturating_sub(64) {
            let window = &quote_bytes[i..i + 64];
            let matches = match _expected_prefix {
                None => window.iter().all(|&b| b == 0),
                Some(prefix) => window.starts_with(prefix),
            };
            if matches {
                let mut out = [0u8; 64];
                out.copy_from_slice(window);
                return Some(out);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn deserialize_response() {
        let json = r#"{
            "quote": "base64encodedquote==",
            "event_log": "some event log",
            "vm_config": "some vm config"
        }"#;
        let resp: dstack_client::GetQuoteResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.quote, "base64encodedquote==");
        assert_eq!(resp.event_log, "some event log");
        assert_eq!(resp.vm_config, "some vm config");
    }

    /// Exercises `get_quote` when a dstack Unix socket is present (TEE or simulator).
    /// No-ops when absent so `cargo test --all-features` passes on typical CI; the
    /// phala-simulator workflow runs these against a real simulator socket.
    #[tokio::test]
    async fn test_get_quote_succeeds_when_socket_available() {
        let path = resolve_socket_path();
        if !socket_available(&path) {
            return;
        }
        let _ = get_quote(None).await.expect("get_quote() failed");
    }

    /// Validates quote shape when the socket is available; otherwise skips (see
    /// `test_get_quote_succeeds_when_socket_available`).
    #[tokio::test]
    async fn fails_when_quote_invalid() {
        let path = resolve_socket_path();
        if !socket_available(&path) {
            return;
        }
        let resp = get_quote(None).await.expect("get_quote() failed");
        assert!(!resp.quote.is_empty(), "quote must not be empty");
        assert!(!resp.event_log.is_empty(), "event_log must not be empty");
        assert!(!resp.vm_config.is_empty(), "vm_config must not be empty");

        let quote_bytes = decode_quote(&resp.quote);
        assert!(
            quote_bytes.len() > 100,
            "quote must be substantial (>100 bytes)"
        );

        #[cfg(feature = "production")]
        {
            let report_data_none = extract_report_data(&quote_bytes, None).expect(
                "quote from get_quote(None) must parse as valid TDX quote (tdx-quote or dcap-qvl)",
            );
            assert!(
                report_data_none.iter().all(|&b| b == 0),
                "report_data must be all zeros when None; got {:02x?}",
                &report_data_none[..8]
            );
        }

        // Validate report_data round-trip: parse quote and verify report_data is embedded
        let resp = get_quote(Some("0xdeadbeef"))
            .await
            .expect("get_quote() with report_data failed");

        assert!(
            !resp.quote.is_empty(),
            "quote with report_data must not be empty"
        );

        let quote_bytes = decode_quote(&resp.quote);
        let expected: [u8; 4] = [0xde, 0xad, 0xbe, 0xef];
        let report_data = extract_report_data(&quote_bytes, Some(&expected))
            .expect("quote must contain 0xdeadbeef in report_data");
        assert!(
            report_data.starts_with(&expected),
            "report_data must contain embedded 0xdeadbeef; got {:02x?}",
            &report_data[..8]
        );
    }
}

#[cfg(test)]
mod info_rpc_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_SOCKET: AtomicUsize = AtomicUsize::new(0);

    fn agent(response: serde_json::Value) -> (String, std::thread::JoinHandle<String>) {
        let path = format!(
            "/tmp/chipotle-rpc-{}-{}.sock",
            std::process::id(),
            NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
        );
        let listener = UnixListener::bind(&path).expect("test socket");
        let cleanup = path.clone();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("client connected");
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            loop {
                let n = stream.read(&mut buffer).expect("request bytes");
                assert!(n > 0, "incomplete request");
                request.extend_from_slice(&buffer[..n]);
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..end]).to_lowercase();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            let body = response.to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
            std::fs::remove_file(cleanup).unwrap();
            String::from_utf8(request).unwrap()
        });
        (path, worker)
    }

    #[tokio::test]
    async fn info_preserves_null_tdx_fields_and_unknown_platform_fields() {
        let (socket, worker) = agent(serde_json::json!({
            "app_id": "abc", "tcb_info": "{\"mrtd\":null,\"platform\":\"sev-snp\"}"
        }));
        let info = info_document_at(&socket).await.unwrap();
        assert_eq!(info["app_id"], "abc");
        assert!(info["tcb_info"]["mrtd"].is_null());
        assert_eq!(info["tcb_info"]["platform"], "sev-snp");
        assert!(worker.join().unwrap().starts_with("POST /Info "));
    }

    #[tokio::test]
    async fn info_rejects_invalid_nested_json() {
        let (socket, worker) = agent(serde_json::json!({"tcb_info": "not json"}));
        assert!(
            info_document_at(&socket)
                .await
                .unwrap_err()
                .contains("invalid TCB info")
        );
        worker.join().unwrap();
    }
}

#[cfg(test)]
mod secret_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A fake dstack agent: answers every request on a Unix socket with
    /// `status` and `body`, and hands back the request line and JSON body it
    /// received. No TEE or simulator is involved.
    fn serve(
        status: &'static str,
        body: String,
    ) -> (
        SocketFile,
        String,
        tokio::sync::mpsc::UnboundedReceiver<(String, serde_json::Value)>,
    ) {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let socket = std::env::temp_dir().join(format!(
            "lit-dstack-secret-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (seen_tx, seen_rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (mut request, mut chunk) = (Vec::new(), [0u8; 4096]);
                let (body_start, body_len) = loop {
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "connection closed before its headers");
                    request.extend_from_slice(&chunk[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]).to_lowercase();
                        let len = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .map(|len| len.trim().parse::<usize>().unwrap())
                            .unwrap_or(0);
                        break (end + 4, len);
                    }
                };
                while request.len() < body_start + body_len {
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "connection closed before its body");
                    request.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&request[..body_start]);
                let line = head.lines().next().unwrap_or_default().to_string();
                let json = serde_json::from_slice(&request[body_start..body_start + body_len])
                    .unwrap_or(serde_json::Value::Null);
                let _ = seen_tx.send((line, json));
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let path = socket.to_string_lossy().into_owned();
        (SocketFile(socket), path, seen_rx)
    }

    /// Removes the fake agent's socket file when the test ends.
    struct SocketFile(std::path::PathBuf);

    impl Drop for SocketFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn secret_json(root_epoch: u32, app_epoch: u32) -> String {
        format!(
            r#"{{"secret":"{}","root_epoch":{root_epoch},"app_epoch":{app_epoch}}}"#,
            "ab".repeat(32)
        )
    }

    #[tokio::test]
    async fn get_secret_calls_the_v1_method_and_returns_the_epochs() {
        let (_socket_file, socket, mut seen) = serve("200 OK", secret_json(3, 1));
        let secret = secret_at(&socket, "lit/deriveSecret/v1", 32, Some(3), None)
            .await
            .unwrap();
        assert_eq!(*secret.secret, vec![0xab; 32]);
        assert_eq!((secret.root_epoch, secret.app_epoch), (3, 1));

        let (line, body) = seen.recv().await.unwrap();
        assert!(
            line.starts_with("POST ") && line.contains("/v1/GetSecret "),
            "{line}"
        );
        // An unset selector is left out, so the agent uses its current epoch.
        assert_eq!(
            body,
            serde_json::json!({"domain": "lit/deriveSecret/v1", "length": 32, "root_epoch": 3})
        );
    }

    /// 501 is the agent saying its key root has no app key seed. That must
    /// surface as "unavailable", and nothing may be derived another way.
    #[tokio::test]
    async fn a_key_root_without_a_seed_is_unavailable() {
        let (_socket_file, socket, _seen) = serve(
            "501 Not Implemented",
            r#"{"error":"secrets need an app key seed, which only a KMS root epoch of key format v2 provides"}"#.to_string(),
        );
        let err = secret_at(&socket, "d", 32, None, None).await.err().unwrap();
        assert!(matches!(&err, GetSecretError::Unavailable(r) if r.contains("key format v2")));
    }

    /// The same 501 for a call that named an epoch is about that epoch only:
    /// an epoch from before key format v2 has no seed while the current one
    /// may. It must not read as "this deployment cannot".
    #[tokio::test]
    async fn a_named_epoch_without_a_seed_is_unavailable_at_that_epoch() {
        let (_socket_file, socket, _seen) = serve(
            "501 Not Implemented",
            r#"{"error":"secrets need an app key seed, which only a KMS root epoch of key format v2 provides"}"#.to_string(),
        );
        for (root, app) in [(Some(0), None), (None, Some(0)), (Some(0), Some(0))] {
            let err = secret_at(&socket, "d", 32, root, app).await.err().unwrap();
            assert!(
                matches!(&err, GetSecretError::UnavailableAtEpoch(r) if r.contains("key format v2")),
                "{err}"
            );
        }
    }

    /// An agent that cannot be reached is a failure the action may retry, and
    /// the action is not told where this server looks for it.
    #[tokio::test]
    async fn an_unreachable_agent_is_reported_without_its_address() {
        let socket = std::env::temp_dir().join(format!(
            "lit-dstack-secret-absent-{}.sock",
            std::process::id()
        ));
        let socket = socket.to_string_lossy();
        let err = secret_at(&socket, "d", 32, None, None).await.err().unwrap();
        assert!(
            matches!(&err, GetSecretError::Failed(r) if r == "the dstack agent did not answer"),
            "{err}"
        );
    }

    /// A malformed answer is reported without repeating any of it.
    #[tokio::test]
    async fn a_malformed_answer_is_reported_without_its_content() {
        for body in [
            r#"{"secret":"abab","root_epoch":"abab-canary","app_epoch":0}"#,
            "abab-canary",
        ] {
            let (_socket_file, socket, _seen) = serve("200 OK", body.to_string());
            let err = secret_at(&socket, "d", 32, None, None).await.err().unwrap();
            assert!(
                matches!(&err, GetSecretError::Failed(r) if r == "the dstack agent sent a malformed secret response"),
                "{err}"
            );
        }
    }

    /// An agent older than `GetSecret` answers 404, with or without a `/v1`
    /// mount.
    #[tokio::test]
    async fn an_agent_without_get_secret_is_unavailable() {
        let (_socket_file, socket, _seen) = serve(
            "404 Not Found",
            r#"{"error":"Service not found: GetSecret"}"#.to_string(),
        );
        let err = secret_at(&socket, "d", 32, None, None).await.err().unwrap();
        assert!(matches!(err, GetSecretError::Unavailable(_)));
    }

    #[tokio::test]
    async fn a_refused_epoch_is_a_failure_with_the_agents_reason() {
        let (_socket_file, socket, _seen) = serve(
            "400 Bad Request",
            r#"{"error":"root epoch 9 is newer than the current one, 3"}"#.to_string(),
        );
        let err = secret_at(&socket, "d", 32, Some(9), None)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(&err, GetSecretError::Failed(r) if r.contains("root epoch 9")),
            "{err}"
        );
    }

    /// An agent that ignored the selectors must not pass its current secret
    /// off as the one of the requested epochs.
    #[tokio::test]
    async fn an_answer_for_other_epochs_is_rejected() {
        let (_socket_file, socket, _seen) = serve("200 OK", secret_json(3, 1));
        for (root, app) in [(Some(2), None), (None, Some(0)), (Some(3), Some(2))] {
            let err = secret_at(&socket, "d", 32, root, app).await.err().unwrap();
            assert!(matches!(&err, GetSecretError::Failed(r) if r.contains("other epochs")));
        }
    }

    /// The answer must name both epochs, requested or not. An absent epoch
    /// is never read as 0: the caller could not tell epoch 0 from an agent
    /// that said nothing.
    #[tokio::test]
    async fn an_answer_without_both_epochs_is_rejected() {
        let secret = "ab".repeat(32);
        for body in [
            format!(r#"{{"secret":"{secret}"}}"#),
            format!(r#"{{"secret":"{secret}","root_epoch":0}}"#),
            format!(r#"{{"secret":"{secret}","app_epoch":0}}"#),
            format!(r#"{{"secret":"{secret}","root_epoch":null,"app_epoch":0}}"#),
        ] {
            let (_socket_file, socket, _seen) = serve("200 OK", body);
            for (root, app) in [(None, None), (Some(0), None), (None, Some(0))] {
                let err = secret_at(&socket, "d", 32, root, app).await.err().unwrap();
                assert!(
                    matches!(&err, GetSecretError::Failed(r) if r.contains("names no key epochs")),
                    "{err}"
                );
            }
        }
    }

    /// Epoch zero is an epoch like any other when the agent names it, and a
    /// requested zero is sent as zero, not left out as if it were unset.
    #[tokio::test]
    async fn explicit_zero_epochs_are_accepted() {
        let (_socket_file, socket, mut seen) = serve("200 OK", secret_json(0, 0));
        for (root, app) in [(None, None), (Some(0), None), (Some(0), Some(0))] {
            let secret = secret_at(&socket, "d", 32, root, app).await.unwrap();
            assert_eq!((secret.root_epoch, secret.app_epoch), (0, 0));
            let (_, body) = seen.recv().await.unwrap();
            let sent = |field: &str| body.get(field).and_then(serde_json::Value::as_u64);
            assert_eq!(sent("root_epoch"), root.map(u64::from), "{body}");
            assert_eq!(sent("app_epoch"), app.map(u64::from), "{body}");
        }
    }

    /// Exercises `get_secret` when a dstack Unix socket is present (TEE or
    /// simulator), and no-ops when absent, like the quote tests above. An agent
    /// with an app key seed must serve a stable secret per domain; one without
    /// must refuse, and that refusal is the only other acceptable outcome.
    #[tokio::test]
    async fn test_get_secret_when_socket_available() {
        let path = resolve_socket_path();
        if !socket_available(&path) {
            return;
        }
        match get_secret("lit/test/get-secret", 32, None, None).await {
            Ok(first) => {
                println!("dstack served a secret");
                assert_eq!(first.secret.len(), 32);
                let epochs = (Some(first.root_epoch), Some(first.app_epoch));
                let again = get_secret("lit/test/get-secret", 32, epochs.0, epochs.1)
                    .await
                    .unwrap();
                assert_eq!(again.secret, first.secret);
                let other = get_secret("lit/test/get-secret-2", 32, None, None)
                    .await
                    .unwrap();
                assert_ne!(other.secret, first.secret);
            }
            Err(GetSecretError::Unavailable(reason)) => {
                println!("dstack serves no secrets: {reason}");
            }
            Err(e) => panic!("{e}"),
        }
    }

    #[tokio::test]
    async fn a_secret_of_the_wrong_length_is_rejected() {
        let (_socket_file, socket, _seen) = serve("200 OK", secret_json(0, 0));
        let err = secret_at(&socket, "d", 16, None, None).await.err().unwrap();
        assert!(matches!(&err, GetSecretError::Failed(r) if r.contains("wrong length")));
    }
}
