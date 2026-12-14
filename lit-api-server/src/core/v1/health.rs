//! GET /health endpoint for NLB health checks.
//!
//! Returns 200 when healthy, 503 when unhealthy.  No authentication required —
//! intended for infrastructure probes (AWS NLB, k8s liveness, etc.).
//!
//! Only checks things that can fail *after* a successful startup.  Config,
//! chain clients, and signer pool are validated on boot and the process exits
//! if any of those fail, so they're guaranteed present when this endpoint is
//! reachable.  The lit-actions gRPC service, however, runs in a separate
//! container and can go down independently, and CPU load can spike at runtime.

use crate::accounts::ViewsFacetReadiness;
use crate::actions::grpc::GrpcClientPool;
use crate::core::v1::guards::cpu_overload::CpuOverloadMonitor;
use crate::stripe::StripeState;
use lit_actions_grpc::unix;
use rocket::http::Status;
use rocket::serde::json::Json;
use rocket::{Route, State, get, routes};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const LIT_ACTIONS_SOCKET: &str = "/tmp/lit_actions.sock";

/// Wrapper around the lit-actions socket path so it can be injected via
/// Rocket managed state. Tests build the rocket with a path guaranteed not to
/// exist so the reachability probe is hermetic; production wires in the real
/// `/tmp/lit_actions.sock`.
pub struct LitActionsSocketPath(pub PathBuf);

#[derive(Debug, Serialize, Deserialize)]
pub struct HealthResponse {
    pub lit_actions_reachable: bool,
    pub cpu_available: bool,
    pub views_facet_compatible: bool,
    pub billing_keys_present: bool,
}

pub fn routes() -> Vec<Route> {
    routes![health]
}

/// GET /health — lightweight readiness probe for NLB / load balancer health checks.
#[get("/health")]
async fn health(
    grpc_pool: &State<GrpcClientPool<tonic::transport::Channel>>,
    cpu_monitor: &State<CpuOverloadMonitor>,
    views_readiness: &State<ViewsFacetReadiness>,
    stripe_state: &State<Option<Arc<StripeState>>>,
    socket_path: &State<LitActionsSocketPath>,
) -> (Status, Json<HealthResponse>) {
    let lit_actions_reachable = probe_socket(grpc_pool, &socket_path.0).await;

    let cpu_available = !cpu_monitor.is_overloaded();
    let views_facet_compatible = views_readiness.is_ready_for_health();
    let billing_keys_present = stripe_state.is_some();

    // lit_actions_reachable, cpu_available, and views_facet_compatible gate
    // health. billing_keys_present is informational.
    let healthy = lit_actions_reachable && cpu_available && views_facet_compatible;

    let status = if healthy {
        Status::Ok
    } else {
        Status::ServiceUnavailable
    };

    (
        status,
        Json(HealthResponse {
            lit_actions_reachable,
            cpu_available,
            views_facet_compatible,
            billing_keys_present,
        }),
    )
}

/// Probe a lit-actions gRPC socket for reachability, reusing the shared pool.
///
/// If we already have a pooled connection, that's a cheap HashMap hit.
/// Otherwise try to connect (1s timeout via `connect_to_socket`); a success
/// also populates the pool so subsequent probes stay cheap. This mirrors the
/// pooling the execution path uses, so a healthy probe warms the same
/// connection real traffic reuses — avoiding the deadlock where the NLB marks
/// the node unhealthy, cuts traffic, and the lazy connection never forms.
async fn probe_socket(
    grpc_pool: &GrpcClientPool<tonic::transport::Channel>,
    socket_path: &Path,
) -> bool {
    let socket_key = socket_path.to_string_lossy();
    if grpc_pool.get_connection(&socket_key).await.is_some() {
        return true;
    }
    match unix::connect_to_socket(socket_path.to_path_buf()).await {
        Ok(channel) => {
            grpc_pool.add_connection(&socket_key, channel).await;
            true
        }
        Err(e) => {
            // Surface the connect error so /health failures are debuggable
            // without an exec into the container. /health is unauthenticated
            // and polled by the NLB on a short interval, so log at debug —
            // promoting to warn would flood logs (and on-call) during any
            // sustained lit-actions outage. The JSON response already signals
            // the failure; this line just records the *reason*.
            tracing::debug!(
                socket = %socket_key,
                error = %e,
                "runner socket connect failed during /health probe"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::ViewsFacetReadiness;
    use crate::actions::grpc::GrpcClientPool;
    use crate::core::v1::guards::cpu_overload::CpuOverloadMonitor;
    use rocket::local::asynchronous::Client;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    /// Build a per-test socket path under `temp_dir()` keyed by PID + a
    /// monotonic counter, then assert it doesn't already exist. This keeps
    /// the lit-actions reachability probe hermetic across concurrent test
    /// runs and across machines where the previously-used hardcoded path
    /// might (in theory) be created by something else.
    fn unique_nonexistent_socket_path() -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "lit_actions_test_{}_{}_{}.sock",
            std::process::id(),
            n,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        assert!(
            !path.exists(),
            "test socket path collided with existing file: {path:?}"
        );
        path
    }

    fn build_rocket(
        overloaded: bool,
        stripe_state: Option<Arc<StripeState>>,
    ) -> rocket::Rocket<rocket::Build> {
        build_rocket_with_views(
            overloaded,
            stripe_state,
            ViewsFacetReadiness::new_compatible(),
        )
    }

    fn build_rocket_with_views_and_socket(
        overloaded: bool,
        stripe_state: Option<Arc<StripeState>>,
        views_readiness: ViewsFacetReadiness,
        socket_path: PathBuf,
    ) -> rocket::Rocket<rocket::Build> {
        let pool = GrpcClientPool::<tonic::transport::Channel>::new();
        let monitor = CpuOverloadMonitor::new_with_flag(Arc::new(AtomicBool::new(overloaded)));
        let socket = LitActionsSocketPath(socket_path);
        rocket::build()
            .manage(pool)
            .manage(monitor)
            .manage(views_readiness)
            .manage(stripe_state)
            .manage(socket)
            .mount("/", routes![health])
    }

    fn build_rocket_with_views(
        overloaded: bool,
        stripe_state: Option<Arc<StripeState>>,
        views_readiness: ViewsFacetReadiness,
    ) -> rocket::Rocket<rocket::Build> {
        // Per-test path under temp_dir() so the lit-actions reachability probe
        // is hermetic — otherwise the test would inherit whatever
        // /tmp/lit_actions.sock happens to be on the host (e.g. a real
        // lit-actions process running for local dev), which would flip the
        // expected "unreachable" result to "reachable".
        build_rocket_with_views_and_socket(
            overloaded,
            stripe_state,
            views_readiness,
            unique_nonexistent_socket_path(),
        )
    }

    #[tokio::test]
    async fn health_returns_json_with_expected_shape() {
        let client = Client::tracked(build_rocket(false, None))
            .await
            .expect("valid rocket");
        let response = client.get("/health").dispatch().await;
        let body: HealthResponse = response.into_json().await.expect("valid json");
        assert!(body.cpu_available);
    }

    #[tokio::test]
    async fn health_reports_lit_actions_unreachable_when_no_socket() {
        let client = Client::tracked(build_rocket(false, None))
            .await
            .expect("valid rocket");
        let response = client.get("/health").dispatch().await;
        assert_eq!(response.status(), Status::ServiceUnavailable);
        let body: HealthResponse = response.into_json().await.expect("valid json");
        assert!(!body.lit_actions_reachable);
    }

    #[tokio::test]
    async fn health_returns_503_when_cpu_overloaded() {
        let client = Client::tracked(build_rocket(true, None))
            .await
            .expect("valid rocket");
        let response = client.get("/health").dispatch().await;
        assert_eq!(response.status(), Status::ServiceUnavailable);
        let body: HealthResponse = response.into_json().await.expect("valid json");
        assert!(!body.cpu_available);
    }

    #[tokio::test]
    async fn health_billing_keys_present_false_when_no_stripe() {
        let client = Client::tracked(build_rocket(false, None))
            .await
            .expect("valid rocket");
        let response = client.get("/health").dispatch().await;
        let body: HealthResponse = response.into_json().await.expect("valid json");
        assert!(!body.billing_keys_present);
    }

    #[tokio::test]
    async fn health_billing_keys_present_does_not_affect_status() {
        // billing_keys_present is purely informational — it never changes the
        // HTTP status.  With CPU overloaded the endpoint returns 503 regardless
        // of billing state.
        let client = Client::tracked(build_rocket(true, None))
            .await
            .expect("valid rocket");
        let response = client.get("/health").dispatch().await;
        assert_eq!(response.status(), Status::ServiceUnavailable);
        let body: HealthResponse = response.into_json().await.expect("valid json");
        assert!(!body.billing_keys_present);
        assert!(!body.cpu_available);
    }

    #[tokio::test]
    async fn health_gates_200_vs_503_on_views_facet_readiness_with_reachable_worker() {
        // Bind a real temporary Unix socket so `lit_actions_reachable == true`
        // and `cpu_available == true`, isolating the `views_facet_compatible`
        // readiness gate.
        let sock_path = unique_nonexistent_socket_path();
        let listener = tokio::net::UnixListener::bind(&sock_path).expect("bind test unix socket");
        let accept_task = tokio::spawn(async move {
            loop {
                if listener.accept().await.is_err() {
                    break;
                }
            }
        });

        let readiness = ViewsFacetReadiness::new_unknown();
        let client = Client::tracked(build_rocket_with_views_and_socket(
            false,
            None,
            readiness.clone(),
            sock_path.clone(),
        ))
        .await
        .expect("valid rocket");

        // 1. Unknown (unverified) must NOT return 200.
        let resp = client.get("/health").dispatch().await;
        assert_eq!(resp.status(), Status::ServiceUnavailable);
        let body: HealthResponse = resp.into_json().await.expect("valid json");
        assert!(body.lit_actions_reachable);
        assert!(body.cpu_available);
        assert!(!body.views_facet_compatible);

        // 2. Incompatible returns 503 even with worker reachable and CPU free.
        readiness.set_incompatible();
        let resp = client.get("/health").dispatch().await;
        assert_eq!(resp.status(), Status::ServiceUnavailable);
        let body: HealthResponse = resp.into_json().await.expect("valid json");
        assert!(body.lit_actions_reachable);
        assert!(!body.views_facet_compatible);

        // 3. Positively confirmed Compatible flips /health to 200 OK.
        readiness.set_compatible();
        let resp = client.get("/health").dispatch().await;
        assert_eq!(resp.status(), Status::Ok);
        let body: HealthResponse = resp.into_json().await.expect("valid json");
        assert!(body.lit_actions_reachable);
        assert!(body.cpu_available);
        assert!(body.views_facet_compatible);

        // 4. Subsequent rollback back to Incompatible immediately returns 503.
        readiness.set_incompatible();
        let resp = client.get("/health").dispatch().await;
        assert_eq!(resp.status(), Status::ServiceUnavailable);

        accept_task.abort();
        let _ = std::fs::remove_file(&sock_path);
    }
}
