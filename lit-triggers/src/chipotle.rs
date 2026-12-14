//! Chipotle Lit Action client used by the async run dispatcher.

use anyhow::Result;
use reqwest::StatusCode;
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Clone)]
pub struct ChipotleClient {
    http: reqwest::Client,
    base_url: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct LitActionRequest {
    pub code: String,
    pub js_params: Value,
}

#[derive(Debug)]
pub struct ChipotleError {
    pub message: String,
    pub transient: bool,
    pub response: Option<Value>,
}

impl std::fmt::Display for ChipotleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ChipotleError {}

impl ChipotleClient {
    pub fn new(base_url: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("Chipotle HTTP client configuration is valid");
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }

    pub fn lit_action_url(&self) -> String {
        format!("{}/core/v1/lit_action", self.base_url)
    }

    pub fn build_lit_action_request(action_code: String, params: Value) -> LitActionRequest {
        LitActionRequest {
            code: action_code,
            js_params: params,
        }
    }

    pub async fn execute_lit_action(
        &self,
        usage_api_key: &str,
        action_code: String,
        params: Value,
    ) -> Result<Value, ChipotleError> {
        let body = Self::build_lit_action_request(action_code, params);
        let url = self.lit_action_url();
        tracing::debug!(target: "chipotle", url = %url, "dispatching lit action");
        let response = self
            .http
            .post(&url)
            .bearer_auth(usage_api_key)
            .header("X-Api-Key", usage_api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| ChipotleError {
                message: format!("chipotle request failed: {e}"),
                transient: true,
                response: None,
            })?;

        let status = response.status();
        let request_id = response
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let text = response.text().await.map_err(|e| ChipotleError {
            message: format!("chipotle response read failed: {e}"),
            transient: true,
            response: None,
        })?;
        let parsed = parse_response_body(&text);

        if status.is_success() {
            tracing::debug!(target: "chipotle", url = %url, status = %status, "lit action succeeded");
            return Ok(parsed.unwrap_or_else(|| json!({ "raw": text })));
        }

        tracing::warn!(
            target: "chipotle",
            url = %url,
            status = %status,
            // Never log the body: an error response repeats whatever the
            // action threw, which may include secrets.
            request_id = %request_id,
            body_len = text.len(),
            "lit action failed"
        );
        Err(ChipotleError {
            message: format!("chipotle returned HTTP {status}"),
            transient: is_transient_status(status),
            response: parsed.or_else(|| Some(json!({ "raw": text }))),
        })
    }
}

fn parse_response_body(text: &str) -> Option<Value> {
    if text.trim().is_empty() {
        return Some(json!({}));
    }
    serde_json::from_str::<Value>(text).ok()
}

fn is_transient_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lit_action_url_trims_base_url() {
        let client = ChipotleClient::new("https://api.example.test/".to_string());
        assert_eq!(
            client.lit_action_url(),
            "https://api.example.test/core/v1/lit_action"
        );
    }

    #[test]
    fn request_body_uses_code_and_js_params() {
        let req = ChipotleClient::build_lit_action_request(
            "console.log(params.event)".to_string(),
            json!({ "event": { "hello": "world" } }),
        );
        assert_eq!(
            serde_json::to_value(req).unwrap(),
            json!({
                "code": "console.log(params.event)",
                "js_params": { "event": { "hello": "world" } }
            })
        );
    }

    /// Collects every field of every log event emitted on the current thread.
    #[derive(Clone, Default)]
    struct CapturedLogs(std::sync::Arc<std::sync::Mutex<String>>);

    impl tracing::field::Visit for CapturedLogs {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write as _;
            let _ = writeln!(self.0.lock().unwrap(), "{}={value:?}", field.name());
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CapturedLogs {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            event.record(&mut self.clone());
        }
    }

    /// Serve one HTTP response on a local port and return its base URL.
    async fn serve_once(response: String) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            // Read the request up to the end of its (small JSON) body.
            while !request.ends_with(b"}") {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        });
        base_url
    }

    /// A failed action's response body repeats what the action threw. It goes
    /// to the run record, never to the service log.
    #[tokio::test]
    async fn failed_action_response_body_is_not_logged() {
        use tracing_subscriber::layer::SubscriberExt as _;

        const CANARY: &str = "THROWN-CANARY-5e1d";
        let body = format!("\"Internal server error.: Uncaught Error: bad token {CANARY}\"");
        let base_url = serve_once(format!(
            "HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\n\
             x-request-id: req-1234\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ))
        .await;

        let logs = CapturedLogs::default();
        let guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
        let err = ChipotleClient::new(base_url)
            .execute_lit_action("usage-key", "1".to_string(), json!({}))
            .await
            .expect_err("a 500 is an error");
        drop(guard);

        // The run record still gets the full response.
        assert!(err.response.unwrap().to_string().contains(CANARY));

        let logs = logs.0.lock().unwrap().clone();
        assert!(logs.contains("message=lit action failed"), "{logs}");
        assert!(logs.contains("request_id=req-1234"), "{logs}");
        assert!(logs.contains(&format!("body_len={}", body.len())), "{logs}");
        assert!(!logs.contains(CANARY), "{logs}");
    }

    #[test]
    fn transient_statuses_are_limited_to_retryable_classes() {
        assert!(is_transient_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(is_transient_status(StatusCode::BAD_GATEWAY));
        assert!(!is_transient_status(StatusCode::BAD_REQUEST));
        assert!(!is_transient_status(StatusCode::UNAUTHORIZED));
    }
}
