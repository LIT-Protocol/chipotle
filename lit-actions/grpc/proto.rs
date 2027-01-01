#![allow(clippy::unwrap_used, clippy::ignored_unit_patterns)]
tonic::include_proto!("com.litprotocol.actions");

pub const FILE_DESCRIPTOR_SET: &[u8] =
    tonic::include_file_descriptor_set!("lit_actions_descriptor");

// The following makes the generated code more ergonomic to use

pub use action_client::ActionClient;
pub use action_server::{Action, ActionServer};

pub use execute_js_request::ErrorResponse;
pub use execute_js_request::{ExecutionRequest, Union as UnionRequest};
pub use execute_js_response::{ExecutionResult, Union as UnionResponse};

impl From<&str> for ExecutionRequest {
    fn from(code: &str) -> Self {
        Self {
            code: code.to_string(),
            ..Default::default()
        }
    }
}

impl From<String> for ExecutionRequest {
    fn from(code: String) -> Self {
        Self {
            code,
            ..Default::default()
        }
    }
}

impl From<ExecutionRequest> for ExecuteJsRequest {
    fn from(req: ExecutionRequest) -> Self {
        Self {
            union: Some(UnionRequest::Execute(req)),
        }
    }
}

impl From<ExecutionResult> for ExecuteJsResponse {
    fn from(res: ExecutionResult) -> Self {
        Self {
            union: Some(UnionResponse::Result(res)),
        }
    }
}

impl From<ErrorResponse> for ExecuteJsRequest {
    fn from(req: ErrorResponse) -> Self {
        Self {
            union: Some(UnionRequest::ReportError(req)),
        }
    }
}

// A wrapper for ExecutionRequest with a custom Debug impl
pub struct DebugExecutionRequest<'a>(&'a ExecutionRequest);

impl<'a> From<&'a ExecutionRequest> for DebugExecutionRequest<'a> {
    fn from(req: &'a ExecutionRequest) -> Self {
        Self(req)
    }
}

impl std::fmt::Debug for DebugExecutionRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const MAX_CODE_CHARS: usize = 500;

        let Self(req) = self;

        // `code`, `js_params`, `auth_context`, and `http_headers` carry
        // user-supplied secrets (inline action source can embed credentials).
        // Redact them by default so they never reach logs / the GCP export;
        // operators opt in for local debugging via LIT_LOG_SENSITIVE_DATA
        // (CPL-369). Redaction here does NOT depend on any client-controlled
        // signal.
        const REDACTED: &str = "<redacted>";
        let log_sensitive = lit_observability::sensitive_logging_enabled();

        let mut s = f.debug_struct("ExecutionRequest");
        s.field("code_len", &req.code.len());
        if log_sensitive {
            let code: String = req.code.chars().take(MAX_CODE_CHARS).collect();
            s.field("code", &code)
                .field("js_params", &req.js_params)
                .field("auth_context", &req.auth_context);
        } else {
            s.field("code", &REDACTED)
                .field("js_params", &REDACTED)
                .field("auth_context", &REDACTED);
        }
        s.field("timeout", &req.timeout)
            .field("memory_limit", &req.memory_limit);
        if log_sensitive {
            s.field("http_headers", &req.http_headers);
        } else {
            s.field("http_headers", &REDACTED);
        }
        s.field("ipfs_id", &req.ipfs_id).finish()
    }
}

/// Shortest secret `Lit.Actions.deriveSecret` returns, in bytes.
pub const DERIVE_SECRET_MIN_LENGTH: u32 = 16;
/// Longest secret `Lit.Actions.deriveSecret` returns, in bytes.
pub const DERIVE_SECRET_MAX_LENGTH: u32 = 64;
/// Longest `context` `Lit.Actions.deriveSecret` accepts, in bytes.
pub const DERIVE_SECRET_MAX_CONTEXT_LENGTH: usize = 1024;

// The derived secret never appears in `Debug` output, alone or inside an
// `ExecuteJsRequest`: only its length does.
impl std::fmt::Debug for execute_js_request::DeriveSecretResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeriveSecretResponse")
            .field(
                "secret",
                &format_args!("<{} bytes redacted>", self.secret.len()),
            )
            .field("root_epoch", &self.root_epoch)
            .field("app_epoch", &self.app_epoch)
            .finish()
    }
}

// Declare op request/response types
// For example, decl_op!(Print) will declare PrintRequest and PrintResponse
// as well as conversions to and from ExecuteJsRequest and ExecuteJsResponse
macro_rules! decl_op {
    ($prefix:ident) => {
        concat_idents::concat_idents!(typ = $prefix, Response {
            pub use execute_js_request::typ;
            impl From<typ> for ExecuteJsRequest {
                fn from(resp: typ) -> Self {
                    Self {
                        union: Some(UnionRequest::$prefix(resp)),
                    }
                }
            }
        });
        concat_idents::concat_idents!(typ = $prefix, Request {
            pub use execute_js_response::typ;
            impl From<typ> for ExecuteJsResponse {
                fn from(req: typ) -> Self {
                    Self {
                        union: Some(UnionResponse::$prefix(req)),
                    }
                }
            }
        });
    };
}

decl_op!(AesDecrypt);
decl_op!(AesEncrypt);
decl_op!(DeriveSecret);
decl_op!(GetPrivateKey);
decl_op!(GetLitActionPrivateKey);
decl_op!(GetLitActionPublicKey);
decl_op!(GetLitActionWalletAddress);
decl_op!(IncrementFetchCount);
decl_op!(Print);
decl_op!(SetResponse);
decl_op!(UpdateResourceUsage);

#[cfg(test)]
mod tests {
    use super::*;

    /// A derived secret must not reach a log through `{:?}`, whether the
    /// response is formatted alone or inside the message that carries it.
    #[test]
    fn debug_never_shows_a_derived_secret() {
        let response = DeriveSecretResponse {
            secret: vec![0xab; 32],
            root_epoch: 3,
            app_epoch: 1,
        };
        let wrapped: ExecuteJsRequest = response.clone().into();
        for debug in [format!("{response:?}"), format!("{wrapped:?}")] {
            assert!(debug.contains("<32 bytes redacted>"), "{debug}");
            assert!(debug.contains("root_epoch: 3"), "{debug}");
            // 0xab is 171.
            assert!(!debug.contains("171"), "{debug}");
        }
    }

    /// By default (without the `LIT_LOG_SENSITIVE_DATA` opt-in), the Debug
    /// rendering used for logging must never expose user-supplied secrets in
    /// `code`, `js_params`, `auth_context`, or `http_headers` (CPL-369). This asserts
    /// the redacted path.
    #[test]
    fn debug_redacts_user_secrets_by_default() {
        // `sensitive_logging_enabled()` caches its env read on first call, so
        // clear the opt-in before that first call to keep this test
        // deterministic regardless of the ambient environment. Removing (never
        // setting) the var only moves toward the safe default, so it cannot
        // affect other tests in this binary.
        // SAFETY: single-threaded test entry, before any other env access.
        unsafe { std::env::remove_var(lit_observability::LOG_SENSITIVE_DATA_ENV) };
        assert!(
            !lit_observability::sensitive_logging_enabled(),
            "opt-in must be off for the default-redaction assertion"
        );

        let mut req = ExecutionRequest {
            code: "console.log('SECRET_IN_SOURCE')".to_string(),
            js_params: Some(b"SECRET_PARAM_VALUE".to_vec()),
            auth_context: Some(b"SECRET_AUTH_SIG".to_vec()),
            ..Default::default()
        };
        req.http_headers.insert(
            "authorization".to_string(),
            "SECRET_BEARER_TOKEN".to_string(),
        );

        let rendered = format!("{:?}", DebugExecutionRequest::from(&req));

        // Secrets must not leak.
        assert!(
            !rendered.contains("SECRET_PARAM_VALUE"),
            "js_params leaked: {rendered}"
        );
        assert!(
            !rendered.contains("SECRET_AUTH_SIG"),
            "auth_context leaked: {rendered}"
        );
        assert!(
            !rendered.contains("SECRET_BEARER_TOKEN"),
            "header value leaked: {rendered}"
        );
        assert!(
            !rendered.contains("authorization"),
            "header name leaked: {rendered}"
        );

        assert!(
            !rendered.contains("SECRET_IN_SOURCE") && !rendered.contains("console.log"),
            "action source leaked: {rendered}"
        );

        // Sensitive fields render as the redaction placeholder; only the
        // source length stays visible for debugging.
        assert!(
            rendered.contains("<redacted>"),
            "expected redaction marker: {rendered}"
        );
        assert!(
            rendered.contains("code_len: 31"),
            "source length should stay visible: {rendered}"
        );
    }
}
