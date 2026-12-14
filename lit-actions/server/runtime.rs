use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Once;
use std::sync::{Arc, LazyLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use deno_core::{JsRuntime, v8};

use crate::bundler;
use crate::cdn_module_loader::{CdnModuleLoader, LoadedModules, ModuleCache};
use crate::import_rewriter;
use crate::v8_code_cache::{SharedV8CodeCache, WorkerCodeCacheGate};
use deno_resolver::npm::{DenoInNpmPackageChecker, ManagedNpmResolver};
use deno_runtime::{
    BootstrapOptions, WorkerLogLevel,
    deno_fs::RealFs,
    deno_permissions::{Permissions, PermissionsContainer, PermissionsOptions},
    fmt_errors::format_js_error,
    permissions::RuntimePermissionDescriptorParser,
    tokio_util::create_and_run_current_thread,
    worker::{MainWorker, WorkerOptions, WorkerServiceOptions},
};
use indoc::formatdoc;
use ipfs_hasher::IpfsHasher;
use lit_actions_grpc::proto::{ExecuteJsRequest, ExecuteJsResponse};
use lit_observability::channels::TracedReceiver;
use lit_observability::logging::clear_task_request_context;
use sys_traits::impls::RealSys;
use tokio::sync::{mpsc, oneshot};
use tonic::Status;
use tracing::{debug, error, info_span, instrument};

include!(concat!(env!("OUT_DIR"), "/runtime_lazy_sources.rs"));

fn lit_actions_ops_extension() -> deno_core::Extension {
    let mut extension = lit_actions_ext::lit_actions::init();

    // The startup snapshot is built with the full Lit Actions extension. At
    // runtime, register only the Rust ops and middleware; re-providing the ESM
    // sources here would re-run side-effectful patch modules (for example the
    // fetch wrapper in 99_patches.js) on top of the snapshotted globals.
    extension.js_files = Cow::Borrowed(&[]);
    extension.esm_files = Cow::Borrowed(&[]);
    extension.lazy_loaded_js_files = Cow::Borrowed(&[]);
    extension.lazy_loaded_esm_files = Cow::Borrowed(&[]);
    extension.synthetic_esm_modules = Cow::Borrowed(&[]);
    extension.esm_entry_point = None;
    extension
}

// Same default limits as in lit-node's action client
const DEFAULT_TIMEOUT_MS: u64 = 1000 * 60 * 15; // 15 minutes
pub(crate) const DEFAULT_MEMORY_LIMIT_MB: usize = 64; // 64MB
// Hard ceilings for caller-supplied `timeout` / `memory_limit`. The proto
// types (`uint64 timeout`, `uint32 memory_limit`) let a client request values
// far larger than any host can honor: an effectively unbounded timeout pins a
// worker forever, and an oversized heap request outruns the near-heap OOM
// guard so the host OOM-killer takes down the runner (and any co-located
// lit_node) instead. See CPL-371.
const MAX_TIMEOUT_MS: u64 = 1000 * 60 * 150; // 150 minutes
pub(crate) const MAX_MEMORY_LIMIT_MB: usize = 2048; // 2GB

/// Resolve a caller-supplied execution timeout: fall back to the default when
/// unset, then clamp to `MAX_TIMEOUT_MS` (CPL-371).
fn clamp_timeout_ms(requested: Option<u64>) -> u64 {
    requested.unwrap_or(DEFAULT_TIMEOUT_MS).min(MAX_TIMEOUT_MS)
}

/// Resolve a caller-supplied heap limit: fall back to the default when unset,
/// then clamp to `MAX_MEMORY_LIMIT_MB` (CPL-371).
fn clamp_memory_limit_mb(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_MEMORY_LIMIT_MB)
        .min(MAX_MEMORY_LIMIT_MB)
}
const MEMORY_SAMPLE_INTERVAL_MS: u64 = 500; // 500ms
const EXECUTION_TERMINATED_ERROR: &str = "Uncaught Error: execution terminated";
const MAX_ACTION_CODE_CACHE_BYTES: usize = 100 * 1024 * 1024;
const ACTION_CODE_CACHE_TTL: Duration = Duration::from_secs(30 * 60);

// Permissions are identical for every execution (deny everything except outbound
// `fetch`), so we build the descriptor parser and the `Permissions` instance
// once and clone per execution instead of rebuilding them inside
// `build_worker_base`.
static PERMISSION_DESC_PARSER: LazyLock<Arc<RuntimePermissionDescriptorParser<RealSys>>> =
    LazyLock::new(|| Arc::new(RuntimePermissionDescriptorParser::new(RealSys)));

static BASE_PERMISSIONS: LazyLock<Permissions> = LazyLock::new(|| {
    let mut perms = Permissions::from_options(
        PERMISSION_DESC_PARSER.as_ref(),
        &PermissionsOptions {
            // Empty `allow_net` = allow all outbound hosts (so `fetch()` works),
            // but `deny_net` carves out internal address space that a malicious
            // action must never reach (loopback, RFC1918, link-local incl. cloud
            // metadata, …). Deny always wins over the allow-all grant. This only
            // catches *literal-IP* URLs; hostnames that resolve into that space
            // are handled by the egress-filtering DNS resolver wired in below.
            // See `egress` module (CPL-295).
            allow_net: Some(vec![]),
            deny_net: Some(crate::egress::effective_deny_net()),
            ..Default::default()
        },
    )
    .expect("valid permissions");
    // `deny_net`'s string parser (deno_permissions v0.107) cannot express IPv6
    // CIDR subnets, so literal IPv6-range URLs (fc00::/7 ULA incl. IMDSv6,
    // fe80::/10 link-local) would slip past the net permission built above and,
    // being literal IPs, never reach the DNS resolver either. Rebuild the `net`
    // permission with those ranges added as `Host::IpSubnet` deny descriptors
    // (F-01). Supersedes the `deny_net` above, which is retained so removing this
    // line degrades to IPv4-only filtering rather than allow-all.
    perms.net = crate::egress::base_net_permission();
    perms
});

pub(crate) type ActionCodeCache = Arc<RwLock<ActionCodeCacheState>>;

pub(crate) fn new_action_code_cache() -> ActionCodeCache {
    Arc::new(RwLock::new(ActionCodeCacheState::default()))
}

#[derive(Default)]
pub(crate) struct ActionCodeCacheState {
    entries: HashMap<String, ActionCodeCacheEntry>,
    total_bytes: usize,
}

struct ActionCodeCacheEntry {
    code: CachedActionCode,
    size_bytes: usize,
    expires_at: Instant,
}

struct ActionCodePrepareContext<'a> {
    client: &'a Arc<reqwest::Client>,
    integrity: &'a Arc<RwLock<HashMap<String, String>>>,
    strict_imports: bool,
    lockfile_path: &'a Option<PathBuf>,
    module_cache: &'a ModuleCache,
}

impl ActionCodeCacheState {
    fn get(&self, action_ipfs_id: &str, now: Instant) -> Option<CachedActionCode> {
        let entry = self.entries.get(action_ipfs_id)?;
        if entry.expires_at <= now {
            return None;
        }
        Some(entry.code.clone())
    }

    fn insert(&mut self, action_ipfs_id: String, code: CachedActionCode, now: Instant) -> bool {
        self.purge_expired(now);

        let size_bytes =
            action_code_cache_entry_size(&action_ipfs_id, action_ipfs_id.capacity(), &code);
        if size_bytes > MAX_ACTION_CODE_CACHE_BYTES {
            return false;
        }

        if let Some(old_entry) = self.entries.remove(&action_ipfs_id) {
            self.total_bytes = self.total_bytes.saturating_sub(old_entry.size_bytes);
        }

        if self.total_bytes + size_bytes > MAX_ACTION_CODE_CACHE_BYTES {
            return false;
        }

        self.total_bytes += size_bytes;
        self.entries.insert(
            action_ipfs_id,
            ActionCodeCacheEntry {
                code,
                size_bytes,
                expires_at: now + ACTION_CODE_CACHE_TTL,
            },
        );
        true
    }

    fn purge_expired(&mut self, now: Instant) {
        let expired_keys: Vec<String> = self
            .entries
            .iter()
            .filter_map(|(key, entry)| {
                if entry.expires_at <= now {
                    Some(key.clone())
                } else {
                    None
                }
            })
            .collect();

        for key in expired_keys {
            if let Some(entry) = self.entries.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.size_bytes);
            }
        }
    }

    fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

fn action_code_cache_entry_size(
    action_ipfs_id: &str,
    action_ipfs_id_capacity: usize,
    code: &CachedActionCode,
) -> usize {
    size_of::<ActionCodeCacheEntry>()
        + size_of::<String>()
        + action_ipfs_id_capacity.max(action_ipfs_id.len())
        + code.allocated_bytes()
}

#[derive(Clone, Debug)]
pub(crate) struct CachedActionCode {
    /// Fully self-contained JavaScript. When the user had static imports, this
    /// is the `swc_bundler` output with every transitive CDN dependency inlined
    /// and static ESM `import` / `export` syntax removed. User-authored dynamic
    /// `import()` expressions are not transformed by bundling, are unsupported,
    /// and may still appear in untouched user code (failing later at runtime).
    /// Params are wrapped around this at execute-time (never cached).
    code: String,
    /// URL→hash of every module the bundler fetched while producing `code`.
    /// Replayed into the per-execution `LoadedModules` tracker on cache hit so
    /// billing / `showImportDetails()` sees the same set as on a cache miss.
    loaded_modules: Vec<(String, String)>,
}

impl CachedActionCode {
    fn allocated_bytes(&self) -> usize {
        self.code.capacity()
            + self.loaded_modules.capacity() * size_of::<(String, String)>()
            + self
                .loaded_modules
                .iter()
                .map(|(url, hash)| url.capacity() + hash.capacity())
                .sum::<usize>()
    }

    // NB: js_params are NOT baked in here — they are injected separately as the
    // `globalThis.__litJsParams` global (see `inject_params_globals`). Keeping
    // them out makes this source stable per bundled action, so the
    // eval-context code cache keys/compiles correctly across requests instead
    // of crossing one request's params into another's execution.
    fn to_executable_code(&self) -> String {
        executable_action_source(&self.code)
    }
}

/// The exact source text compiled for an action whose bundled code is `code`.
pub fn executable_action_source(code: &str) -> String {
    format!(
        "
        {code}
        ;
        (async () => {{
        const params = globalThis.__litJsParams;
        const data = await main(params);
        if (typeof data !== \"undefined\") {{
          LitActions.setResponse( {{ response: data }} );
        }}
        }})();",
    )
}

#[derive(Debug, Copy, Clone, PartialEq)]
enum ExecutionResult {
    Complete,
    Timeout,
    OutOfMemory,
}

/// State shared across all worker constructions in a single process.
/// Built once at server startup; cloned cheaply via `Arc` clone of fields.
#[derive(Clone)]
pub(crate) struct PoolSharedState {
    pub integrity_manifest: Arc<RwLock<HashMap<String, String>>>,
    pub strict_imports: bool,
    pub module_cache: ModuleCache,
    pub lockfile_path: Option<PathBuf>,
    pub http_client: Arc<reqwest::Client>,
    /// Heap limit in MB. Pool workers always use `DEFAULT_MEMORY_LIMIT_MB`;
    /// the legacy cold path uses whatever the caller specified.
    pub memory_limit_mb: usize,
    /// Shared V8 code cache. Each `MainWorker` reaches it only through its own
    /// `WorkerCodeCacheGate` (see `build_worker_base`). Pool and legacy paths
    /// share the same cache, so a hit warmed by either path benefits the other.
    pub v8_code_cache: SharedV8CodeCache,
}

/// A `MainWorker` that has been bootstrapped from the V8 snapshot but has
/// not yet had any per-request JS injected. Carries the `LoadedModules`
/// handle that was wired into its `CdnModuleLoader`; the same handle is
/// later inserted into `op_state` so billing sees a single source of truth.
///
/// `PreparedWorker` is consumed by value in `execute_with_worker` to enforce
/// one-shot lifecycle at the type level: the worker cannot be reused after
/// a single execution.
pub(crate) struct PreparedWorker {
    pub worker: MainWorker,
    pub loaded_modules: LoadedModules,
    /// This worker's handle on the shared V8 code cache; closed until
    /// `execute_with_worker` arms it for the action source.
    pub code_cache_gate: Arc<WorkerCodeCacheGate>,
}

#[cfg(test)]
impl PreparedWorker {
    pub(crate) fn loaded_modules_for_test(&self) -> LoadedModules {
        self.loaded_modules.clone()
    }
}

static RUNTIME_SNAPSHOT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/RUNTIME_SNAPSHOT.bin"));

fn deno_isolate_init() -> Option<&'static [u8]> {
    debug!("Deno isolate init with snapshots.");
    Some(RUNTIME_SNAPSHOT)
}

/// Compute the IPFS CID for a Lit Action's source. This is the action's
/// canonical content identity: it keys the action-code cache and names the
/// op_eval_context specifier. Exposed for tests that assert on the specifier
/// (it appears in user-facing stack traces).
pub fn get_lit_action_ipfs_id(code: &str) -> String {
    let ipfs_hasher = IpfsHasher::default();
    ipfs_hasher.compute(code.as_bytes())
}

fn record_loaded_modules(loaded_modules: &LoadedModules, cached_code: &CachedActionCode) {
    if let Ok(mut modules) = loaded_modules.0.write() {
        for (url, hash) in &cached_code.loaded_modules {
            if !modules.iter().any(|m| &m.url == url) {
                modules.push(crate::cdn_module_loader::LoadedModuleInfo {
                    url: url.clone(),
                    hash: hash.clone(),
                });
            }
        }
    }
}

async fn prepare_action_code(
    code: &str,
    context: &ActionCodePrepareContext<'_>,
) -> Result<CachedActionCode> {
    // Detect the user's static imports. If there are none AND no `import(`
    // substring is present, the raw code is already executable as a script.
    // Otherwise, hand off to the pre-execution bundler, which inlines every
    // CDN dep into the entry source so the cached form contains no `import`
    // call of any kind — eliminating Deno's `resolve`/`load` pipeline from
    // the hot path (CPL-262).
    //
    // The `import(` substring check is intentionally permissive — false
    // positives (e.g. the literal text inside a string or comment) just route
    // through the bundler, which is harmless. The bundler then parses the
    // source with SWC and either inlines literal `import("...")` calls or
    // surfaces a clear error for non-literal dynamic imports.
    //
    // `rewrite_imports` is used only to seed the static-import dep walk; the
    // bundler consumes the **original** code (with imports intact) so SWC can
    // map each imported binding to its inlined definition.
    let import_rewriter::RewriteResult { imports, .. } = import_rewriter::rewrite_imports(code);

    if imports.is_empty() && !code.contains("import(") {
        return Ok(CachedActionCode {
            code: code.to_string(),
            loaded_modules: Vec::new(),
        });
    }

    let bundle_loader = CdnModuleLoader::with_options(
        context.integrity.clone(),
        context.strict_imports,
        context.module_cache.clone(),
        context.lockfile_path.clone(),
        Some(context.client.clone()),
        LoadedModules::default(),
    );
    let bundled = bundler::bundle_user_code(code, &imports, &bundle_loader)
        .await
        .map_err(|e| anyhow!("Failed to bundle CDN imports: {e}"))?;

    // Snapshot the modules the bundler fetched, so cache hits can replay
    // them into the per-execution LoadedModules handle for billing.
    let loaded_modules = bundle_loader
        .loaded_modules()
        .0
        .read()
        .map(|m| {
            m.iter()
                .map(|info| (info.url.clone(), info.hash.clone()))
                .collect()
        })
        .unwrap_or_default();

    Ok(CachedActionCode {
        code: bundled,
        loaded_modules,
    })
}

async fn get_or_prepare_action_code(
    code: &str,
    action_ipfs_id: &str,
    action_code_cache: &ActionCodeCache,
    prepare_context: &ActionCodePrepareContext<'_>,
) -> Result<CachedActionCode> {
    let now = Instant::now();
    if let Ok(cache) = action_code_cache.read()
        && let Some(cached_code) = cache.get(action_ipfs_id, now)
    {
        debug!(action_ipfs_id, "action code loaded from cache");
        return Ok(cached_code.clone());
    }

    let prepared_code = prepare_action_code(code, prepare_context).await?;

    if let Ok(mut cache) = action_code_cache.write() {
        if let Some(cached_code) = cache.get(action_ipfs_id, now) {
            return Ok(cached_code.clone());
        }

        if cache.insert(action_ipfs_id.to_string(), prepared_code.clone(), now) {
            debug!(
                action_ipfs_id,
                allocated_bytes = prepared_code.allocated_bytes(),
                ttl_seconds = ACTION_CODE_CACHE_TTL.as_secs(),
                "action code cached for future requests",
            );
        } else {
            debug!(
                action_ipfs_id,
                cache_bytes = cache.total_bytes(),
                allocated_bytes = prepared_code.allocated_bytes(),
                max_cache = MAX_ACTION_CODE_CACHE_BYTES,
                "action code cache full, skipping cache insertion"
            );
        }
    }

    Ok(prepared_code)
}

/// Bound pre-execution bundling to the request's shared wall-clock budget. The
/// V8 timeout controller can only `terminate_execution` on the isolate; it
/// cannot touch the Rust-side CDN fetch / SWC work driven by `fut`, so without
/// this deadline a slow or hostile dep graph pins a worker for up to
/// `MAX_TIMEOUT_MS` of unbilled wall-clock before execution (and its usage
/// ticks) ever begin (CPL-372).
///
/// `deadline` is anchored to the same instant the controller thread's clock
/// starts, so bundling and execution draw from one end-to-end budget rather
/// than each getting a fresh `timeout_ms`. `timeout_ms` is passed only to
/// phrase the error message.
///
/// On expiry the bundling future is dropped, which cancels the in-flight async
/// CDN dependency walk — the fetch-timeout amplification this fix targets. The
/// final SWC pass runs on `tokio::task::spawn_blocking`, so dropping the future
/// stops awaiting its join handle but does not interrupt an SWC pass already
/// underway; that pass is CPU-bound and self-terminating rather than the
/// unbounded-wait vector. Either way the caller sees the same
/// `deadline_exceeded` status an over-long execution would produce.
async fn prepare_action_code_within_deadline(
    deadline: tokio::time::Instant,
    timeout_ms: u64,
    fut: impl std::future::Future<Output = Result<CachedActionCode>>,
) -> Result<CachedActionCode> {
    match tokio::time::timeout_at(deadline, fut).await {
        Ok(result) => result,
        Err(_) => bail!(Status::deadline_exceeded(format!(
            "Bundling your function's imports exceeded the maximum runtime of {timeout_ms}ms and was terminated."
        ))),
    }
}

/// Build a `MainWorker` from the V8 snapshot. Warm-time safe: does no JS
/// injection, so it can run off the request path before `auth_context` and
/// `http_headers` are known. The single `LoadedModules` handle wired into
/// the `CdnModuleLoader` is also returned on the `PreparedWorker`, so the
/// caller can insert the same `Arc` into `op_state` later.
#[instrument(skip_all, err)]
pub(crate) fn build_worker_base(shared: &PoolSharedState) -> Result<PreparedWorker> {
    let loaded_modules = LoadedModules::default();
    let module_loader: Rc<dyn deno_core::ModuleLoader> = Rc::new(CdnModuleLoader::with_options(
        shared.integrity_manifest.clone(),
        shared.strict_imports,
        shared.module_cache.clone(),
        shared.lockfile_path.clone(),
        Some(shared.http_client.clone()),
        loaded_modules.clone(),
    ));

    // The worker never gets the shared cache itself: Deno consults whatever is
    // wired in here for every eval-context compile, including ones action code
    // can trigger with its own specifier and source.
    let code_cache_gate = Arc::new(WorkerCodeCacheGate::new(shared.v8_code_cache.clone()));

    let options = WorkerOptions {
        bootstrap: BootstrapOptions {
            cpu_count: 1,
            log_level: WorkerLogLevel::Info,
            user_agent: "lit_protocol_node".to_string(),
            ..Default::default()
        },
        extensions: vec![lit_actions_ops_extension()],
        startup_snapshot: deno_isolate_init(),
        residual_lazy_js_sources: RESIDUAL_LAZY_JS_SOURCES,
        residual_lazy_esm_sources: RESIDUAL_LAZY_ESM_SOURCES,
        skip_op_registration: false,
        create_params: Some(
            v8::CreateParams::default().heap_limits(0, shared.memory_limit_mb * 1024 * 1024),
        ),
        unsafely_ignore_certificate_errors: None,
        seed: None,
        create_web_worker_cb: Arc::new(|_| {
            unreachable!("Worker is deleted from globalThis in LitNamespace.js")
        }),
        format_js_error_fn: Some(Arc::new(|error| format_js_error(error, None))),
        should_break_on_first_statement: false,
        should_wait_for_inspector_session: false,
        trace_ops: None,
        cache_storage_dir: None,
        origin_storage_dir: None,
        stdio: Default::default(),
        enable_stack_trace_arg_in_ops: false,
        ..Default::default()
    };

    // Deny everything except for network access, e.g. via fetch(). The parser
    // and the base `Permissions` instance are identical per execution, so we
    // keep them in `LazyLock`s and clone the struct (cheap — it's a few
    // `UnaryPermission` fields) instead of rebuilding via `from_options` each
    // time.
    let desc_parser = Arc::clone(&PERMISSION_DESC_PARSER);
    let perms = BASE_PERMISSIONS.clone();

    let services =
        WorkerServiceOptions::<DenoInNpmPackageChecker, ManagedNpmResolver<RealSys>, RealSys> {
            blob_store: Default::default(),
            broadcast_channel: Default::default(),
            deno_rt_native_addon_loader: Default::default(),
            feature_checker: Default::default(),
            fs: Arc::new(RealFs),
            module_loader,
            node_services: Default::default(),
            npm_process_state_provider: Default::default(),
            permissions: PermissionsContainer::new(desc_parser, perms),
            root_cert_store_provider: Default::default(),
            // Resolve user `fetch()` hostnames through a filter that drops any
            // address in internal space, so a hostname (or DNS-rebinding answer)
            // pointing at loopback/RFC1918/link-local cannot be reached even
            // though `deny_net` only inspects the URL host string (CPL-295).
            fetch_dns_resolver: crate::egress::egress_filtered_resolver(),
            shared_array_buffer_store: Default::default(),
            compiled_wasm_module_store: Default::default(),
            v8_code_cache: Some(code_cache_gate.clone()),
            bundle_provider: Default::default(),
        };

    let main_module =
        deno_core::resolve_url_or_path("./$lit$actions.js", Path::new(env!("CARGO_MANIFEST_DIR")))?;
    let worker = MainWorker::bootstrap_from_options(&main_module, services, options);

    Ok(PreparedWorker {
        worker,
        loaded_modules,
        code_cache_gate,
    })
}

/// Inject `LitNamespace.js` (LitActions / LitAuth / LitHeaders globals).
/// Request-time only: needs `auth_context` and `http_headers`. Runs BEFORE
/// `PatchDeno.js` so it can rely on the unmodified `Deno` namespace if needed.
pub(crate) fn inject_lit_namespace(
    worker: &mut MainWorker,
    auth_context: &Option<serde_json::Value>,
    http_headers: &BTreeMap<String, String>,
) -> Result<()> {
    let _span = info_span!("LitNamespace.js").entered();

    // Request headers can carry user secrets: redact by default (CPL-369).
    if lit_observability::sensitive_logging_enabled() {
        debug!("Populating LitHeaders: {http_headers:?}");
    } else {
        debug!(
            "Populating LitHeaders: <redacted> ({} headers)",
            http_headers.len()
        );
    }

    // NB: globalThis.LitActions is already part of the V8 snapshot
    let mut code = formatdoc! {r#"
        "use strict";
        (function (actions, auth, headers) {{
            const {{ freeze }} = Object;
            const readOnly = value => ({{ value, enumerable: true, writable: false, configurable: false }});

            Object.defineProperties(globalThis, {{
                LitActions: readOnly(freeze(actions)),
                LitAuth: readOnly(freeze(auth)),
                LitHeaders: readOnly(headers),
            }});

            Object.defineProperty(globalThis, "Lit", readOnly(freeze({{
                Actions: LitActions,
                Auth: LitAuth,
                Headers: LitHeaders,
            }})));
        }})(LitActions, {auth}, new Headers({headers}));
        "#,
        auth = if let Some(ctx) = auth_context {
            serde_json::to_string(ctx).context("Could not serialize auth_context")?
        } else {
            "{}".to_string()
        },
        headers = serde_json::to_string(http_headers).context("Could not serialize HTTP headers")?
    };

    // Remove LitTest from non-debug builds
    if !cfg!(debug_assertions) {
        code.push_str("delete globalThis.LitTest;\n");
    }

    worker
        .execute_script("LitNamespace.js", code.into())
        .context("Error populating Lit namespace")?;

    Ok(())
}

/// Strip privileged `Deno.*` surface and disable `Worker`. Must run AFTER
/// `inject_lit_namespace` to preserve today's bootstrap order.
fn execute_patch_deno(worker: &mut MainWorker) -> Result<()> {
    let _span = info_span!("PatchDeno.js").entered();

    // `Deno.createHttpClient` / `Deno.HttpClient` are deleted for egress safety:
    // a custom client built through `op_fetch_custom_client` is created with
    // `dns_resolver: dns::Resolver::default()` (plain getaddrinfo) in
    // deno_fetch 0.272, so it bypasses the `fetch_dns_resolver` egress filter
    // wired up in `WorkerServiceOptions` (see egress.rs / CPL-295). With no way
    // to construct an `HttpClient`, the `{ client }` option of `fetch()` /
    // `WebSocket` cannot reach the unfiltered DNS path (the fetch wrapper in
    // 99_patches.js also strips `client` as defense in depth). These live in the
    // stable `Deno` namespace, so there is no feature flag to disable them.
    let code = formatdoc! {r#"
        "use strict";
        delete Deno.build;
        delete Deno.permissions;
        delete Deno.version;
        delete Deno.createHttpClient;
        delete Deno.HttpClient;
        delete globalThis.Worker;
        // The pinned runtime exposes core.evalContext through this symbol.
        // Remove the symbol-keyed property too: hiding only its public name
        // still permits discovery through Reflect.ownKeys.
        // Strict deletion failures must abort bootstrap before user code runs.
        {{
            const internal = Deno.internal;
            if (typeof internal !== "symbol") {{
                throw new Error("Unexpected Deno internal symbol");
            }}
            delete Deno[internal];
            delete Deno.internal;
            if (internal in Deno || "internal" in Deno) {{
                throw new Error("Deno internals remain reachable");
            }}
        }}
    "#};

    worker
        .execute_script("PatchDeno.js", code.into())
        .context("Error patching Deno runtime")?;

    Ok(())
}

/// Inject the caller-supplied js_params as a single global, `__litJsParams`,
/// which the per-execution wrapper (see `to_executable_code`) reads and passes
/// to `main(params)`. Injected via `execute_script` so it is NOT part of the
/// source compiled through the eval-context code cache.
///
/// When js_params is absent we still define the global as `null` (not leave it
/// `undefined`): the previous code path serialized `Value::Null` into the
/// wrapper, so actions that branch on `params === null` for the no-params case
/// keep working.
fn inject_params_globals(
    worker: &mut MainWorker,
    globals_to_inject: &Option<serde_json::Value>,
) -> Result<()> {
    // Omitted js_params => inject `null`, matching the pre-change `main(null)`
    // semantics rather than handing user code `undefined`.
    let null = serde_json::Value::Null;
    let params = globals_to_inject.as_ref().unwrap_or(&null);

    let _span = info_span!("Params.js").entered();

    // js_params is the documented place for customer secrets: redact by
    // default (CPL-369).
    if lit_observability::sensitive_logging_enabled() {
        debug!("Injecting js_params global: {params:?}");
    } else {
        debug!("Injecting js_params global: <redacted>");
    }

    // Bind the whole params object to a single internal global. JSON is a
    // valid JS expression, so this is a literal assignment (no parsing of
    // untrusted code — `params` came from serde_json, not the caller's source).
    let code = formatdoc! {r#"
        "use strict";
        globalThis.__litJsParams = {params};
    "#};

    worker
        .execute_script("Params.js", code.into())
        .context("Error injecting js_params global")?;

    Ok(())
}

// NB: Due to the new PKU feature introduced in V8 11.6, we need to init the V8
// platform on the parent thread that will spawn V8 isolates (in main.rs).
// See https://github.com/denoland/deno/blob/v1.43/cli/main.rs
#[instrument(skip_all)]
pub fn init_v8() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    // Tigthen up V8 security while sacrificing performance
    // To get a list of supported flags: deno run --v8-flags=-help
    let unknown_flags = &deno_core::v8_set_flags(vec![
        "UNUSED_BUT_NECESSARY_ARG0".into(), // See https://github.com/denoland/deno/blob/v1.37/cli/util/v8.rs#L17
        "--disallow-code-generation-from-strings".into(), // Disallow eval and friends
        "--memory-protection-keys".into(),  // Protect code memory with PKU if available
        "--clear-free-memory".into(),       // Initialize free memory with 0
    ])[1..];
    assert_eq!(
        unknown_flags,
        Vec::<String>::new(),
        "unknown V8 flags specified"
    );

    JsRuntime::init_platform(None);
}

/// Legacy cold path: build a one-off `PoolSharedState` with the caller's
/// `memory_limit_mb`, bootstrap a fresh `MainWorker`, inject per-request
/// state, and execute.
///
/// Pool path callers (see `worker_pool::WorkerPool`) instead call
/// `build_worker_base` once at warm-time, then `inject_lit_namespace` +
/// `execute_with_worker` per request against a pre-warmed `PreparedWorker`.
// NOTE: no `err` — the error carries whatever the action threw, which may
// include caller secrets. It goes back to the caller, not onto the span.
#[allow(clippy::too_many_arguments)]
#[instrument(skip_all)]
pub(crate) async fn execute_js(
    code: String,
    js_params: Option<serde_json::Value>,
    auth_context: Option<serde_json::Value>,
    http_headers: BTreeMap<String, String>,
    timeout_ms: Option<u64>,
    memory_limit_mb: Option<usize>,
    outbound_tx: flume::Sender<tonic::Result<ExecuteJsResponse>>,
    inbound_rx: TracedReceiver<ExecuteJsRequest>,
    is_test_server: bool,
    integrity_manifest: Arc<RwLock<HashMap<String, String>>>,
    strict_imports: bool,
    module_cache: ModuleCache,
    action_code_cache: ActionCodeCache,
    v8_code_cache: SharedV8CodeCache,
    lockfile_path: Option<PathBuf>,
    http_client: Arc<reqwest::Client>,
) -> Result<()> {
    // Fast path to do nothing, allowing us to benchmark with and without Deno involved
    if code.is_empty() || code.bytes().all(|b| b.is_ascii_whitespace()) {
        return Ok(());
    }

    // Don't output ANSI escape sequences, e.g. when formatting JS errors
    static COLOR_INIT: Once = Once::new();
    COLOR_INIT.call_once(|| deno_runtime::colors::set_use_color(false));

    let shared = Arc::new(PoolSharedState {
        integrity_manifest,
        strict_imports,
        module_cache,
        lockfile_path,
        http_client,
        memory_limit_mb: clamp_memory_limit_mb(memory_limit_mb),
        v8_code_cache,
    });

    let prepared = build_worker_base(&shared)
        .context("Error building main worker")
        .map_err(|e| anyhow!("{e:#}"))?; // Ensure to keep context when downcasting JS errors later

    execute_with_worker(
        prepared,
        shared,
        code,
        js_params,
        auth_context,
        http_headers,
        timeout_ms,
        outbound_tx,
        inbound_rx,
        is_test_server,
        action_code_cache,
    )
    .await
}

/// Run a single request against an already-bootstrapped `PreparedWorker`.
/// Consumes `prepared` by value to enforce one-shot lifecycle: the worker
/// is dropped when this function returns. Owns everything from the post-
/// bootstrap body of the original `execute_js`: `PatchDeno.js`, op-state
/// wiring, controller thread, near-heap callback, resource-usage polling,
/// action code cache lookup, user code execution, termination select loop,
/// and final `clear_task_request_context`.
// NOTE: no `err` — the error carries whatever the action threw, which may
// include caller secrets. It goes back to the caller, not onto the span.
#[allow(clippy::too_many_arguments)]
#[instrument(skip_all)]
pub(crate) async fn execute_with_worker(
    prepared: PreparedWorker,
    shared: Arc<PoolSharedState>,
    code: String,
    js_params: Option<serde_json::Value>,
    auth_context: Option<serde_json::Value>,
    http_headers: BTreeMap<String, String>,
    timeout_ms: Option<u64>,
    outbound_tx: flume::Sender<tonic::Result<ExecuteJsResponse>>,
    inbound_rx: TracedReceiver<ExecuteJsRequest>,
    is_test_server: bool,
    action_code_cache: ActionCodeCache,
) -> Result<()> {
    let result = execute_with_worker_inner(
        prepared,
        shared,
        code,
        js_params,
        auth_context,
        http_headers,
        timeout_ms,
        outbound_tx,
        inbound_rx,
        is_test_server,
        action_code_cache,
    )
    .await;

    // Always clear request context at the end of a request. The pool
    // worker thread is reused for refill state machinery before being
    // dropped; the legacy thread is also reused by the OS thread pool
    // implicitly. Either way, leaving stale tracing fields would leak
    // request_id / correlation_id into unrelated spans.
    clear_task_request_context();

    result
}

#[allow(clippy::too_many_arguments)]
async fn execute_with_worker_inner(
    prepared: PreparedWorker,
    shared: Arc<PoolSharedState>,
    code: String,
    js_params: Option<serde_json::Value>,
    auth_context: Option<serde_json::Value>,
    http_headers: BTreeMap<String, String>,
    timeout_ms: Option<u64>,
    outbound_tx: flume::Sender<tonic::Result<ExecuteJsResponse>>,
    inbound_rx: TracedReceiver<ExecuteJsRequest>,
    is_test_server: bool,
    action_code_cache: ActionCodeCache,
) -> Result<()> {
    let PreparedWorker {
        mut worker,
        loaded_modules,
        code_cache_gate,
    } = prepared;

    let timeout_ms = clamp_timeout_ms(timeout_ms);
    let memory_limit_mb = shared.memory_limit_mb;

    // Check the action code cache early so we can skip prepare_action_code
    // on cache hit (the real performance win). We always use CdnModuleLoader
    // regardless of cache hit/miss so that runtime dynamic imports (e.g.
    // `await import("zod@3.22.4")`) continue to work even for cached actions.
    let action_ipfs_id = get_lit_action_ipfs_id(&code);
    let now = Instant::now();
    let cached_code = action_code_cache
        .read()
        .ok()
        .and_then(|cache| cache.get(&action_ipfs_id, now));

    if cached_code.is_some() {
        debug!(action_ipfs_id, "action code cache hit");
    }

    let op_state = worker.js_runtime.op_state();
    {
        // scope the borrow
        let mut state = op_state.borrow_mut();
        state.put(outbound_tx);
        state.put(inbound_rx);
        state.put(loaded_modules.clone());
        // Cap concurrent native buffering by `op_lit_proxied_fetch` to the
        // isolate's memory budget (CPL-373): each in-flight proxied fetch can
        // hold up to 10 MiB off-heap, invisible to the heap-limit OOM guard.
        state.put(
            lit_actions_ext::bindings::ProxiedFetchLimiter::for_memory_budget_mb(memory_limit_mb),
        );
        drop(state);
    }

    let (halt_isolate_tx, mut halt_isolate_rx) = oneshot::channel::<ExecutionResult>();
    let (memory_limit_tx, memory_limit_rx) = mpsc::unbounded_channel::<usize>();

    // Anchor the request's wall-clock budget here, alongside the controller
    // thread that enforces it for the isolate. Pre-execution bundling reuses
    // this same absolute deadline (see prepare_action_code_within_deadline), so
    // bundling and execution share one end-to-end budget instead of each
    // getting a fresh timeout_ms (CPL-372).
    let request_deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);

    start_controller_thread(
        &mut worker.js_runtime,
        timeout_ms,
        memory_limit_rx,
        halt_isolate_tx,
    );

    // Terminate isolate when approaching memory limit
    worker
        .js_runtime
        .add_near_heap_limit_callback(move |current_limit, _initial_limit| {
            let _ = memory_limit_tx.send(current_limit);
            current_limit * 2
        });

    // Materialize the per-request Lit namespace globals AFTER the controller
    // thread and near-heap-limit callback above. auth_context and http_headers
    // are caller-supplied and may be multi-MB; serializing them into V8 must be
    // subject to the same timeout/OOM guards as user code so an oversized blob
    // surfaces as a resource-exhausted error instead of a hard V8
    // FatalProcessOutOfMemory abort (F-008).
    inject_lit_namespace(&mut worker, &auth_context, &http_headers)?;

    // PatchDeno.js must run AFTER LitNamespace.js to preserve the original
    // bootstrap order.
    execute_patch_deno(&mut worker)?;

    // Inject the caller's js_params as a single global (`__litJsParams`), via
    // execute_script — which deliberately bypasses the eval-context code cache.
    // This keeps js_params OUT of the source that flows through
    // `op_eval_context`/`SharedV8CodeCache`, so the cached/compiled form is the
    // stable, param-free bundled action code. Baking params into that source
    // (the previous behavior) was unsafe: Deno's `op_eval_context` computes the
    // same `source_hash` for different sources of equal length, so the code
    // cache returned a *different* request's compiled bytecode — crossing
    // js_params between executions (see CPL / the mpc-signing investigation).
    //
    // Must run AFTER the controller thread and near-heap-limit callback above:
    // materializing a large params object into V8 is subject to the same
    // timeout/OOM guards as user code, so an oversized params blob surfaces as
    // a normal resource-exhausted/timeout error instead of a hard V8 abort.
    inject_params_globals(&mut worker, &js_params)?;

    let mut interval = tokio::time::interval(Duration::from_millis(MEMORY_SAMPLE_INTERVAL_MS));

    // we try to take a sample prior to event starting execution to get a baseline to charge - if the action is fast enough, we'll never get a tick !
    update_resource_usage(
        &mut worker.js_runtime,
        tokio::time::Instant::now(),
        is_test_server,
    )
    .await?;

    // js_params were already injected as the `__litJsParams` global (see
    // `inject_params_globals` above); they are intentionally NOT part of the
    // cached/compiled source below.

    // The bundled JS is cached and stable across invocations. On cache hit we
    // reuse the prepared form; on miss we prepare it (bundle CDN deps, snapshot
    // loaded modules, cache the result).
    let cached_code = if let Some(cached) = cached_code {
        cached
    } else {
        let prepare_context = ActionCodePrepareContext {
            client: &shared.http_client,
            integrity: &shared.integrity_manifest,
            strict_imports: shared.strict_imports,
            lockfile_path: &shared.lockfile_path,
            module_cache: &shared.module_cache,
        };
        // Pre-execution bundling (CDN fetch + SWC) runs on the Rust side, out of
        // reach of the V8 timeout controller: `terminate_execution` interrupts
        // the isolate, not an in-flight reqwest `.await`. A cold action importing
        // a wide/deep graph of slow or nonexistent packages could otherwise pin a
        // worker for up to ~MAX_TIMEOUT_MS of wall-clock that starts *before* any
        // usage ticks are charged (CPL-372). Bound it to `request_deadline`, the
        // shared budget anchored at controller start above.
        prepare_action_code_within_deadline(
            request_deadline,
            timeout_ms,
            get_or_prepare_action_code(
                &code,
                &action_ipfs_id,
                &action_code_cache,
                &prepare_context,
            ),
        )
        .await?
    };
    record_loaded_modules(&loaded_modules, &cached_code);
    let user_code = cached_code.to_executable_code();

    // Route user code through op_eval_context (via the __litEvalCached helper
    // baked into 99_patches.js) so Deno's `eval_context_code_cache_cbs` —
    // wired to our SharedV8CodeCache — gets to see the source. execute_script
    // bypasses that cache entirely, forcing V8 to reparse and recompile the
    // bundled action on every request. The outer stub still parses per
    // execution, but its body is one string literal, so V8 only pays for
    // source-string scanning rather than compiling the bundled action body
    // (CPL-264).
    //
    // The specifier names the action (its IPFS id) for stack traces. It is not
    // what identifies the cached bytecode: the cache is keyed on a SHA-256 of
    // this exact source, computed here, and is only open for this one compile
    // (see `WorkerCodeCacheGate`). Nothing action code compiles later — under
    // this specifier or any other — can read or replace a cache entry.
    let user_code_literal =
        serde_json::to_string(&user_code).context("Could not serialize user code for eval stub")?;
    let specifier = format!("file:///user_provided_script_{action_ipfs_id}.js");
    let specifier_literal = serde_json::to_string(&specifier)
        .context("Could not serialize eval specifier for eval stub")?;
    let stub = format!("__litEvalCached({user_code_literal}, {specifier_literal});");

    code_cache_gate.arm(&specifier, &user_code);
    let stub_result = worker
        .js_runtime
        .execute_script("<user_provided_script>", stub);
    // Already closed by the compile it was armed for; this covers a compile
    // that never got that far.
    code_cache_gate.close();

    if let Err(e) = stub_result {
        // Delay error handling if the controller has terminated the isolate,
        // in which case halt_isolate_rx will tell the reason.
        if e.to_string() != EXECUTION_TERMINATED_ERROR {
            bail!(e);
        }
    };

    loop {
        tokio::select! {
            biased;

            execution_result = &mut halt_isolate_rx => {
                break match execution_result {
                    Ok(ExecutionResult::Complete) => Ok(()),
                    Ok(ExecutionResult::Timeout) => bail!(Status::deadline_exceeded(format!("Your function exceeded the maximum runtime of {timeout_ms}ms and was terminated."))),
                    Ok(ExecutionResult::OutOfMemory) => bail!(Status::resource_exhausted(format!("Your function exceeded the maximum memory of {memory_limit_mb} MB and was terminated."))),
                    Err(e) => Err(e),
                }
            }

            event_loop_result = worker.run_event_loop(false) => {
                match event_loop_result {
                    Ok(()) => break Ok(()),
                    // Despite biased polling, the event loop may still complete first,
                    // e.g. when a promise resolves after 3s and the timeout is also 3s.
                    Err(e) if e.to_string() != EXECUTION_TERMINATED_ERROR => bail!(e),
                    Err(_) => {} // continue loop to wait for halt_isolate_rx
                }
            }
            tick_no = interval.tick() => {
                // note that if we error out trying to update resource usage, we will not continue execution
                update_resource_usage(&mut worker.js_runtime, tick_no, is_test_server).await?;
            }
        }
    }?;

    Ok(())
}

#[instrument(skip_all, err)]
async fn update_resource_usage(
    js_runtime: &mut JsRuntime,
    tick_no: tokio::time::Instant,
    is_test_server: bool,
) -> Result<()> {
    if is_test_server {
        debug!("Skipping resource usage update in test server");
        return Ok(());
    }

    let op_state = js_runtime.op_state();
    let heap_stats = js_runtime.v8_isolate().get_heap_statistics();
    let mb_used_heap_size = heap_stats.used_heap_size() / 1024 / 1024;
    debug!(
        "MB used at {}: {}",
        tick_no.elapsed().as_millis(),
        mb_used_heap_size
    );
    match lit_actions_ext::bindings::op_update_resource_usage_external(
        op_state,
        tick_no.elapsed().as_millis() as u32,
        mb_used_heap_size as u32,
    )
    .await
    {
        Ok(cancel_execution) => {
            if !cancel_execution {
                debug!("UpdateResourceUsage: {:?}", tick_no.elapsed().as_millis());
            } else {
                bail!(Status::resource_exhausted(
                    "Your function ran out of funds to continue execution and was terminated."
                        .to_string()
                ))
            }
        }
        Err(e) => {
            error!(
                "Error communicating with the lit-node to update resource usage: {:?}",
                e
            );

            bail!(Status::resource_exhausted(
                "Error communicating with the lit-node to update resource usage.".to_string()
            ))
        }
    }
    Ok(())
}

#[instrument(skip_all)]
fn start_controller_thread(
    js_runtime: &mut JsRuntime,
    worker_timeout_ms: u64,
    mut memory_limit_rx: mpsc::UnboundedReceiver<usize>,
    halt_isolate_tx: oneshot::Sender<ExecutionResult>,
) -> thread::JoinHandle<ExecutionResult> {
    let isolate_handle = js_runtime.v8_isolate().thread_safe_handle();

    thread::spawn(move || {
        let res = create_and_run_current_thread(async move {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(worker_timeout_ms)) => {
                    if isolate_handle.terminate_execution() {
                        debug!("Terminated isolate after timeout of {worker_timeout_ms}ms");
                        ExecutionResult::Timeout
                    } else {
                        // Isolate already terminated
                        ExecutionResult::Complete
                    }
                }
                limit = memory_limit_rx.recv() => {
                    if let Some(limit) = limit {
                        if isolate_handle.terminate_execution() {
                            debug!("Terminated isolate after reaching memory limit of {limit} bytes");
                            ExecutionResult::OutOfMemory
                        } else {
                            // Isolate already terminated
                            ExecutionResult::Complete
                        }
                    } else {
                        // Sender dropped before exceeding limits, stop controller thread
                        ExecutionResult::Complete
                    }
                }
            }
        });

        // Ignore error of receiver being dropped
        let _ = halt_isolate_tx.send(res);

        debug!("start_controller_thread: {res:?}");

        res
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cached_code(code: &str) -> CachedActionCode {
        CachedActionCode {
            code: code.to_string(),
            loaded_modules: Vec::new(),
        }
    }

    #[tokio::test]
    async fn bundling_within_deadline_returns_result() {
        // A bundle that finishes before the deadline passes straight through.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(60_000);
        let out = prepare_action_code_within_deadline(deadline, 60_000, async {
            Ok(cached_code("console.log('ok')"))
        })
        .await
        .expect("fast bundle should succeed");
        assert_eq!(out.code, "console.log('ok')");
    }

    #[tokio::test]
    async fn bundling_past_deadline_fails_with_deadline_exceeded() {
        // A bundle that outlives the deadline (e.g. slow/nonexistent CDN deps,
        // CPL-372) is cancelled and surfaced as a `deadline_exceeded` status
        // rather than pinning the worker for the full sleep. The 30s sleep never
        // runs to completion: the 20ms deadline fires first and drops the
        // future, so the test finishes in ~20ms of real time.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(20);
        let err = prepare_action_code_within_deadline(deadline, 20, async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(cached_code("never reached"))
        })
        .await
        .expect_err("slow bundle should hit the deadline");

        let status = err
            .downcast_ref::<Status>()
            .expect("bundling timeout should surface as a tonic Status");
        assert_eq!(status.code(), tonic::Code::DeadlineExceeded);
    }

    #[tokio::test]
    async fn bundling_error_propagates_unchanged() {
        // A bundling failure that occurs before the deadline is forwarded as-is,
        // not masked as a timeout.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(60_000);
        let err = prepare_action_code_within_deadline(deadline, 60_000, async {
            bail!("Failed to bundle CDN imports: boom")
        })
        .await
        .expect_err("bundle error should propagate");
        assert!(err.to_string().contains("Failed to bundle CDN imports"));
    }

    #[test]
    fn clamp_timeout_ms_bounds_caller_values() {
        // Unset falls back to the default.
        assert_eq!(clamp_timeout_ms(None), DEFAULT_TIMEOUT_MS);
        // Values at or below the ceiling pass through untouched.
        assert_eq!(clamp_timeout_ms(Some(500)), 500);
        assert_eq!(clamp_timeout_ms(Some(MAX_TIMEOUT_MS)), MAX_TIMEOUT_MS);
        // Anything above the ceiling — including the proto's `u64::MAX` — is
        // clamped down, so a worker can never be pinned indefinitely.
        assert_eq!(clamp_timeout_ms(Some(MAX_TIMEOUT_MS + 1)), MAX_TIMEOUT_MS);
        assert_eq!(clamp_timeout_ms(Some(u64::MAX)), MAX_TIMEOUT_MS);
    }

    #[test]
    fn clamp_memory_limit_mb_bounds_caller_values() {
        // Unset falls back to the default.
        assert_eq!(clamp_memory_limit_mb(None), DEFAULT_MEMORY_LIMIT_MB);
        // Values at or below the ceiling pass through untouched.
        assert_eq!(clamp_memory_limit_mb(Some(100)), 100);
        assert_eq!(
            clamp_memory_limit_mb(Some(MAX_MEMORY_LIMIT_MB)),
            MAX_MEMORY_LIMIT_MB
        );
        // Anything above the ceiling — including the proto's `u32::MAX` (MB) —
        // is clamped down so V8's heap limit stays below what the host can OOM.
        assert_eq!(
            clamp_memory_limit_mb(Some(MAX_MEMORY_LIMIT_MB + 1)),
            MAX_MEMORY_LIMIT_MB
        );
        assert_eq!(
            clamp_memory_limit_mb(Some(u32::MAX as usize)),
            MAX_MEMORY_LIMIT_MB
        );
    }

    #[test]
    fn action_code_cache_entry_size_counts_entry_overhead() {
        let action_ipfs_id = "QmTest".to_string();
        let code = cached_code("x");
        let size = action_code_cache_entry_size(&action_ipfs_id, action_ipfs_id.capacity(), &code);

        assert!(size > code.allocated_bytes() + action_ipfs_id.capacity());
    }

    #[test]
    fn action_code_cache_entry_size_uses_allocated_capacity() {
        let mut action_ipfs_id = String::with_capacity(64);
        action_ipfs_id.push_str("QmTest");

        let mut code_string = String::with_capacity(128);
        code_string.push('x');

        let mut loaded_modules = Vec::with_capacity(4);
        let mut module_url = String::with_capacity(512);
        module_url.push_str("https://cdn.jsdelivr.net/npm/example@1.0.0/+esm");
        let mut module_hash = String::with_capacity(128);
        module_hash.push_str("abc123");
        loaded_modules.push((module_url, module_hash));

        let code = CachedActionCode {
            code: code_string,
            loaded_modules,
        };

        let size = action_code_cache_entry_size(&action_ipfs_id, action_ipfs_id.capacity(), &code);
        let minimum_allocated_bytes = action_ipfs_id.capacity()
            + code.code.capacity()
            + code.loaded_modules.capacity() * size_of::<(String, String)>()
            + code.loaded_modules[0].0.capacity()
            + code.loaded_modules[0].1.capacity();

        assert!(size >= minimum_allocated_bytes);
    }

    #[test]
    fn action_code_cache_expires_entries() {
        let now = Instant::now();
        let code = cached_code("console.log('old')");
        let action_ipfs_id = "QmOld".to_string();
        let size_bytes =
            action_code_cache_entry_size(&action_ipfs_id, action_ipfs_id.capacity(), &code);
        let mut cache = ActionCodeCacheState {
            entries: HashMap::from([(
                "QmOld".to_string(),
                ActionCodeCacheEntry {
                    code,
                    size_bytes,
                    expires_at: now,
                },
            )]),
            total_bytes: size_bytes,
        };

        assert!(cache.get("QmOld", now).is_none());
        cache.purge_expired(now);
        assert_eq!(cache.total_bytes(), 0);
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn action_code_cache_enforces_total_size_after_purging_expired_entries() {
        let now = Instant::now();
        let existing_code = cached_code("old");
        let existing_size = MAX_ACTION_CODE_CACHE_BYTES - 1;
        let mut cache = ActionCodeCacheState {
            entries: HashMap::from([(
                "QmOld".to_string(),
                ActionCodeCacheEntry {
                    code: existing_code,
                    size_bytes: existing_size,
                    expires_at: now + ACTION_CODE_CACHE_TTL,
                },
            )]),
            total_bytes: existing_size,
        };

        assert!(!cache.insert("QmNew".to_string(), cached_code("new"), now));
        assert_eq!(cache.total_bytes(), existing_size);

        if let Some(entry) = cache.entries.get_mut("QmOld") {
            entry.expires_at = now;
        }

        assert!(cache.insert("QmNew".to_string(), cached_code("new"), now));
        assert!(cache.total_bytes() < MAX_ACTION_CODE_CACHE_BYTES);
        assert!(cache.entries.contains_key("QmNew"));
        assert!(!cache.entries.contains_key("QmOld"));
    }

    fn worker_test_state() -> PoolSharedState {
        static INIT_V8_ONCE: Once = Once::new();
        INIT_V8_ONCE.call_once(super::init_v8);

        PoolSharedState {
            integrity_manifest: Arc::new(RwLock::new(HashMap::new())),
            strict_imports: false,
            module_cache: Arc::new(RwLock::new(HashMap::new())),
            lockfile_path: None,
            http_client: CdnModuleLoader::build_http_client(),
            memory_limit_mb: DEFAULT_MEMORY_LIMIT_MB,
            v8_code_cache: crate::v8_code_cache::new_v8_code_cache(),
        }
    }

    /// Each `PreparedWorker` must have a fresh `LoadedModules` `Arc`.
    /// If two workers ever shared the same accumulator, per-tenant module
    /// state would leak between the requests dispatched to those workers.
    /// This is the core safety invariant for the pool.
    #[test]
    fn prepared_workers_have_distinct_loaded_modules_arcs() {
        let shared = worker_test_state();

        // `build_worker_base` bootstraps a `MainWorker`, whose Node TTY compat
        // layer registers process stdio via `AsyncFd::new` and therefore needs
        // a Tokio reactor on the current thread (see `run_worker_thread`).
        let rt = deno_runtime::tokio_util::create_basic_runtime();
        let _enter = rt.enter();

        let w1 = build_worker_base(&shared).expect("first worker built");
        let w2 = build_worker_base(&shared).expect("second worker built");

        let m1 = w1.loaded_modules_for_test();
        let m2 = w2.loaded_modules_for_test();

        assert!(
            !Arc::ptr_eq(&m1.0, &m2.0),
            "two PreparedWorkers must not share a LoadedModules Arc; \
             this would leak per-request module state between tenants",
        );
    }

    #[test]
    fn patch_deno_strips_deno_internal() {
        let shared = worker_test_state();
        let rt = deno_runtime::tokio_util::create_basic_runtime();
        let _enter = rt.enter();
        let mut prepared = build_worker_base(&shared).expect("worker built");
        let worker = &mut prepared.worker;
        inject_lit_namespace(worker, &None, &BTreeMap::new()).expect("Lit namespace injected");

        // Check the real pinned runtime, not a synthetic Deno object. Retain
        // only the symbol for the reflection check, never the core namespace.
        worker
            .execute_script(
                "check_internal_before.js",
                r#"
                if (typeof Deno.internal !== "symbol" ||
                    typeof Deno[Deno.internal]?.core?.evalContext !== "function") {
                    throw new Error("expected pinned Deno internal evalContext");
                }
                globalThis.__testInternalSymbol = Deno.internal;
                "#
                .to_string()
                .into(),
            )
            .expect("internal namespace exists before stripping");

        execute_patch_deno(worker).expect("bootstrap stripping succeeds");

        worker
            .execute_script(
                "check_internal_after.js",
                r#"
                if ("internal" in Deno || __testInternalSymbol in Deno ||
                    Reflect.ownKeys(Deno).includes(__testInternalSymbol) ||
                    Object.getOwnPropertySymbols(Deno).includes(__testInternalSymbol)) {
                    throw new Error("Deno internal namespace remains reachable");
                }
                if ("core" in Deno || "build" in Deno || "permissions" in Deno ||
                    "version" in Deno || "Worker" in globalThis) {
                    throw new Error("privileged bootstrap surface remains");
                }
                delete globalThis.__testInternalSymbol;
                if (Lit.Actions !== LitActions || typeof TextEncoder !== "function") {
                    throw new Error("normal action globals were damaged");
                }
                // The trusted cached-eval entry point must still work after
                // stripping and remove itself before executing action code.
                __litEvalCached(
                    'if ("__litEvalCached" in globalThis) throw new Error("eval helper leaked");' +
                    'globalThis.__testActionRan = true;',
                    "file:///bootstrap_strip_regression.js"
                );
                if (globalThis.__testActionRan !== true) {
                    throw new Error("trusted action execution failed");
                }
                "#
                .to_string()
                .into(),
            )
            .expect("user-visible namespace is stripped and trusted eval still works");
    }

    #[test]
    fn patch_deno_rejects_unsafe_internal_shapes() {
        let shared = worker_test_state();
        let rt = deno_runtime::tokio_util::create_basic_runtime();
        let _enter = rt.enter();
        for setup in [
            // Non-configurable properties must abort bootstrap whether or not
            // an assignment fallback could overwrite their values.
            "Object.defineProperty(Deno, Deno.internal, { configurable: false, writable: false });",
            "Object.defineProperty(Deno, Deno.internal, { configurable: false, writable: true });",
            "Object.defineProperty(Deno, 'internal', { configurable: false, writable: false });",
            // Reject unexpected runtime shapes instead of deleting the
            // string-keyed property named 'undefined' or exposing a prototype.
            "delete Deno.internal;",
            "Object.setPrototypeOf(Deno, { [Deno.internal]: Deno[Deno.internal] });",
        ] {
            let mut prepared = build_worker_base(&shared).expect("worker built");
            let worker = &mut prepared.worker;
            inject_lit_namespace(worker, &None, &BTreeMap::new()).expect("Lit namespace injected");
            worker
                .execute_script("lock_internal.js", setup.to_owned().into())
                .expect("unsafe internal shape installed");
            execute_patch_deno(worker).expect_err("unsafe internals must abort bootstrap");
        }
    }
}
