use lit_api_server::accounts;
use lit_api_server::accounts::chain_config::{run_config_refresh_loop, start_chain_config};
use lit_api_server::accounts::signer_pool::start_signer_pool;
use lit_api_server::actions::grpc::GrpcClientPool;
use lit_api_server::actions::languages::SupportedLanguages;
use lit_api_server::config;
use lit_api_server::core;
use lit_api_server::core::cache_metadata::CacheMetadataIndex;
use lit_api_server::core::v1::guards::cpu_overload::CpuOverloadMonitor;
use lit_api_server::core::v1::guards::rate_limit::RateLimiter;
use lit_api_server::dstack;
use lit_api_server::internal;
use lit_api_server::observability;
use lit_api_server::restart::{self, RestartHandle};
use lit_api_server::stripe;
use lit_api_server::supervisor::{self, SupervisorPolicy, TaskHealth, WatchdogConfig};
use lit_api_server::utils::chain_info::Chain;
use moka::future::Cache;
use rocket::response::Redirect;
use rocket::serde::json::Json;
use rocket::{State, get, routes, uri};
use rocket_cors::{AllowedOrigins, Method};
use rocket_okapi::okapi::openapi3::{OpenApi, Server};
use rocket_okapi::swagger_ui::{SwaggerUIConfig, make_swagger_ui};
use std::{collections::HashSet, str::FromStr, sync::Arc, time::Duration};
use tokio::sync::mpsc;

/// Maximum number of restarts allowed within `RESTART_WINDOW`.
/// Once this limit is reached, the process exits to avoid an infinite restart loop.
const MAX_RESTARTS: u64 = 3;
/// Time window (in seconds) for restart loop protection.
const RESTART_WINDOW: Duration = Duration::from_secs(60);

// The default signer count for a new instance when contracts are deployed.
// Note that if the signers aren't funded, nothing will work until an admin sets the default api payer.
#[rocket::main]
#[allow(clippy::result_large_err)]
async fn main() -> Result<(), rocket::Error> {
    let obs = match config::read_observability_config() {
        Ok(obs) => obs,
        Err(e) => {
            eprintln!("Failed to read observability config: {e}. Exiting.");
            std::process::exit(1);
        }
    };

    // Initialize the primary tracing subscriber (stdout + privacy filtering).
    // When built with --features otlp, also initializes OTLP providers and wires
    // tracing events into the OTel log pipeline via ContextAwareOtelLogLayer.
    //
    // `_log_guard` keeps the non-blocking fmt writer's background worker alive for the
    // lifetime of the process; dropping it flushes any buffered logs on shutdown.
    #[cfg(not(feature = "otlp"))]
    let _log_guard = {
        let (subscriber, guard) =
            lit_observability::init_subscriber(&obs.log_level).expect("Failed to setup tracing");
        tracing::subscriber::set_global_default(subscriber)
            .expect("setting default subscriber failed");
        guard
    };

    #[cfg(feature = "otlp")]
    let (_otlp_providers, _log_guard) = {
        use lit_observability::{
            logging::ContextAwareOtelLogLayer,
            opentelemetry::{KeyValue, global, trace::TracerProvider},
            opentelemetry_sdk::{Resource, propagation::TraceContextPropagator, trace as sdktrace},
            opentelemetry_semantic_conventions::resource::SERVICE_NAME,
        };
        use tracing_subscriber::layer::SubscriberExt;

        let otel_resource = Resource::new(vec![KeyValue::new(SERVICE_NAME, "lit-api-server")]);
        match lit_observability::create_providers(
            &obs.telemetry_endpoint,
            otel_resource.clone(),
            sdktrace::Config::default().with_resource(otel_resource),
        )
        .await
        {
            Ok((tracing_provider, metrics_provider, logger_provider)) => {
                global::set_text_map_propagator(TraceContextPropagator::new());
                global::set_tracer_provider(tracing_provider.clone());
                global::set_meter_provider(metrics_provider.clone());
                lit_observability::metrics::install_recorder();

                let tracer = tracing_provider.tracer("lit-api-server");
                let otel_trace_layer =
                    lit_observability::tracing_opentelemetry::layer().with_tracer(tracer);
                let otel_log_layer = ContextAwareOtelLogLayer::new(&logger_provider);
                let (base_subscriber, guard) = lit_observability::init_subscriber(&obs.log_level)
                    .expect("Failed to setup tracing");
                let subscriber = base_subscriber.with(otel_trace_layer).with(otel_log_layer);
                tracing::subscriber::set_global_default(subscriber)
                    .expect("setting default subscriber failed");

                (
                    Some((tracing_provider, metrics_provider, logger_provider)),
                    guard,
                )
            }
            Err(e) => {
                eprintln!("OTLP init failed ({e}), falling back to stdout-only logging");
                let (subscriber, guard) = lit_observability::init_subscriber(&obs.log_level)
                    .expect("Failed to setup tracing");
                tracing::subscriber::set_global_default(subscriber)
                    .expect("setting default subscriber failed");
                (None, guard)
            }
        }
    };

    if !cfg!(feature = "production") {
        tracing::warn!(
            "THIS IS INSECURE! lit-api-server was not built with `--features production`"
        );
    }

    if let Err(e) = config::init_config() {
        eprintln!("Failed to initialize node configuration: {:?}. Exiting.", e);
        std::process::exit(1);
    }

    for chain in Chain::all_chains() {
        let info = chain.info();
        let rpc_url = chain.rpc_url();
        tracing::debug!(
            chain = %info.chain_name,
            chain_id = info.chain_id,
            "RPC: {}",
            rpc_url
        );
    }

    if let Err(e) = accounts::signable_contract::init_chain_clients().await {
        eprintln!("Failed to initialize signing client: {:?}. Exiting.", e);
        std::process::exit(1);
    }

    let signer_pool = match start_signer_pool().await {
        Ok(pool) => pool,
        Err(e) => {
            eprintln!("Failed to start signer pool: {:?}. Exiting.", e);
            std::process::exit(1);
        }
    };

    let signer_pool = Arc::new(signer_pool);

    // In-process supervisor for the non-critical background actors. Inside the
    // TEE a panicked background task must NOT escalate to a process exit (that
    // forces dstack re-attestation + sealed-key re-derivation), so we re-spawn in
    // place and keep the enclave warm. The signer pool is intentionally NOT
    // supervised here — its nonce-ownership recovery is a separate design,
    // deferred to a follow-up.
    let task_health = TaskHealth::new();
    let supervisor_policy = SupervisorPolicy::default();

    // Chain config never fails to start: it is non-critical (missing keys fall
    // back to built-in defaults, and the supervised refresh loop below populates
    // the snapshot within one refresh interval), so a transient RPC blip at boot
    // must not abort startup.
    let chain_config = Arc::new(start_chain_config().await);

    // Supervise the chain-config refresh loop. The config snapshot lives in the
    // `chain_config` handle, independent of the loop task, so reads keep serving
    // the last-good values across a re-spawn.
    {
        let snapshot = chain_config.snapshot_handle();
        supervisor::supervise(
            "chain_config_refresh",
            task_health.clone(),
            supervisor_policy,
            move |state| run_config_refresh_loop(snapshot.clone(), state),
        );
    }

    let cpu_monitor = CpuOverloadMonitor::new();
    // Supervise the CPU sampling loop. It fails open (load shedding OFF) if it
    // ever dies, so a stale `true` can't wedge `/health` at 503.
    {
        let monitor = cpu_monitor.clone();
        supervisor::supervise(
            "cpu_overload_monitor",
            task_health.clone(),
            supervisor_policy,
            move |state| monitor.run(state),
        );
    }
    // Per-IP rate limiter for the unauthenticated `new_account` endpoint
    // (CPL-367). Built once and shared across restart-loop rebuilds so buckets
    // survive an in-process Rocket restart.
    let rate_limiter = RateLimiter::new();
    let stripe_state = match stripe::init() {
        Ok(state) => state,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    // `init()` only confirms the keys are present and well-formed. Exercise them
    // against Stripe once so a revoked / wrong-environment key fails loudly at
    // boot instead of silently on the first customer charge. An auth failure is
    // fatal; a Stripe outage is not (billing stays enabled and retries on the
    // first real request).
    if let Some(state) = &stripe_state {
        match stripe::validate_key(state).await {
            stripe::KeyCheck::Ok => {
                tracing::info!("stripe: key validated against GET /v1/balance");
            }
            stripe::KeyCheck::Unavailable(msg) => {
                tracing::warn!(
                    "stripe: could not validate key at startup ({msg}). Stripe may be \
                     unreachable; billing stays enabled and will retry on the first request."
                );
            }
            stripe::KeyCheck::AuthFailed(msg) => {
                eprintln!(
                    "stripe: the configured key was rejected by Stripe ({msg}). The key is \
                     revoked, malformed, or for the wrong environment. Exiting."
                );
                std::process::exit(1);
            }
        }
    }

    // Fail fast on a bad language allowlist so a deploy-config typo can't
    // boot a node that misadvertises its capability surface.
    let supported_languages = match SupportedLanguages::from_env() {
        Ok(languages) => Arc::new(languages),
        Err(e) => {
            eprintln!("Failed to parse supported languages: {e:?}. Exiting.");
            std::process::exit(1);
        }
    };
    tracing::info!("Supported languages: {supported_languages}");

    let internal_config = internal::config::init();
    // `Arc<dyn AuthResolver>` is the auth backplane both this service and
    // lit-payments use. lit-api-server owns the on-chain plumbing, so it
    // installs the local in-process resolver here.
    let auth_resolver: Arc<dyn lit_billing_core::billing_auth::AuthResolver> =
        Arc::new(lit_api_server::auth_resolver::LocalAuthResolver::new());

    // Initialize global singletons once, outside the restart loop, so they
    // aren't re-initialized (and don't re-log) on every Rocket rebuild.
    accounts::blockchain_cache::init();

    // Preflight-check that the AccountConfig diamond has all six required
    // `*WithMeta` / `resolveToMaster` selectors on a unified `ViewsFacet` and
    // that the configured chain's `block.number` matches RPC block heights.
    // Definitively incompatible deployments mark `/health` 503 (preventing
    // blue/green cutover) and re-probe until the diamondCut lands.
    let views_facet_readiness = accounts::init_views_facet_readiness().await;

    // Watch the AccountConfig contract for account/permission mutation events
    // (WritesFacet) and invalidate the corresponding blockchain-cache entries,
    // so on-chain changes made outside this process are reflected before TTL.
    // Runs under the in-process supervisor with a persisted block watermark so
    // transient RPC failures never kill invalidation permanently and
    // outage-period revocations are replayed rather than skipped.
    {
        let watermark = lit_api_server::account_events::new_block_watermark();
        supervisor::supervise(
            "account_event_listener",
            task_health.clone(),
            supervisor_policy,
            move |state| {
                lit_api_server::account_events::run_supervised_account_event_listener(
                    watermark.clone(),
                    state,
                )
            },
        );
    }

    // CPL-351: secondary metadata index correlating cached action code with the
    // master account that ran it. Lives outside the restart loop (like the cache
    // it shadows) so metadata survives Rocket rebuilds.
    let cache_metadata_index = Arc::new(CacheMetadataIndex::new());

    // IPFS cache lives outside the restart loop so warm entries survive restarts.
    // The eviction listener keeps the metadata index consistent: when a binary
    // leaves the cache (capacity, expiry, or explicit invalidation) its metadata
    // is dropped too. `RemovalCause::Replaced` is explicitly NOT a removal — the
    // key is still cached, only its value changed — and `lit_action` re-inserts
    // on every request, so treating Replaced as a removal would wipe live
    // metadata (run_count/created_at) on every re-run of a cached action.
    let ipfs_cache: Cache<String, Arc<String>> = {
        let metadata_for_eviction = cache_metadata_index.clone();
        Cache::builder()
            .weigher(|_key, value: &Arc<String>| -> u32 {
                value.len().try_into().unwrap_or(u32::MAX)
            })
            .max_capacity(1024 * 1024 * 1024) // 1 GB
            .eviction_listener(move |key: Arc<String>, _value, cause| {
                if cause != moka::notification::RemovalCause::Replaced {
                    metadata_for_eviction.remove_entry(&key);
                }
            })
            .build()
    };

    // Restart metrics: total restart count for logging.
    let mut restart_count: u64 = 0;

    // Restart loop: each iteration builds and launches a fresh Rocket instance.
    // Long-lived background services (signer pool, chain config, CPU monitor, IPFS cache)
    // are preserved across restarts.
    //
    //   main() -> init -> loop { build Rocket -> ignite -> launch <-> restart_rx } -> exit
    //                      ^                                    |
    //                      +------------------------------------+
    //                             restart signal received
    let (restart_tx, mut restart_rx) = mpsc::channel::<()>(1);

    // Start the on-chain event listener (supervised). It watches for
    // ServerTriggered events from the contract owner and sends restart signals via
    // the channel. A persisted block watermark survives re-spawns so an event
    // emitted while the listener is briefly down is re-scanned, not skipped. The
    // supervisor replaces the old "give up after 5 failures → silent exit" with
    // retry-forever + degraded alert, so restart signals are never permanently
    // ignored.
    {
        let handle = RestartHandle::new(restart_tx.clone());
        let watermark = restart::new_block_watermark();
        supervisor::supervise(
            "server_trigger_listener",
            task_health.clone(),
            supervisor_policy,
            move |state| {
                restart::run_server_trigger_listener(handle.clone(), watermark.clone(), state)
            },
        );
    }

    // Heartbeat-staleness watchdog over all supervised tasks. Catches wedges (the
    // failure the re-spawn path cannot) and open breakers. Observability only — no
    // process exit, no `/health` flip (the Phala gateway serves from one instance,
    // so there is no peer to drain to).
    supervisor::spawn_watchdog(task_health.clone(), WatchdogConfig::default());

    // Best effort and self-terminating, so it is not a supervised actor.
    tokio::spawn(dstack::v1::attestation_v3::prewarm_collateral());

    // Restart loop protection: track timestamps of recent restarts.
    let mut restart_timestamps: Vec<std::time::Instant> = Vec::new();

    let mut server_error: Option<rocket::Error> = None;

    loop {
        let r = build_rocket(
            signer_pool.clone(),
            chain_config.clone(),
            cpu_monitor.clone(),
            views_facet_readiness.clone(),
            rate_limiter.clone(),
            stripe_state.clone(),
            internal_config.clone(),
            auth_resolver.clone(),
            ipfs_cache.clone(),
            cache_metadata_index.clone(),
            supported_languages.clone(),
        );

        let rocket = match r.ignite().await {
            Ok(rocket) => rocket,
            Err(e) => {
                tracing::error!("Failed to ignite Rocket: {e}. Exiting restart loop.");
                server_error = Some(e);
                break;
            }
        };
        let shutdown = rocket.shutdown();
        let mut server_handle = tokio::spawn(rocket.launch());

        tokio::select! {
            res = &mut server_handle => {
                match res {
                    Ok(Ok(_)) => tracing::info!("Server exited cleanly."),
                    Ok(Err(e)) => {
                        tracing::error!("Server exited with error: {e}");
                        server_error = Some(e);
                    }
                    Err(e) => {
                        // A panic in the Rocket task is fatal — exit non-zero so
                        // supervisors (systemd, k8s, etc.) detect the crash.
                        tracing::error!("Server task panicked: {e}. Exiting.");
                        std::process::exit(1);
                    }
                }
                break;
            }
            msg = restart_rx.recv() => {
                if msg.is_none() {
                    // All senders dropped, channel closed. Exit the loop.
                    tracing::warn!("Restart channel closed. Shutting down.");
                    shutdown.notify();
                    await_server_handle(server_handle, &mut server_error).await;
                    break;
                }

                restart_count += 1;
                let count = restart_count;
                let now = std::time::Instant::now();
                restart_timestamps.push(now);

                // Evict timestamps outside the window.
                restart_timestamps.retain(|ts| now.duration_since(*ts) < RESTART_WINDOW);

                tracing::info!(
                    restart_count = count,
                    restarts_in_window = restart_timestamps.len(),
                    "Restart signal received. Shutting down current instance..."
                );

                if restart_timestamps.len() as u64 > MAX_RESTARTS {
                    tracing::error!(
                        max = MAX_RESTARTS,
                        window_secs = RESTART_WINDOW.as_secs(),
                        "Restart loop protection triggered. Too many restarts. Exiting."
                    );
                    shutdown.notify();
                    await_server_handle(server_handle, &mut server_error).await;
                    break;
                }

                shutdown.notify();
                await_server_handle(server_handle, &mut server_error).await;
                tracing::info!(restart_count = count, "Restarting Rocket...");
            }
        }
    }

    #[cfg(feature = "otlp")]
    if let Some((tracing_provider, metrics_provider, logger_provider)) = _otlp_providers {
        if let Err(e) = tracing_provider.shutdown() {
            eprintln!("Failed to shutdown tracing provider: {e}");
        }
        if let Err(e) = metrics_provider.shutdown() {
            eprintln!("Failed to shutdown metrics provider: {e}");
        }
        if let Err(e) = logger_provider.shutdown() {
            eprintln!("Failed to shutdown logger provider: {e}");
        }
    }

    if let Some(e) = server_error {
        Err(e)
    } else {
        Ok(())
    }
}

/// Await the Rocket server task after a shutdown has been signalled.
///
/// A clean shutdown yields `Ok(Ok(()))`. An `Err` from Rocket is recorded in
/// `server_error` so `main()` returns it. A `JoinError` (panic) is fatal:
/// we exit non-zero so supervisors detect the crash rather than silently
/// looping on a broken Rocket.
async fn await_server_handle(
    server_handle: tokio::task::JoinHandle<Result<rocket::Rocket<rocket::Ignite>, rocket::Error>>,
    server_error: &mut Option<rocket::Error>,
) {
    match server_handle.await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            tracing::error!("Server exited with error during shutdown: {e}");
            *server_error = Some(e);
        }
        Err(e) => {
            tracing::error!("Server task panicked during shutdown: {e}. Exiting.");
            std::process::exit(1);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_rocket(
    signer_pool: Arc<lit_api_server::accounts::signer_pool::SignerPool>,
    chain_config: Arc<lit_api_server::accounts::chain_config::ChainConfig>,
    cpu_monitor: CpuOverloadMonitor,
    views_facet_readiness: accounts::ViewsFacetReadiness,
    rate_limiter: RateLimiter,
    stripe_state: Option<Arc<stripe::StripeState>>,
    internal_config: Option<Arc<internal::InternalConfig>>,
    auth_resolver: Arc<dyn lit_billing_core::billing_auth::AuthResolver>,
    ipfs_cache: Cache<String, Arc<String>>,
    cache_metadata_index: Arc<CacheMetadataIndex>,
    supported_languages: Arc<SupportedLanguages>,
) -> rocket::Rocket<rocket::Build> {
    let allowed_methods = HashSet::from([
        Method::from_str("Get").expect("Invalid method: Get"),
        Method::from_str("Options").expect("Invalid method: Options"),
        Method::from_str("Post").expect("Invalid method: Post"),
        Method::from_str("Patch").expect("Invalid method: Patch"),
    ]);

    // CORS: allow any origin, but NOT with credentials. rocket_cors reflects the
    // request Origin into `Access-Control-Allow-Origin`; pairing that reflection
    // with `Access-Control-Allow-Credentials: true` (the prior config) lets any
    // site make credentialed cross-origin requests. This API authenticates via
    // the `X-Api-Key` / `Authorization` headers, never cookies (no CookieJar
    // usage anywhere in the crate), so credential mode is unnecessary. Keeping it
    // off avoids the footgun should cookie auth ever be added (CPL-379 L2).
    let cors = rocket_cors::CorsOptions {
        allowed_origins: AllowedOrigins::all(),
        allowed_methods,
        allow_credentials: false,
        ..Default::default()
    }
    .to_cors()
    .expect("CORS failed to build");

    let (core_routes, openapi_spec) = core::v1::endpoints::routes_with_spec();

    let mut mounted_core_routes = core_routes.clone();
    for route in mounted_core_routes.iter_mut() {
        *route = route
            .clone()
            .map_base(|base| format!("/core/v1/{}", base))
            .expect("Failed to map base of a route.");
    }

    let metrics_fairings = lit_api_core::observability::MetricsFairings::new(mounted_core_routes);

    let mut r = rocket::build()
        .attach(observability::ObservabilityFairing::new())
        .attach(cors)
        .attach(metrics_fairings)
        // Settles the $0.01 management charge after (and only after) a
        // successful response — see guards/billing.rs.
        .attach(lit_api_server::core::v1::guards::billing::ManagementBillingFairing)
        // JSON error bodies instead of Rocket's default HTML pages.
        .register("/", lit_api_server::core::v1::catchers::catchers())
        .mount(
            "/",
            routes![openapi_json, openapi_json_redirect, swagger_ui_redirect],
        )
        .mount("/", core::v1::health::routes())
        .mount("/", routes![internal::routes::invalidate_balance_cache])
        .mount("/core/v1/", core_routes)
        .mount("/core/v1/", core::v1::health::routes())
        .mount(
            "/core/v1/swagger-ui/",
            make_swagger_ui(&SwaggerUIConfig {
                url: "/core/v1/openapi.json".to_owned(),
                ..Default::default()
            }),
        )
        .manage(ipfs_cache)
        .manage(cache_metadata_index)
        .manage(openapi_spec)
        .manage(default_http_client())
        .manage(GrpcClientPool::<tonic::transport::Channel>::new())
        .manage(signer_pool)
        .manage(chain_config)
        .manage(cpu_monitor)
        .manage(views_facet_readiness)
        .manage(rate_limiter)
        .manage(stripe_state)
        .manage(internal_config)
        .manage(auth_resolver)
        .manage(supported_languages)
        .manage(core::v1::health::LitActionsSocketPath(
            std::path::PathBuf::from(core::v1::health::LIT_ACTIONS_SOCKET),
        ));

    // /attestation at root — per Phala Get Attestation
    r = r
        .mount("/", dstack::v1::endpoints::attestation_routes())
        .mount("/dstack/v1/", dstack::v1::endpoints::routes());

    // Announces an origin's retirement in-band; off unless configured.
    if let Some(notice) = lit_api_server::sunset::SunsetFairing::from_env() {
        tracing::info!("origin sunset notice enabled: {notice:?}");
        r = r.attach(notice);
    }

    r
}

#[get("/core/v1/openapi.json")]
fn openapi_json(spec: &State<OpenApi>) -> Json<OpenApi> {
    let mut spec = spec.inner().clone();

    spec.servers.push(Server {
        url: "/core/v1/".to_string(),
        description: Some("Lit Protocol Express API (Core v1)".to_string()),
        ..Default::default()
    });

    Json(spec)
}

pub fn default_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(30)
        .build()
        .expect("Error building request client")
}

#[get("/openapi.json")]
fn openapi_json_redirect() -> Redirect {
    Redirect::permanent(uri!("/core/v1/openapi.json"))
}

#[get("/")]
fn swagger_ui_redirect() -> Redirect {
    Redirect::permanent(uri!("/core/v1/swagger-ui/"))
}
