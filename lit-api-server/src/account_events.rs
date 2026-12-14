//! On-chain account-mutation event listener.
//!
//! Polls the AccountConfig contract for the account/permission mutation events
//! emitted by `WritesFacet` and invalidates the corresponding entries in the
//! global blockchain permission cache ([`crate::accounts::blockchain_cache`]).
//! This reflects on-chain changes made outside this process — e.g. directly
//! against the contract, or by another API-server instance — without waiting
//! out the cache TTL.
//!
//! Runs under [`crate::supervisor::supervise`] (mirroring [`crate::restart`]):
//! - Never dies permanently after startup RPC failures: the supervisor
//!   re-spawns with capped backoff and alerts via [`TaskState`] / watchdog.
//! - Shares an in-memory block watermark owned by `main` across re-spawns so
//!   outage-period revocations are replayed rather than skipped.
//! - Bumps the global cache epoch on cold boot (clearing any entries warmed
//!   before the listener came online) and on unreplayable gaps.
//! - Chunks `eth_getLogs` catch-up with adaptive range halving so post-outage
//!   ranges cannot wedge on RPC provider block-range caps.
//! - Scans a 64-block sliding overlap window (~2 minutes on Base) deduplicated
//!   by `(block_hash, log_index)` to catch shallow reorgs and lagging RPC log
//!   indexers with zero extra RPC calls and zero duplicate invalidations.
//! - Invalidates accounts and usage keys purely in memory in O(1) (no
//!   `listApiKeys` RPC), passing each log's `block_number` as the minimum
//!   acceptable block watermark for refills.
//!
//! Because active, never-expiring permission grants retain a sliding 300s idle
//! TTL with no hard maximum wall-clock age (zero hot-path perf impact), this
//! listener's liveness, overlap window, and outage epoch bumps are what bound
//! revocation propagation for out-of-band on-chain mutations.

use crate::accounts::blockchain_cache;
use crate::accounts::contracts::account_config_contract::AccountConfig as ac;
use crate::accounts::signable_contract::{RPC_STEP_TIMEOUT, get_read_only_account_config_contract};
use crate::supervisor::TaskState;
use alloy::primitives::{B256, U256};
use alloy::providers::Provider;
use alloy::rpc::types::Filter;
use alloy::sol_types::SolEvent;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Polling interval for checking new account-mutation events.
const EVENT_POLL_INTERVAL: Duration = Duration::from_secs(10);

/// Metric gauge tracking listener liveness: `1` while polling cleanly, `0`
/// while failing, stalled, or re-spawning.
const LISTENER_UP_GAUGE: &str = "account_event_listener.up";

/// Sentinel meaning the block watermark or floor has not been established yet
/// (cold boot). `u64::MAX` (not `0`) so block 0 is a genuine cursor.
const WATERMARK_UNSET: u64 = u64::MAX;

/// Max blocks requested in a single `eth_getLogs` catch-up chunk. Keeps queries
/// under typical RPC provider range caps after an outage.
const MAX_CATCHUP_BLOCK_RANGE: u64 = 2_000;

/// Lower bound when adaptively halving the `eth_getLogs` chunk size after
/// provider errors (e.g. strict range limits).
const MIN_CATCHUP_BLOCK_RANGE: u64 = 10;

/// Maximum block gap replayed via `eth_getLogs` after an extended outage
/// (~11 hours on Base at 2s/block). Beyond this, we jump the cursor to the new
/// chain head and bump the global cache epoch so no pre-outage grant survives.
const MAX_REPLAY_BLOCKS: u64 = 20_000;

/// Sliding block overlap re-scanned on each poll (~2 minutes on Base at 2s/block)
/// to catch shallow reorgs and load-balanced RPC log indexers lagging behind
/// `eth_blockNumber`, without adding extra RPC calls.
pub(crate) const REORG_OVERLAP_BLOCKS: u64 = 64;

/// Number of consecutive `eth_blockNumber` or startup-init failures before
/// bumping the global cache epoch so warm grants cannot slide indefinitely
/// across a prolonged RPC outage.
const MAX_CONSECUTIVE_HEAD_FAILURES: u32 = 5;

/// Number of consecutive failures at `MIN_CATCHUP_BLOCK_RANGE` before treating
/// the stuck range as unreplayable (e.g. pruned logs or `eth_getLogs`-only
/// outage), jumping to `latest_block`, and bumping the global cache epoch.
const MAX_CONSECUTIVE_MIN_CHUNK_FAILURES: u32 = 5;

/// Maximum `eth_getLogs` chunks processed within a single poll tick when
/// draining a catch-up backlog.
const MAX_CHUNKS_PER_POLL: usize = 50;

/// Maximum immediate range-halving retries within a single poll tick before
/// yielding to the next poll interval.
const MAX_HALVING_RETRIES_PER_POLL: usize = 8;

/// Consecutive successful chunks required before probing a 2x larger chunk
/// size during catch-up (prevents oscillating 10->20->fail on strict caps).
const CHUNK_GROWTH_SUCCESSES: u32 = 4;

/// Maximum wall-clock time without advancing past new blocks (e.g. frozen RPC
/// head or alternating anomalous heights) before marking the listener degraded
/// and bumping the global cache epoch. On Base (2s blocks), 120s is ~60 missed
/// blocks.
const MAX_NO_PROGRESS_DURATION: Duration = Duration::from_secs(120);

/// Persisted cursor state owned by `main` and shared across supervised
/// listener re-spawns:
/// - `watermark`: last scanned block (survives re-spawns so outage blocks are replayed)
/// - `floor_block`: original replay floor (survives re-spawns so the overlap window is never lost)
/// - `consecutive_init_failures`: tracks repeated startup RPC failures across re-spawns
/// - `canonical_tip`: last confirmed `(block_number, block_hash)` for zero-log reorg detection
pub struct AccountEventCursor {
    watermark: AtomicU64,
    floor_block: AtomicU64,
    consecutive_init_failures: AtomicU32,
    canonical_tip: Mutex<Option<(u64, B256)>>,
}

impl AccountEventCursor {
    pub fn new() -> Self {
        Self {
            watermark: AtomicU64::new(WATERMARK_UNSET),
            floor_block: AtomicU64::new(WATERMARK_UNSET),
            consecutive_init_failures: AtomicU32::new(0),
            canonical_tip: Mutex::new(None),
        }
    }

    fn init_or_resume(&self, current_head: u64) -> (u64, u64, bool) {
        let initial = current_head.saturating_sub(1);
        match self.watermark.compare_exchange(
            WATERMARK_UNSET,
            initial,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => {
                self.floor_block.store(current_head, Ordering::SeqCst);
                (initial, current_head, true)
            }
            Err(existing) => {
                let stored_floor = self.floor_block.load(Ordering::SeqCst);
                let floor = if stored_floor == WATERMARK_UNSET {
                    existing.saturating_sub(REORG_OVERLAP_BLOCKS)
                } else {
                    stored_floor
                };
                (existing, floor, false)
            }
        }
    }

    fn store_progress(&self, last_checked: u64, floor: u64) {
        self.watermark.store(last_checked, Ordering::Release);
        self.floor_block.store(floor, Ordering::Release);
    }

    fn record_init_failure(&self) -> bool {
        let prev = self
            .consecutive_init_failures
            .fetch_add(1, Ordering::SeqCst);
        if prev + 1 >= MAX_CONSECUTIVE_HEAD_FAILURES {
            self.consecutive_init_failures.store(0, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    fn reset_init_failures(&self) {
        self.consecutive_init_failures.store(0, Ordering::SeqCst);
    }

    fn canonical_tip(&self) -> Option<(u64, B256)> {
        *self.canonical_tip.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_canonical_tip(&self, tip: Option<(u64, B256)>) {
        *self.canonical_tip.lock().unwrap_or_else(|e| e.into_inner()) = tip;
    }

    #[cfg(test)]
    pub(crate) fn load_watermark(&self) -> u64 {
        self.watermark.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn load_floor(&self) -> u64 {
        self.floor_block.load(Ordering::SeqCst)
    }
}

impl Default for AccountEventCursor {
    fn default() -> Self {
        Self::new()
    }
}

/// Create the in-memory block cursor shared across supervised listener
/// re-spawns (mirrors [`crate::restart::new_block_watermark`]).
pub fn new_block_watermark() -> Arc<AccountEventCursor> {
    Arc::new(AccountEventCursor::new())
}

/// Classification of a decoded `WritesFacet` event for cache invalidation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventInvalidation {
    /// Account-wide mutation (group/action/PKP/wallet/ownership): bump the
    /// owning master account hash in O(1), invalidating the master and every
    /// usage key under it.
    Account(U256),
    /// Usage-key-scoped mutation (`UsageApiKeySet` / `UsageApiKeyRemoved`):
    /// bump only the affected usage key hash so unrelated sibling usage keys
    /// remain warm.
    UsageKey { account: U256, usage_key: U256 },
}

/// Expand `$mac!(EventType, |e| EventInvalidation::...)` once per `WritesFacet`
/// account/permission mutation event. Single source of truth for both the
/// `eth_getLogs` topic0 filter and the decode dispatch.
macro_rules! for_each_writes_facet_event {
    ($mac:ident) => {
        $mac!(AccountCreated, |e| EventInvalidation::Account(e.apiKeyHash));
        $mac!(AccountConvertedToChainSecured, |e| {
            EventInvalidation::Account(e.apiKeyHash)
        });
        $mac!(ChainSecuredAccountOwnershipTransferred, |e| {
            EventInvalidation::Account(e.apiKeyHash)
        });
        $mac!(GroupAdded, |e| EventInvalidation::Account(e.apiKeyHash));
        $mac!(GroupUpdated, |e| EventInvalidation::Account(
            e.accountApiKeyHash
        ));
        $mac!(GroupRemoved, |e| EventInvalidation::Account(e.apiKeyHash));
        $mac!(ActionAdded, |e| EventInvalidation::Account(
            e.accountApiKeyHash
        ));
        $mac!(ActionRemoved, |e| EventInvalidation::Account(
            e.accountApiKeyHash
        ));
        $mac!(ActionAddedToGroup, |e| EventInvalidation::Account(
            e.apiKeyHash
        ));
        $mac!(ActionRemovedFromGroup, |e| EventInvalidation::Account(
            e.apiKeyHash
        ));
        $mac!(PkpAddedToGroup, |e| EventInvalidation::Account(
            e.apiKeyHash
        ));
        $mac!(PkpRemovedFromGroup, |e| EventInvalidation::Account(
            e.apiKeyHash
        ));
        $mac!(WalletDerivationRegistered, |e| EventInvalidation::Account(
            e.apiKeyHash
        ));
        $mac!(WalletDerivationRemoved, |e| EventInvalidation::Account(
            e.apiKeyHash
        ));
        $mac!(UsageApiKeySet, |e| EventInvalidation::UsageKey {
            account: e.accountApiKeyHash,
            usage_key: e.usageApiKeyHash,
        });
        $mac!(UsageApiKeyRemoved, |e| EventInvalidation::UsageKey {
            account: e.accountApiKeyHash,
            usage_key: e.usageApiKeyHash,
        });
    };
}

/// All WritesFacet event signature hashes, used as the `eth_getLogs` topic0 set
/// so the listener only fetches account-mutation logs (and not high-volume
/// billing/config events emitted by the same contract address).
fn event_signatures() -> Vec<B256> {
    let mut sigs = Vec::new();
    macro_rules! push_sig {
        ($ev:ident, $extract:expr) => {
            sigs.push(<ac::$ev as SolEvent>::SIGNATURE_HASH);
        };
    }
    for_each_writes_facet_event!(push_sig);
    sigs
}

/// Decode a single log against the known `WritesFacet` events.
pub(crate) fn invalidation_from_log(log: &alloy::primitives::Log) -> Option<EventInvalidation> {
    let topic0 = log.topics().first().copied()?;

    macro_rules! dispatch {
        ($ev:ident, $extract:expr) => {
            if topic0 == <ac::$ev as SolEvent>::SIGNATURE_HASH {
                match ac::$ev::decode_log(log) {
                    Ok(decoded) => {
                        let extract: fn(&ac::$ev) -> EventInvalidation = $extract;
                        return Some(extract(&decoded.data));
                    }
                    Err(e) => {
                        tracing::warn!(
                            event = stringify!($ev),
                            "account_events: failed to decode log: {e}"
                        );
                        return None;
                    }
                }
            }
        };
    }

    for_each_writes_facet_event!(dispatch);
    None
}

/// Advance the per-target block watermark map to the maximum observed block.
fn record_max_block(map: &mut HashMap<U256, Option<u64>>, hash: U256, block: Option<u64>) {
    map.entry(hash)
        .and_modify(|existing| {
            *existing = match (*existing, block) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
        })
        .or_insert(block);
}

/// Apply cache invalidations for a batch of logs.
///
/// Purely in-memory and infallible (zero RPC calls):
/// - Account-wide events bump the master account hash at the log's block
///   number, invalidating the master and every usage key under it in O(1).
/// - Usage-key-scoped events bump only the affected usage key hash at the log's
///   block number, keeping sibling usage keys warm.
pub(crate) fn process_logs_with_fallback(
    logs: &[alloy::rpc::types::Log],
    fallback_block: Option<u64>,
) {
    let mut accounts: HashMap<U256, Option<u64>> = HashMap::new();
    let mut usage_keys: HashMap<U256, Option<u64>> = HashMap::new();

    for log in logs {
        let block = log.block_number.or(fallback_block);
        match invalidation_from_log(&log.inner) {
            Some(EventInvalidation::Account(account)) => {
                record_max_block(&mut accounts, account, block);
            }
            Some(EventInvalidation::UsageKey {
                account: _,
                usage_key,
            }) => {
                record_max_block(&mut usage_keys, usage_key, block);
            }
            None => {}
        }
    }

    if accounts.is_empty() && usage_keys.is_empty() {
        return;
    }

    let mut bumped_usage_keys = 0usize;
    for (usage_key, block) in usage_keys {
        if blockchain_cache::invalidate_for_hash_from_event(usage_key, block) {
            bumped_usage_keys += 1;
        }
    }
    let mut bumped_accounts = 0usize;
    for (account, block) in accounts {
        if blockchain_cache::invalidate_for_account_hash_from_event(account, block) {
            bumped_accounts += 1;
        }
    }

    if bumped_accounts > 0 || bumped_usage_keys > 0 {
        tracing::info!(
            log_count = logs.len(),
            account_count = bumped_accounts,
            usage_key_count = bumped_usage_keys,
            "Account mutation events detected — invalidated cache"
        );
    }
}

/// Convenience entry point for tests that supply logs directly without a
/// polling chunk upper bound.
#[cfg(test)]
pub(crate) fn process_logs(logs: &[alloy::rpc::types::Log]) {
    process_logs_with_fallback(logs, None);
}

/// Compute the inclusive `[from_block, to_block]` range for the next catch-up
/// chunk.
///
/// When `include_overlap` is true (the first chunk of a poll tick), the start
/// slides back by `min(REORG_OVERLAP_BLOCKS, chunk_size / 2)` (clamped to
/// `floor_block`) so shallow reorgs and delayed log indexers are re-checked
/// without preventing forward progress even at `MIN_CATCHUP_BLOCK_RANGE`.
fn next_chunk_range(
    last_checked_block: u64,
    latest_block: u64,
    chunk_size: u64,
    floor_block: u64,
    include_overlap: bool,
) -> (u64, u64) {
    let chunk_size = chunk_size.max(1);
    let next_new = last_checked_block.saturating_add(1);
    let from_block = if include_overlap && last_checked_block >= floor_block {
        let overlap = REORG_OVERLAP_BLOCKS.min(chunk_size / 2);
        next_new.saturating_sub(overlap).max(floor_block)
    } else {
        next_new
    };
    let span_end = from_block.saturating_add(chunk_size.saturating_sub(1));
    // Guarantee forward progress past `last_checked_block` whenever `latest_block > last_checked_block`.
    let to_block = latest_block.min(span_end).max(next_new.min(latest_block));
    (from_block, to_block)
}

/// Deduplication buffer for logs re-seen across the sliding overlap window.
///
/// Keyed by `(block_hash, log_index)` so a reorged block at the same height
/// produces a new `block_hash` and IS re-processed, while an unchanged log
/// re-queried in the overlap window is skipped (zero spurious invalidations).
#[derive(Default)]
struct ProcessedLogs {
    seen: HashSet<(B256, u64)>,
    /// Block height at which each `(block_hash, log_index)` was recorded, for
    /// bounded pruning once blocks age out of the overlap window.
    by_block: Vec<(u64, B256, u64)>,
}

impl ProcessedLogs {
    /// Return only logs not previously processed, recording newly observed
    /// `(block_hash, log_index)` pairs and pruning old entries.
    fn filter_new(
        &mut self,
        logs: &[alloy::rpc::types::Log],
        tip_block: u64,
    ) -> Vec<alloy::rpc::types::Log> {
        let mut fresh = Vec::with_capacity(logs.len());
        for log in logs {
            match (log.block_hash, log.log_index) {
                (Some(block_hash), Some(log_index)) => {
                    if self.seen.insert((block_hash, log_index)) {
                        let block_num = log.block_number.unwrap_or(tip_block);
                        self.by_block.push((block_num, block_hash, log_index));
                        fresh.push(log.clone());
                    }
                }
                // If a provider omits block_hash or log_index, never drop the log.
                _ => fresh.push(log.clone()),
            }
        }
        let prune_before = tip_block.saturating_sub(REORG_OVERLAP_BLOCKS.saturating_mul(4));
        self.prune_below(prune_before);
        fresh
    }

    fn prune_below(&mut self, min_block: u64) {
        if self.by_block.is_empty() {
            return;
        }
        let seen = &mut self.seen;
        self.by_block.retain(|&(block_num, block_hash, log_index)| {
            if block_num < min_block {
                seen.remove(&(block_hash, log_index));
                false
            } else {
                true
            }
        });
    }

    fn clear(&mut self) {
        self.seen.clear();
        self.by_block.clear();
    }
}

/// Supervised entry point for the on-chain account-event listener.
///
/// Mirrors [`crate::restart::run_server_trigger_listener`]: never gives up
/// permanently. On any fatal/init error it sets the liveness gauge to
/// `0`, tracks consecutive startup failures across supervised invocations (so
/// persistent init failures still trigger protective global-epoch bumps), and
/// returns so [`crate::supervisor::supervise`] re-spawns it with backoff while
/// keeping the shared [`AccountEventCursor`] intact.
pub async fn run_supervised_account_event_listener(
    cursor: Arc<AccountEventCursor>,
    state: Arc<TaskState>,
) {
    if let Err(e) = run_event_listener(cursor.clone(), state).await {
        metrics::gauge!(LISTENER_UP_GAUGE).set(0.0);
        tracing::warn!("account_events: listener exited with error (supervisor will respawn): {e}");
        if cursor.record_init_failure() {
            tracing::error!(
                threshold = MAX_CONSECUTIVE_HEAD_FAILURES,
                "account_events: listener repeatedly failed during startup/init; bumping global cache epoch"
            );
            blockchain_cache::bump_global_epoch(None);
        }
    }
}

async fn get_block_number_bounded<P: Provider>(client: &P) -> anyhow::Result<u64> {
    match tokio::time::timeout(RPC_STEP_TIMEOUT, client.get_block_number()).await {
        Ok(Ok(b)) => Ok(b),
        Ok(Err(e)) => Err(anyhow::anyhow!("get_block_number failed: {e}")),
        Err(_) => Err(anyhow::anyhow!(
            "get_block_number timed out after {RPC_STEP_TIMEOUT:?}"
        )),
    }
}

async fn get_block_hash_bounded<P: Provider>(
    client: &P,
    block_number: u64,
) -> anyhow::Result<Option<B256>> {
    match tokio::time::timeout(
        RPC_STEP_TIMEOUT,
        client.get_block_by_number(block_number.into()),
    )
    .await
    {
        Ok(Ok(block)) => Ok(block.map(|b| b.header.hash)),
        Ok(Err(e)) => Err(anyhow::anyhow!(
            "get_block_by_number({block_number}) failed: {e}"
        )),
        Err(_) => Err(anyhow::anyhow!(
            "get_block_by_number({block_number}) timed out after {RPC_STEP_TIMEOUT:?}"
        )),
    }
}

async fn get_logs_bounded<P: Provider>(
    client: &P,
    filter: &Filter,
) -> anyhow::Result<Vec<alloy::rpc::types::Log>> {
    match tokio::time::timeout(RPC_STEP_TIMEOUT, client.get_logs(filter)).await {
        Ok(Ok(logs)) => Ok(logs),
        Ok(Err(e)) => Err(anyhow::anyhow!("get_logs failed: {e}")),
        Err(_) => Err(anyhow::anyhow!(
            "get_logs timed out after {RPC_STEP_TIMEOUT:?}"
        )),
    }
}

enum CanonicalCheck {
    /// No checkpoint yet or canonical block hash still matches.
    Intact,
    /// Block hash at the saved checkpoint changed (or vanished): reorg occurred
    /// (even if the replacement block contains zero account-config logs).
    Reorged,
    /// Transient RPC failure while checking canonical continuity.
    RpcError(anyhow::Error),
}

async fn verify_canonical_tip<P: Provider>(
    client: &P,
    cursor: &AccountEventCursor,
    latest_block: u64,
) -> CanonicalCheck {
    let Some((ckpt_block, ckpt_hash)) = cursor.canonical_tip() else {
        return CanonicalCheck::Intact;
    };
    if ckpt_block > latest_block {
        return CanonicalCheck::Intact;
    }
    match get_block_hash_bounded(client, ckpt_block).await {
        Ok(Some(got)) if got == ckpt_hash => CanonicalCheck::Intact,
        Ok(got) => {
            tracing::warn!(
                checkpoint_block = ckpt_block,
                expected_hash = %ckpt_hash,
                actual_hash = ?got,
                latest_block,
                "account_events: canonical block hash diverged (shallow reorg); bumping global cache epoch"
            );
            CanonicalCheck::Reorged
        }
        Err(e) => CanonicalCheck::RpcError(e),
    }
}

/// Handle a poll tick that made no forward block progress (frozen head, minor
/// jitter, or unconfirmed anomaly). Once elapsed time since the last real
/// progress reaches `max_no_progress`, flips liveness to 0, stops beating the
/// supervisor watchdog, and triggers a protective global-epoch bump once per
/// `max_no_progress` window.
fn check_no_progress(
    last_progress_at: Instant,
    last_stall_bump_at: &mut Option<Instant>,
    max_no_progress: Duration,
    state: &TaskState,
    beat_if_within_window: bool,
) {
    if last_progress_at.elapsed() >= max_no_progress {
        metrics::gauge!(LISTENER_UP_GAUGE).set(0.0);
        if last_stall_bump_at.is_none_or(|t| t.elapsed() >= max_no_progress) {
            tracing::error!(
                stalled_secs = last_progress_at.elapsed().as_secs(),
                max_no_progress_secs = max_no_progress.as_secs(),
                "account_events: no forward block progress within threshold; bumping global cache epoch"
            );
            blockchain_cache::bump_global_epoch(None);
            *last_stall_bump_at = Some(Instant::now());
        }
    } else if beat_if_within_window {
        metrics::gauge!(LISTENER_UP_GAUGE).set(1.0);
        state.beat();
    } else {
        metrics::gauge!(LISTENER_UP_GAUGE).set(0.0);
    }
}

async fn run_event_listener(
    cursor: Arc<AccountEventCursor>,
    state: Arc<TaskState>,
) -> anyhow::Result<()> {
    run_event_listener_with_config(cursor, state, EVENT_POLL_INTERVAL, MAX_NO_PROGRESS_DURATION)
        .await
}

#[cfg(test)]
pub(crate) async fn run_event_listener_with_interval(
    cursor: Arc<AccountEventCursor>,
    state: Arc<TaskState>,
    poll_interval: Duration,
) -> anyhow::Result<()> {
    run_event_listener_with_config(cursor, state, poll_interval, MAX_NO_PROGRESS_DURATION).await
}

pub(crate) async fn run_event_listener_with_config(
    cursor: Arc<AccountEventCursor>,
    state: Arc<TaskState>,
    poll_interval: Duration,
    max_no_progress: Duration,
) -> anyhow::Result<()> {
    let contract = get_read_only_account_config_contract().await?;
    let client = contract.provider();
    let address = *contract.address();
    let signatures = event_signatures();

    let current_head = get_block_number_bounded(client).await?;
    cursor.reset_init_failures();
    let (mut last_checked_block, mut floor_block, is_cold_start) =
        cursor.init_or_resume(current_head);

    if is_cold_start {
        // Clear any cache entries warmed before this listener established its
        // initial block cursor (e.g. during a startup RPC outage) and require
        // subsequent refills to observe at least `current_head`.
        blockchain_cache::bump_global_epoch(Some(current_head));
        if let Ok(Some(hash)) = get_block_hash_bounded(client, current_head).await {
            cursor.set_canonical_tip(Some((current_head, hash)));
        }
    }

    tracing::info!(
        from_block = last_checked_block,
        floor_block,
        current_head,
        is_cold_start,
        poll_interval_secs = poll_interval.as_secs(),
        event_count = signatures.len(),
        "Account event listener started"
    );
    metrics::gauge!(LISTENER_UP_GAUGE).set(1.0);
    state.beat();

    let mut processed = ProcessedLogs::default();
    let mut current_chunk_size = MAX_CATCHUP_BLOCK_RANGE;
    let mut consecutive_chunk_successes: u32 = 0;
    let mut consecutive_min_chunk_failures: u32 = 0;
    let mut consecutive_head_failures: u32 = 0;
    let mut last_progress_at = Instant::now();
    let mut last_stall_bump_at: Option<Instant> = None;
    // Require two consecutive corroborating polls before acting on an extreme
    // forward jump or deep backward reset so a single buggy/stale RPC backend
    // cannot poison or clear block watermarks.
    let mut pending_forward_jump: Option<u64> = None;
    // `(observed_head, pre_confirm_bump_seq)` so any local write committed
    // during confirmation keeps its watermark.
    let mut pending_backward_reset: Option<(u64, u64)> = None;

    let mut interval = tokio::time::interval(poll_interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // On a cold start with nothing to catch up yet, wait one poll interval;
    // on a re-spawn with a backlog (`last_checked_block < current_head`), poll
    // immediately so outage-period revocations apply without waiting 10s.
    if is_cold_start {
        interval.tick().await;
    }

    loop {
        interval.tick().await;

        let latest_block = match get_block_number_bounded(client).await {
            Ok(b) => {
                consecutive_head_failures = 0;
                b
            }
            Err(e) => {
                // Clear any pending jump confirmations so an error between two
                // unrelated observations can never corroborate a reset.
                pending_forward_jump = None;
                pending_backward_reset = None;
                // Deliberately do NOT beat here so a persistent RPC outage
                // triggers the supervisor watchdog alert.
                metrics::gauge!(LISTENER_UP_GAUGE).set(0.0);
                consecutive_head_failures += 1;
                tracing::warn!(
                    consecutive_failures = consecutive_head_failures,
                    "account_events: {e}"
                );
                if consecutive_head_failures >= MAX_CONSECUTIVE_HEAD_FAILURES {
                    consecutive_head_failures = 0;
                    tracing::error!(
                        threshold = MAX_CONSECUTIVE_HEAD_FAILURES,
                        "account_events: eth_blockNumber persistently failing; bumping global cache epoch"
                    );
                    blockchain_cache::bump_global_epoch(None);
                }
                continue;
            }
        };

        if latest_block == last_checked_block {
            pending_forward_jump = None;
            pending_backward_reset = None;
            match verify_canonical_tip(client, &cursor, latest_block).await {
                CanonicalCheck::Intact => {
                    check_no_progress(
                        last_progress_at,
                        &mut last_stall_bump_at,
                        max_no_progress,
                        &state,
                        true,
                    );
                }
                CanonicalCheck::Reorged => {
                    processed.clear();
                    cursor.set_canonical_tip(None);
                    blockchain_cache::bump_global_epoch(Some(latest_block));
                    if let Ok(Some(hash)) = get_block_hash_bounded(client, latest_block).await {
                        cursor.set_canonical_tip(Some((latest_block, hash)));
                    }
                    last_progress_at = Instant::now();
                    last_stall_bump_at = None;
                    metrics::gauge!(LISTENER_UP_GAUGE).set(1.0);
                    state.beat();
                }
                CanonicalCheck::RpcError(e) => {
                    tracing::warn!("account_events: canonical tip verification failed: {e}");
                    check_no_progress(
                        last_progress_at,
                        &mut last_stall_bump_at,
                        max_no_progress,
                        &state,
                        false,
                    );
                }
            }
            continue;
        }

        if latest_block < last_checked_block {
            pending_forward_jump = None;
            let delta = last_checked_block - latest_block;
            if delta <= REORG_OVERLAP_BLOCKS {
                // Minor backward jitter across load-balanced RPC nodes: wait
                // for head to advance rather than churning the cursor.
                pending_backward_reset = None;
                tracing::debug!(
                    latest_block,
                    last_checked_block,
                    "account_events: RPC head trailed cursor by {delta} block(s); waiting"
                );
                check_no_progress(
                    last_progress_at,
                    &mut last_stall_bump_at,
                    max_no_progress,
                    &state,
                    true,
                );
                continue;
            }

            let corroborated = pending_backward_reset.filter(|&(prev, _)| {
                latest_block >= prev.saturating_sub(REORG_OVERLAP_BLOCKS)
                    && latest_block.saturating_sub(prev) <= MAX_REPLAY_BLOCKS
            });
            let Some((_, pre_confirm_bump_seq)) = corroborated else {
                pending_backward_reset = Some((latest_block, blockchain_cache::current_bump_seq()));
                tracing::warn!(
                    latest_block,
                    last_checked_block,
                    delta,
                    "account_events: observed deep backward head jump; awaiting corroborating poll"
                );
                check_no_progress(
                    last_progress_at,
                    &mut last_stall_bump_at,
                    max_no_progress,
                    &state,
                    false,
                );
                continue;
            };

            // Before lowering watermarks, corroborate against the canonical
            // block hash at `last_checked_block`: if that block still exists
            // with our recorded hash, we are only seeing a lagging backend.
            if let Some((ckpt_block, ckpt_hash)) = cursor.canonical_tip()
                && ckpt_block == last_checked_block
            {
                match get_block_hash_bounded(client, last_checked_block).await {
                    Ok(Some(got)) if got == ckpt_hash => {
                        tracing::warn!(
                            latest_block,
                            last_checked_block,
                            checkpoint_hash = %ckpt_hash,
                            "account_events: backward head rejected because canonical cursor block still matches; lagging RPC backend suspected"
                        );
                        pending_backward_reset = None;
                        check_no_progress(
                            last_progress_at,
                            &mut last_stall_bump_at,
                            max_no_progress,
                            &state,
                            false,
                        );
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(
                            latest_block,
                            last_checked_block,
                            "account_events: could not corroborate backward head ({e}); deferring reset"
                        );
                        pending_backward_reset = None;
                        check_no_progress(
                            last_progress_at,
                            &mut last_stall_bump_at,
                            max_no_progress,
                            &state,
                            false,
                        );
                        continue;
                    }
                    Ok(None) | Ok(Some(_)) => {}
                }
            }

            // Confirmed deep reorg or chain reset: reset cursor, clear stale
            // high watermarks (preserving any local writes committed during
            // confirmation), and invalidate all warm entries.
            tracing::warn!(
                latest_block,
                last_checked_block,
                delta,
                "account_events: confirmed chain head moved backwards by {delta} blocks; resetting cursor and watermarks"
            );
            last_checked_block = latest_block.saturating_sub(1);
            floor_block = latest_block;
            cursor.store_progress(last_checked_block, floor_block);
            cursor.set_canonical_tip(None);
            processed.clear();
            pending_backward_reset = None;
            current_chunk_size = MAX_CATCHUP_BLOCK_RANGE;
            consecutive_chunk_successes = 0;
            consecutive_min_chunk_failures = 0;
            blockchain_cache::reset_global_epoch_preserving(latest_block, pre_confirm_bump_seq);
            if let Ok(Some(hash)) = get_block_hash_bounded(client, latest_block).await {
                cursor.set_canonical_tip(Some((latest_block, hash)));
            }
            last_progress_at = Instant::now();
            last_stall_bump_at = None;
            metrics::gauge!(LISTENER_UP_GAUGE).set(1.0);
            state.beat();
            continue;
        }

        pending_backward_reset = None;

        if latest_block.saturating_sub(last_checked_block) > MAX_REPLAY_BLOCKS {
            let confirmed = pending_forward_jump.is_some_and(|prev| {
                latest_block >= prev.saturating_sub(REORG_OVERLAP_BLOCKS)
                    && latest_block.saturating_sub(prev) <= MAX_REPLAY_BLOCKS
            });
            if !confirmed {
                pending_forward_jump = Some(latest_block);
                tracing::warn!(
                    last_checked_block,
                    latest_block,
                    max_replay = MAX_REPLAY_BLOCKS,
                    "account_events: observed large forward head jump; awaiting corroborating poll"
                );
                check_no_progress(
                    last_progress_at,
                    &mut last_stall_bump_at,
                    max_no_progress,
                    &state,
                    false,
                );
                continue;
            }
            tracing::warn!(
                last_checked_block,
                latest_block,
                max_replay = MAX_REPLAY_BLOCKS,
                "account_events: confirmed catch-up gap exceeds replay bound; jumping to head and bumping global cache epoch"
            );
            last_checked_block = latest_block;
            floor_block = latest_block.saturating_add(1);
            cursor.store_progress(last_checked_block, floor_block);
            cursor.set_canonical_tip(None);
            processed.clear();
            pending_forward_jump = None;
            current_chunk_size = MAX_CATCHUP_BLOCK_RANGE;
            consecutive_chunk_successes = 0;
            consecutive_min_chunk_failures = 0;
            blockchain_cache::bump_global_epoch(Some(latest_block));
            if let Ok(Some(hash)) = get_block_hash_bounded(client, latest_block).await {
                cursor.set_canonical_tip(Some((latest_block, hash)));
            }
            last_progress_at = Instant::now();
            last_stall_bump_at = None;
            metrics::gauge!(LISTENER_UP_GAUGE).set(1.0);
            state.beat();
            continue;
        }

        pending_forward_jump = None;

        // Verify canonical continuity of our last scanned tip so a shallow
        // reorg that drops a grant transaction (leaving zero matching logs in
        // the replacement block) still invalidates orphaned cached grants.
        match verify_canonical_tip(client, &cursor, latest_block).await {
            CanonicalCheck::Intact => {}
            CanonicalCheck::Reorged => {
                processed.clear();
                cursor.set_canonical_tip(None);
                blockchain_cache::bump_global_epoch(Some(latest_block));
            }
            CanonicalCheck::RpcError(e) => {
                tracing::warn!("account_events: canonical tip verification failed: {e}");
            }
        }

        let mut first_chunk = true;
        let mut chunks_done = 0usize;
        let mut halving_retries = 0usize;
        while last_checked_block < latest_block && chunks_done < MAX_CHUNKS_PER_POLL {
            let (from_block, to_block) = next_chunk_range(
                last_checked_block,
                latest_block,
                current_chunk_size,
                floor_block,
                first_chunk,
            );

            let filter = Filter::new()
                .address(address)
                .event_signature(signatures.clone())
                .from_block(from_block)
                .to_block(to_block);

            match get_logs_bounded(client, &filter).await {
                Ok(logs) => {
                    let fresh = processed.filter_new(&logs, to_block);
                    if !fresh.is_empty() {
                        process_logs_with_fallback(&fresh, Some(to_block));
                    }
                    last_checked_block = to_block;
                    cursor.store_progress(last_checked_block, floor_block);
                    first_chunk = false;
                    chunks_done += 1;
                    halving_retries = 0;
                    consecutive_min_chunk_failures = 0;
                    consecutive_chunk_successes += 1;
                    if consecutive_chunk_successes >= CHUNK_GROWTH_SUCCESSES {
                        consecutive_chunk_successes = 0;
                        current_chunk_size = current_chunk_size
                            .saturating_mul(2)
                            .min(MAX_CATCHUP_BLOCK_RANGE);
                    }
                    last_progress_at = Instant::now();
                    last_stall_bump_at = None;
                    metrics::gauge!(LISTENER_UP_GAUGE).set(1.0);
                    state.beat();
                }
                Err(e) => {
                    consecutive_chunk_successes = 0;
                    metrics::gauge!(LISTENER_UP_GAUGE).set(0.0);
                    let actual_span = to_block.saturating_sub(from_block).saturating_add(1);
                    tracing::warn!(
                        block_range = format!("{from_block}..{to_block}"),
                        actual_span,
                        chunk_size = current_chunk_size,
                        "account_events: failed to query account mutation events: {e}"
                    );
                    if actual_span > MIN_CATCHUP_BLOCK_RANGE {
                        current_chunk_size = (actual_span / 2).max(MIN_CATCHUP_BLOCK_RANGE);
                        if halving_retries < MAX_HALVING_RETRIES_PER_POLL {
                            halving_retries += 1;
                            // Retry the smaller chunk immediately within this
                            // poll tick so a strict provider cap drains the
                            // backlog instead of oscillating across polls.
                            continue;
                        }
                    } else {
                        current_chunk_size = MIN_CATCHUP_BLOCK_RANGE;
                        consecutive_min_chunk_failures += 1;
                        if consecutive_min_chunk_failures >= MAX_CONSECUTIVE_MIN_CHUNK_FAILURES {
                            tracing::error!(
                                last_checked_block,
                                latest_block,
                                failures = consecutive_min_chunk_failures,
                                "account_events: eth_getLogs persistently failing at minimum chunk size; \
                                 bumping global cache epoch and advancing cursor to head"
                            );
                            last_checked_block = latest_block;
                            floor_block = latest_block.saturating_add(1);
                            cursor.store_progress(last_checked_block, floor_block);
                            cursor.set_canonical_tip(None);
                            processed.clear();
                            consecutive_min_chunk_failures = 0;
                            current_chunk_size = MAX_CATCHUP_BLOCK_RANGE;
                            blockchain_cache::bump_global_epoch(Some(latest_block));
                            last_progress_at = Instant::now();
                            last_stall_bump_at = None;
                        }
                    }
                    break;
                }
            }
        }

        if chunks_done > 0
            && let Ok(Some(hash)) = get_block_hash_bounded(client, last_checked_block).await
        {
            cursor.set_canonical_tip(Some((last_checked_block, hash)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::blockchain_cache::{CachedMeta, CachedPermission, GrantDeadline};
    use alloy::primitives::{Address, Log};
    use std::collections::HashSet;

    fn cached_with_master<T>(result: T, master: U256) -> CachedPermission<T> {
        CachedPermission::with_meta(
            result,
            GrantDeadline::Never,
            CachedMeta {
                key_gen: 0,
                master_hash: master,
                master_gen: 0,
                global_epoch: 0,
            },
        )
    }

    fn log_for<E: SolEvent>(event: &E) -> Log {
        Log {
            address: Address::ZERO,
            data: event.encode_log_data(),
        }
    }

    #[test]
    fn init_cursor_cold_start_vs_respawn_preserves_watermark_and_overlap_floor() {
        let cursor = new_block_watermark();
        // Cold start sets watermark to head - 1, floor to head, and is_cold_start = true.
        assert_eq!(cursor.init_or_resume(100), (99, 100, true));
        assert_eq!(cursor.load_watermark(), 99);
        assert_eq!(cursor.load_floor(), 100);

        // Advance progress to block 1000 while keeping original floor 100.
        cursor.store_progress(1_000, 100);

        // Re-spawn after an outage (head now 1050) resumes from 1000 AND keeps
        // floor=100 (NOT 1001!) so the 64-block overlap still re-scans 937..=1000 (#H3).
        assert_eq!(cursor.init_or_resume(1_050), (1_000, 100, false));

        // Block 0 is a genuine persisted watermark, not the unset sentinel.
        let zero_cursor = AccountEventCursor {
            watermark: AtomicU64::new(0),
            floor_block: AtomicU64::new(0),
            consecutive_init_failures: AtomicU32::new(0),
            canonical_tip: Mutex::new(None),
        };
        assert_eq!(zero_cursor.init_or_resume(50), (0, 0, false));

        // Repeated startup failures trigger protective epoch bump every 5 failures (#H2).
        for _ in 0..(MAX_CONSECUTIVE_HEAD_FAILURES - 1) {
            assert!(!cursor.record_init_failure());
        }
        assert!(cursor.record_init_failure());
        assert!(!cursor.record_init_failure());
    }

    #[test]
    fn next_chunk_range_bounds_and_applies_safe_overlap() {
        // Normal poll with 64-block overlap: cursor=200, latest=205, floor=100 -> 137..=205.
        assert_eq!(next_chunk_range(200, 205, 2000, 100, true), (137, 205));
        // Overlap clamps at floor_block so we never scan pre-boot history.
        assert_eq!(next_chunk_range(200, 205, 2000, 200, true), (200, 205));
        // Subsequent chunks in the same catch-up tick do not overlap.
        assert_eq!(next_chunk_range(100, 5000, 2000, 0, false), (101, 2100));
        // Even at minimum chunk size (10), overlap is capped at chunk/2 (5) so
        // to_block strictly advances past last_checked_block.
        let (from, to) = next_chunk_range(100, 500, MIN_CATCHUP_BLOCK_RANGE, 0, true);
        assert_eq!(from, 96);
        assert_eq!(to, 105);
        assert!(to > 100, "must make forward progress");
    }

    #[test]
    fn processed_logs_dedups_overlap_but_reprocesses_reorged_block_hash() {
        let mut tracker = ProcessedLogs::default();
        let make_log = |block_num: u64, hash_byte: u8, idx: u64| alloy::rpc::types::Log {
            inner: log_for(&ac::GroupRemoved {
                apiKeyHash: U256::from(1u64),
                groupId: U256::from(1u64),
            }),
            block_number: Some(block_num),
            block_hash: Some(B256::repeat_byte(hash_byte)),
            log_index: Some(idx),
            ..Default::default()
        };

        let log_a = make_log(100, 0xAA, 0);
        // First time seen: kept.
        assert_eq!(
            tracker.filter_new(std::slice::from_ref(&log_a), 100).len(),
            1
        );
        // Re-seen in overlap window with identical (block_hash, log_index): skipped.
        assert_eq!(
            tracker.filter_new(std::slice::from_ref(&log_a), 102).len(),
            0
        );
        // Shallow reorg at same block height with a NEW block_hash: re-processed!
        let log_reorg = make_log(100, 0xBB, 0);
        assert_eq!(
            tracker
                .filter_new(std::slice::from_ref(&log_reorg), 102)
                .len(),
            1
        );
        // Still retained within 4 * REORG_OVERLAP_BLOCKS, then pruned once aged out.
        assert_eq!(
            tracker
                .filter_new(&[], 100 + REORG_OVERLAP_BLOCKS * 4)
                .len(),
            0
        );
        assert!(!tracker.seen.is_empty());
        assert_eq!(
            tracker
                .filter_new(&[], 100 + REORG_OVERLAP_BLOCKS * 4 + 1)
                .len(),
            0
        );
        assert!(tracker.seen.is_empty());
        assert!(tracker.by_block.is_empty());
    }

    #[test]
    fn grant_events_clear_cached_denials_without_waiting_for_ttl() {
        const CHILD: &str = "CHIPOTLE_GRANT_EVENT_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "account_events::tests::grant_events_clear_cached_denials_without_waiting_for_ttl",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(stdout.contains("1 passed; 0 failed"), "{stdout}");
            return;
        }
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            blockchain_cache::init();
            let cache = blockchain_cache::get().unwrap();
            let master = U256::from(10401);
            let usage = U256::from(10402);
            let unrelated_master = U256::from(10403);
            let cid = U256::from(10404);
            let wallet = Address::ZERO;

            cache.record_master(master, master);
            cache.record_master(usage, master);
            cache.record_master(unrelated_master, unrelated_master);

            for (hash, m) in [
                (master, master),
                (usage, master),
                (unrelated_master, unrelated_master),
            ] {
                cache
                    .execute_action_cache()
                    .insert(
                        cache.execute_action_key(hash, cid),
                        cached_with_master(false, m),
                    )
                    .await;
                cache
                    .use_wallet_cache()
                    .insert(
                        cache.use_wallet_key(hash, cid, wallet),
                        cached_with_master(false, m),
                    )
                    .await;
                cache
                    .execute_and_wallet_cache()
                    .insert(
                        cache.execute_and_wallet_key(hash, cid, wallet),
                        cached_with_master((false, false), m),
                    )
                    .await;
            }

            let logs = [
                alloy::rpc::types::Log {
                    inner: log_for(&ac::ActionAddedToGroup {
                        apiKeyHash: master,
                        groupId: U256::from(1),
                        action: cid,
                    }),
                    block_number: Some(50),
                    ..Default::default()
                },
                alloy::rpc::types::Log {
                    inner: log_for(&ac::UsageApiKeySet {
                        accountApiKeyHash: master,
                        usageApiKeyHash: usage,
                    }),
                    block_number: Some(50),
                    ..Default::default()
                },
            ];
            process_logs(&logs);

            for hash in [master, usage] {
                assert_eq!(
                    cache
                        .execute_action_cache()
                        .get(&cache.execute_action_key(hash, cid))
                        .await,
                    None
                );
                assert_eq!(
                    cache
                        .use_wallet_cache()
                        .get(&cache.use_wallet_key(hash, cid, wallet))
                        .await,
                    None
                );
                assert_eq!(
                    cache
                        .execute_and_wallet_cache()
                        .get(&cache.execute_and_wallet_key(hash, cid, wallet))
                        .await,
                    None
                );
            }
            assert_eq!(
                cache
                    .execute_action_cache()
                    .get(&cache.execute_action_key(unrelated_master, cid))
                    .await,
                Some(cached_with_master(false, unrelated_master))
            );
            assert_eq!(
                cache
                    .use_wallet_cache()
                    .get(&cache.use_wallet_key(unrelated_master, cid, wallet))
                    .await,
                Some(cached_with_master(false, unrelated_master))
            );
            assert_eq!(
                cache
                    .execute_and_wallet_cache()
                    .get(&cache.execute_and_wallet_key(unrelated_master, cid, wallet))
                    .await,
                Some(cached_with_master((false, false), unrelated_master))
            );
        });
    }

    #[test]
    fn event_signatures_are_complete_and_unique() {
        let sigs = event_signatures();
        assert_eq!(sigs.len(), 16, "expected 16 WritesFacet event signatures");
        let unique: HashSet<_> = sigs.iter().collect();
        assert_eq!(unique.len(), sigs.len(), "signatures must be unique");
    }

    #[test]
    fn subscription_covers_current_writes_facet_events() {
        let source = include_str!(
            "../blockchain/lit_node_express/contracts/AccountConfigFacets/WritesFacet.sol"
        );
        let declared: HashSet<_> = source
            .lines()
            .filter_map(|line| line.trim().strip_prefix("event "))
            .map(|declaration| declaration.split('(').next().unwrap().trim())
            .collect();
        let mut covered = HashSet::new();
        macro_rules! collect_name {
            ($ev:ident, $extract:expr) => {
                covered.insert(stringify!($ev));
            };
        }
        for_each_writes_facet_event!(collect_name);
        covered.extend([
            "PkpOwnerBackfilled",
            "PathOwnerBackfilled",
            "NodeConfigurationSet",
        ]);
        assert_eq!(
            declared, covered,
            "classify new WritesFacet events for cache invalidation"
        );
    }

    #[test]
    fn wallet_removal_is_subscribed_and_decoded() {
        let account = U256::from(0x103u64);
        let signature = alloy::primitives::keccak256("WalletDerivationRemoved(uint256,address)");
        let log = Log {
            address: Address::ZERO,
            data: alloy::primitives::LogData::new_unchecked(
                vec![
                    signature,
                    B256::from(account.to_be_bytes::<32>()),
                    Address::repeat_byte(0x42).into_word(),
                ],
                Default::default(),
            ),
        };
        assert!(event_signatures().contains(&signature));
        assert_eq!(
            invalidation_from_log(&log),
            Some(EventInvalidation::Account(account))
        );
    }

    #[test]
    fn extracts_account_invalidation_from_account_wide_events() {
        let h = U256::from(0xABCDu64);

        let cases: Vec<Log> = vec![
            log_for(&ac::GroupAdded {
                apiKeyHash: h,
                groupId: U256::from(1u64),
            }),
            log_for(&ac::GroupRemoved {
                apiKeyHash: h,
                groupId: U256::from(1u64),
            }),
            log_for(&ac::GroupUpdated {
                accountApiKeyHash: h,
                groupId: U256::from(1u64),
            }),
            log_for(&ac::ActionAdded {
                accountApiKeyHash: h,
                actionHash: U256::from(2u64),
            }),
            log_for(&ac::ActionRemoved {
                accountApiKeyHash: h,
                actionHash: U256::from(2u64),
            }),
            log_for(&ac::ActionAddedToGroup {
                apiKeyHash: h,
                groupId: U256::from(1u64),
                action: U256::from(2u64),
            }),
            log_for(&ac::ActionRemovedFromGroup {
                apiKeyHash: h,
                groupId: U256::from(1u64),
                action: U256::from(2u64),
            }),
            log_for(&ac::PkpAddedToGroup {
                apiKeyHash: h,
                groupId: U256::from(1u64),
                pkpId: Address::ZERO,
            }),
            log_for(&ac::PkpRemovedFromGroup {
                apiKeyHash: h,
                groupId: U256::from(1u64),
                pkpId: Address::ZERO,
            }),
            log_for(&ac::WalletDerivationRegistered {
                apiKeyHash: h,
                pkpId: Address::ZERO,
                derivationPath: U256::from(3u64),
            }),
            log_for(&ac::AccountCreated {
                apiKeyHash: h,
                admin: Address::ZERO,
                managed: true,
            }),
            log_for(&ac::AccountConvertedToChainSecured {
                apiKeyHash: h,
                newAdminWalletAddress: Address::ZERO,
            }),
            log_for(&ac::ChainSecuredAccountOwnershipTransferred {
                apiKeyHash: h,
                previousAdminWalletAddress: Address::ZERO,
                newAdminWalletAddress: Address::ZERO,
            }),
        ];

        for log in &cases {
            assert_eq!(
                invalidation_from_log(log),
                Some(EventInvalidation::Account(h)),
                "event with topic0 {:?} should yield Account(h)",
                log.topics().first()
            );
        }
    }

    #[test]
    fn usage_key_events_target_usage_key_specifically() {
        let account = U256::from(0x1111u64);
        let usage = U256::from(0x2222u64);

        let set = log_for(&ac::UsageApiKeySet {
            accountApiKeyHash: account,
            usageApiKeyHash: usage,
        });
        assert_eq!(
            invalidation_from_log(&set),
            Some(EventInvalidation::UsageKey {
                account,
                usage_key: usage
            })
        );

        let removed = log_for(&ac::UsageApiKeyRemoved {
            accountApiKeyHash: account,
            usageApiKeyHash: usage,
        });
        assert_eq!(
            invalidation_from_log(&removed),
            Some(EventInvalidation::UsageKey {
                account,
                usage_key: usage
            })
        );
    }

    #[test]
    fn unknown_event_yields_none() {
        let debited = log_for(&ac::ApiKeyDebited {
            apiKeyHash: U256::from(7u64),
            amount: U256::from(100u64),
        });
        assert_eq!(invalidation_from_log(&debited), None);
    }

    #[test]
    fn every_signature_decodes_to_a_valid_invalidation() {
        let account = U256::from(0x5555u64);
        let usage = U256::from(1u64);
        let probes: Vec<Log> = vec![
            log_for(&ac::AccountCreated {
                apiKeyHash: account,
                admin: Address::ZERO,
                managed: false,
            }),
            log_for(&ac::AccountConvertedToChainSecured {
                apiKeyHash: account,
                newAdminWalletAddress: Address::ZERO,
            }),
            log_for(&ac::ChainSecuredAccountOwnershipTransferred {
                apiKeyHash: account,
                previousAdminWalletAddress: Address::ZERO,
                newAdminWalletAddress: Address::ZERO,
            }),
            log_for(&ac::GroupAdded {
                apiKeyHash: account,
                groupId: U256::ZERO,
            }),
            log_for(&ac::GroupUpdated {
                accountApiKeyHash: account,
                groupId: U256::ZERO,
            }),
            log_for(&ac::GroupRemoved {
                apiKeyHash: account,
                groupId: U256::ZERO,
            }),
            log_for(&ac::ActionAdded {
                accountApiKeyHash: account,
                actionHash: U256::ZERO,
            }),
            log_for(&ac::ActionRemoved {
                accountApiKeyHash: account,
                actionHash: U256::ZERO,
            }),
            log_for(&ac::ActionAddedToGroup {
                apiKeyHash: account,
                groupId: U256::ZERO,
                action: U256::ZERO,
            }),
            log_for(&ac::ActionRemovedFromGroup {
                apiKeyHash: account,
                groupId: U256::ZERO,
                action: U256::ZERO,
            }),
            log_for(&ac::PkpAddedToGroup {
                apiKeyHash: account,
                groupId: U256::ZERO,
                pkpId: Address::ZERO,
            }),
            log_for(&ac::PkpRemovedFromGroup {
                apiKeyHash: account,
                groupId: U256::ZERO,
                pkpId: Address::ZERO,
            }),
            log_for(&ac::WalletDerivationRegistered {
                apiKeyHash: account,
                pkpId: Address::ZERO,
                derivationPath: U256::ZERO,
            }),
            log_for(&ac::WalletDerivationRemoved {
                apiKeyHash: account,
                pkpId: Address::ZERO,
            }),
            log_for(&ac::UsageApiKeySet {
                accountApiKeyHash: account,
                usageApiKeyHash: usage,
            }),
            log_for(&ac::UsageApiKeyRemoved {
                accountApiKeyHash: account,
                usageApiKeyHash: usage,
            }),
        ];

        let signatures: HashSet<_> = event_signatures().into_iter().collect();
        assert_eq!(probes.len(), signatures.len());
        for log in &probes {
            let topic0 = log.topics().first().copied().expect("event has a topic0");
            assert!(
                signatures.contains(&topic0),
                "every probe's signature must be in the filter set"
            );
            let inv = invalidation_from_log(log).expect("dispatch must decode every signature");
            match inv {
                EventInvalidation::Account(h) => assert_eq!(h, account),
                EventInvalidation::UsageKey {
                    account: a,
                    usage_key: u,
                } => {
                    assert_eq!(a, account);
                    assert_eq!(u, usage);
                }
            }
        }
    }
}
