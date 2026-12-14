//! Global blockchain data cache.
//!
//! Caches the results of on-chain permission checks (`canExecuteActionWithMeta`,
//! `canUseWalletInActionWithMeta`, `canExecuteActionAndUseWalletWithMeta`), wallet
//! derivation lookups (`getWalletDerivationWithMeta`), and private-key export
//! protected wallets (`getProtectedWalletsWithMeta`), so repeated calls for the
//! same API key and parameters avoid redundant contract calls.
//!
//! # Expiry semantics
//!
//! Permission grants expire after 5 minutes without a cache hit; each read
//! renews that window, but never past the calling usage key's on-chain
//! expiration. Because the contract compares `expiration` with `block.timestamp`
//! and emits no event on expiry, each cached grant carries the key's
//! [`GrantDeadline`] returned atomically by the `*WithMeta` view: its TTL is
//! capped at the deadline on insert/update/read, and every cache hit re-checks
//! `deadline.allows(unix_now())`. Active, never-expiring grants intentionally
//! have no hard maximum wall-clock age so hot paths incur zero periodic RPC
//! overhead; timely revocation of active grants relies on local mutation hooks
//! and the supervised on-chain account-event listener. Denials expire 30 seconds
//! after insertion and reads do not extend them. Wallet derivations and
//! protected-wallet pairs keep a fixed 5-minute TTL. `try_get_with` coalesces
//! concurrent misses per key.
//!
//! # Master-keyed O(1) invalidation and block watermarks
//!
//! Each `*WithMeta` contract view returns `(value, masterAccountHash, [expiration],
//! blockNumber)` in a single `eth_call`. Watermark comparisons assume EVM
//! `block.number` shares the same height space as RPC `eth_blockNumber`,
//! `receipt.block_number`, and `log.block_number` (true on Base, OP Stack, and
//! standard EVM chains; NOT true on Arbitrum/Orbit chains where `block.number`
//! reports the L1 parent chain — enforced by the startup preflight). That
//! enables four invariants with zero hot-path RPC overhead:
//!
//! 1. **Master-keyed invalidation:** Every cache entry is bound
//!    to the calling key's generation, its owning master account's generation,
//!    and a global cache epoch. Account-level mutations (group/action/PKP/wallet
//!    changes) bump the master hash in memory in O(1) with **zero `listApiKeys`
//!    RPCs** — so invalidation cannot fail on an enumeration RPC error and covers
//!    accounts with arbitrarily many usage keys (including keys past index 1,000).
//!    Usage-key-scoped mutations (`UsageApiKeySet`, `UsageApiKeyRemoved`) bump
//!    only the affected usage key hash so sibling keys stay warm.
//! 2. **Atomic deadlines:** Usage-key expirations come from the exact
//!    same EVM state snapshot as the permission decision; there is no separate
//!    `grant_deadlines` cache and no `listApiKeys` seeding that can overwrite a
//!    shortened expiration.
//! 3. **Block-watermark freshness:** Every invalidation records
//!    the mined block number (`receipt.block_number` or `log.block_number`) as a
//!    minimum acceptable block watermark. On a cache miss, if a lagging RPC
//!    replica returns `blockNumber < required_min_block` (or if a relevant
//!    generation bumped while the RPC was in flight), the stale response is
//!    rejected and retried briefly rather than cached under the new generation.
//! 4. **Global epoch:** When the supervised account-event
//!    listener establishes its initial block cursor at startup or encounters an
//!    unrecoverable catch-up gap, [`bump_global_epoch`] invalidates all prior
//!    entries in O(1) and pins subsequent refills at or after the new head block.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::accounts::signable_contract::RPC_STEP_TIMEOUT;
use alloy::primitives::{Address, U256};
use moka::Expiry;
use moka::future::Cache;

/// Idle expiration for positive permissions and fixed TTL for wallet
/// derivations and protected-wallet pairs — 5 minutes. Permission reads renew
/// this window (capped at the key's deadline); derivations and protected
/// wallets retain their hard time-to-live cap.
const CACHE_TTL_SECS: u64 = 300;

/// TTL in seconds for negative (denied) permission results. Kept short so
/// permissions granted out-of-band (ChainSecured wallet-signed transactions
/// submitted directly on-chain) become visible quickly, while still absorbing
/// bursts of repeated unauthorized requests between contract calls.
const NEGATIVE_CACHE_TTL_SECS: u64 = 30;

/// Temporary uncacheable window applied ONLY if a locally mined mutation
/// receipt (plus its logs and receipt re-query) omits its block number so
/// read-after-write protection cannot pin a pre-mutation refill for 5 minutes.
const UNCACHEABLE_FALLBACK_WINDOW: Duration = Duration::from_secs(30);

/// Maximum entries per cache.
const MAX_CAPACITY: u64 = 100_000;

/// Maximum entries in each generation of the two-generation `key_to_master`
/// index (`curr` + `prev` <= 200,000 total). Rotating generations avoids
/// clearing all active keys at once and drops retired maps outside the lock.
const MAX_KEY_TO_MASTER_GEN_ENTRIES: usize = 100_000;

/// Maximum entries in `generations` before compacting behind a `global_epoch`
/// bump + monotonic `global_min_block` preservation (dropping the retired map
/// outside the write lock). Prevents unbounded growth under permissionless
/// event churn while guaranteeing no prior cached entry can ever resurrect.
const MAX_GENERATIONS_ENTRIES: usize = 500_000;

/// Bounded retry attempts when a cold-miss `eth_call` lands on a lagging RPC
/// replica behind a known invalidation block watermark (or races an in-flight
/// invalidation).
const STALE_READ_MAX_ATTEMPTS: usize = 5;

/// Backoff delays between retries when a cold-miss `eth_call` observes a stale
/// block number behind an invalidation watermark. Totals 3.25s (> 1.5 Base
/// blocks) so a 1-block lagging replica or pre-confirmed receipt has time to
/// seal without turning the first cold read after a write into an error.
const STALE_READ_BACKOFFS_MS: [u64; STALE_READ_MAX_ATTEMPTS - 1] = [250, 500, 1_000, 1_500];

/// Overall wall-clock deadline across all attempts of a single cold-miss fetch,
/// ensuring stalled RPCs or repeated retries cannot pin coalesced waiters
/// indefinitely.
const COLD_FILL_DEADLINE: Duration = Duration::from_secs(20);

/// TTL for a permission result: full TTL when authorized, short when denied.
fn permission_ttl(authorized: bool) -> Duration {
    if authorized {
        Duration::from_secs(CACHE_TTL_SECS)
    } else {
        Duration::from_secs(NEGATIVE_CACHE_TTL_SECS)
    }
}

/// Wall-clock time since the Unix epoch, the timebase of on-chain expirations.
/// A clock set before the epoch leaves no time before any deadline.
fn unix_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::MAX)
}

/// Absolute deadline for serving a cached grant: the calling usage key's
/// on-chain `expiration`.
///
/// Mirrors `ViewsFacet._isExpired`: a key with a non-zero expiration
/// authorizes nothing once `block.timestamp >= expiration`, and `0` never
/// expires. Deadlines are compared with this node's wall clock, which can
/// differ from block timestamps by a few seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantDeadline {
    /// The key never expires, or the result grants nothing.
    Never,
    /// No grant is served at or after this time since the Unix epoch.
    At(Duration),
}

impl GrantDeadline {
    /// Deadline for a usage key's on-chain `expiration` in Unix seconds.
    pub fn from_expiration(expiration: U256) -> Self {
        if expiration.is_zero() {
            Self::Never
        } else {
            Self::At(Duration::from_secs(expiration.saturating_to::<u64>()))
        }
    }

    /// Whether a grant may still be served at `now` (time since the epoch).
    pub fn allows(&self, now: Duration) -> bool {
        match self {
            Self::Never => true,
            Self::At(deadline) => now < *deadline,
        }
    }

    /// Cap `ttl` so an entry inserted or read at `now` expires by the deadline.
    fn cap(&self, ttl: Duration, now: Duration) -> Duration {
        match self {
            Self::Never => ttl,
            Self::At(deadline) => ttl.min(deadline.saturating_sub(now)),
        }
    }
}

/// Result of an on-chain permission check stored by the permission caches.
pub trait PermissionResult: Clone + Send + Sync + 'static {
    /// Whether the request may proceed. Such grants get the full TTL and
    /// reads renew it; anything else is cached as a denial.
    fn is_grant(&self) -> bool;

    /// Whether any part of the result authorizes something, so it must not be
    /// served past the key's deadline.
    fn grants_any(&self) -> bool;
}

impl PermissionResult for bool {
    fn is_grant(&self) -> bool {
        *self
    }

    fn grants_any(&self) -> bool {
        *self
    }
}

/// `(can_execute, can_use_wallet)`: the request only proceeds when both are
/// true, but `can_execute` alone is still an execution grant.
impl PermissionResult for (bool, bool) {
    fn is_grant(&self) -> bool {
        self.0 && self.1
    }

    fn grants_any(&self) -> bool {
        self.0 || self.1
    }
}

/// Key-generation, master-account, and global-epoch metadata embedded in every
/// cached value so hit-time and post-coalesce verification remain exact even
/// if `key_to_master` was cold/rotated or a usage-key revocation landed while
/// a coalesced waiter was suspended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CachedMeta {
    pub key_gen: u64,
    pub master_hash: U256,
    pub master_gen: u64,
    pub global_epoch: u64,
}

/// A cached permission result, its grant deadline, and its invalidation metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachedPermission<T> {
    pub result: T,
    pub deadline: GrantDeadline,
    pub meta: CachedMeta,
}

impl<T> CachedPermission<T> {
    pub fn with_meta(result: T, deadline: GrantDeadline, meta: CachedMeta) -> Self {
        Self {
            result,
            deadline,
            meta,
        }
    }
}

impl<T: PermissionResult> CachedPermission<T> {
    /// TTL from `now`: full for grants, short for denials, capped at the
    /// deadline.
    fn ttl(&self, now: Duration) -> Duration {
        self.deadline
            .cap(permission_ttl(self.result.is_grant()), now)
    }
}

/// A cached non-permission value (`wallet_derivation`, `protected_wallets`)
/// paired with its invalidation metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachedValue<T> {
    pub value: T,
    pub meta: CachedMeta,
}

impl<T> CachedValue<T> {
    pub fn new(value: T, meta: CachedMeta) -> Self {
        Self { value, meta }
    }
}

/// Atomic result of a `*WithMeta` contract view call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetaRead<T> {
    pub value: T,
    pub master_hash: U256,
    pub expiration: U256,
    pub block_number: u64,
}

/// Compact, zero-allocation cache key for `can_execute_action`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExecuteActionKey {
    pub api_key_hash: U256,
    pub key_gen: u64,
    pub master_gen: u64,
    pub global_epoch: u64,
    pub cid_hash: U256,
}

/// Compact, zero-allocation cache key for `can_use_wallet_in_action`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UseWalletKey {
    pub api_key_hash: U256,
    pub key_gen: u64,
    pub master_gen: u64,
    pub global_epoch: u64,
    pub cid_hash: U256,
    pub wallet: Address,
}

/// Compact, zero-allocation cache key for `can_execute_action_and_use_wallet`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExecuteAndWalletKey {
    pub api_key_hash: U256,
    pub key_gen: u64,
    pub master_gen: u64,
    pub global_epoch: u64,
    pub cid_hash: U256,
    pub wallet: Address,
}

/// Compact, zero-allocation cache key for `get_wallet_derivation`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WalletDerivationKey {
    pub api_key_hash: U256,
    pub key_gen: u64,
    pub master_gen: u64,
    pub global_epoch: u64,
    pub wallet: Address,
}

/// Compact, zero-allocation cache key for `protected_wallets`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProtectedWalletsKey {
    pub api_key_hash: U256,
    pub key_gen: u64,
    pub master_gen: u64,
    pub global_epoch: u64,
}

/// Per-entry expiry for the permission caches. Denials expire after
/// `NEGATIVE_CACHE_TTL_SECS` and reads do not extend them. Grants get
/// `CACHE_TTL_SECS` and each read renews it. Every TTL is capped at the
/// entry's deadline, so renewal cannot carry a grant past the key's expiry.
struct PermissionExpiry;

impl<K, T: PermissionResult> Expiry<K, CachedPermission<T>> for PermissionExpiry {
    fn expire_after_create(
        &self,
        _key: &K,
        value: &CachedPermission<T>,
        _created_at: Instant,
    ) -> Option<Duration> {
        Some(value.ttl(unix_now()))
    }

    fn expire_after_update(
        &self,
        _key: &K,
        value: &CachedPermission<T>,
        _updated_at: Instant,
        _duration_until_expiry: Option<Duration>,
    ) -> Option<Duration> {
        Some(value.ttl(unix_now()))
    }

    fn expire_after_read(
        &self,
        _key: &K,
        value: &CachedPermission<T>,
        _read_at: Instant,
        duration_until_expiry: Option<Duration>,
        _last_modified_at: Instant,
    ) -> Option<Duration> {
        if value.result.is_grant() {
            Some(value.ttl(unix_now()))
        } else {
            duration_until_expiry
        }
    }
}

/// Per-hash generation counter, minimum acceptable block watermark, last
/// invalidation sequence number, and optional short uncacheable window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct GenState {
    generation: u64,
    min_block: u64,
    /// Monotonic `InvalidationState::bumps` sequence when this hash was last
    /// bumped, allowing cold reads whose master was not known up front to
    /// detect concurrent invalidations on THIS master without false retries
    /// from unrelated accounts.
    last_bump_seq: u64,
    /// Set briefly only when a local write receipt omitted its block number,
    /// keeping reads uncached until a confirmed block watermark arrives or
    /// the short fallback window elapses.
    uncacheable_until: Option<Instant>,
}

/// All invalidation state protected by a single `RwLock` so every hot-path
/// lookup takes one read lock and every invalidation updates generation,
/// watermark, and index atomically.
#[derive(Default)]
struct InvalidationState {
    /// Per-hash generation, watermark, and bump sequence. Keyed by `U256`
    /// directly and compacted safely behind a `global_epoch` bump if it ever
    /// reaches `MAX_GENERATIONS_ENTRIES`.
    generations: HashMap<U256, GenState>,
    /// Maximum `min_block` across entries in `generations`, maintained in O(1)
    /// so compaction preserves every watermark without scanning the map.
    max_hash_min_block: u64,
    /// Two-generation fast-path index mapping a calling key hash to its owning
    /// master hash (`curr` + `prev`). Rotating `curr -> prev` avoids clearing
    /// all active keys at once and drops retired maps outside the lock.
    key_to_master: HashMap<U256, U256>,
    key_to_master_prev: HashMap<U256, U256>,
    /// Global cache epoch bumped when the event listener establishes its
    /// initial cursor, compacts `generations`, or recovers from an unreplayable
    /// gap.
    global_epoch: u64,
    /// Global minimum acceptable block number accompanying `global_epoch`.
    global_min_block: u64,
    /// Monotonic counter of every generation or global-epoch bump.
    bumps: u64,
}

impl InvalidationState {
    fn gen_state(&self, hash: U256) -> GenState {
        self.generations.get(&hash).copied().unwrap_or_default()
    }

    fn lookup_master(&self, api_key_hash: U256) -> Option<U256> {
        self.key_to_master
            .get(&api_key_hash)
            .or_else(|| self.key_to_master_prev.get(&api_key_hash))
            .copied()
    }

    fn is_hash_uncacheable(&self, hash: U256) -> bool {
        self.generations
            .get(&hash)
            .and_then(|g| g.uncacheable_until)
            .is_some_and(|until| Instant::now() < until)
    }

    fn is_pair_uncacheable(&self, api_key_hash: U256, master_hash: U256) -> bool {
        self.is_hash_uncacheable(api_key_hash)
            || (master_hash != api_key_hash && self.is_hash_uncacheable(master_hash))
    }

    fn snapshot(&self, api_key_hash: U256) -> VersionSnapshot {
        let key_state = self.gen_state(api_key_hash);
        let key_gen = key_state.generation;
        let master_hash = self.lookup_master(api_key_hash);
        let (master_gen, master_uncacheable) = match master_hash {
            Some(m) if m == api_key_hash => (key_gen, false),
            Some(m) => {
                let ms = self.gen_state(m);
                (
                    ms.generation,
                    ms.uncacheable_until.is_some_and(|u| Instant::now() < u),
                )
            }
            None => (0, false),
        };
        let key_uncacheable = key_state
            .uncacheable_until
            .is_some_and(|u| Instant::now() < u);
        VersionSnapshot {
            key_gen,
            master_hash,
            master_gen,
            global_epoch: self.global_epoch,
            bumps: self.bumps,
            uncacheable: key_uncacheable || master_uncacheable,
        }
    }

    fn required_min_block(&self, api_key_hash: U256, master_hash: U256) -> u64 {
        let key_min = self.gen_state(api_key_hash).min_block;
        let master_min = if master_hash == api_key_hash {
            key_min
        } else {
            self.gen_state(master_hash).min_block
        };
        key_min.max(master_min).max(self.global_min_block)
    }

    fn check_read(
        &self,
        api_key_hash: U256,
        master_hash: U256,
        block_number: u64,
        pre: &VersionSnapshot,
    ) -> ReadValidation {
        if master_hash.is_zero() {
            return ReadValidation::ZeroMasterHash;
        }
        let required_min_block = self.required_min_block(api_key_hash, master_hash);
        if block_number < required_min_block {
            return ReadValidation::Lagging {
                block_number,
                required_min_block,
            };
        }

        let key_state = self.gen_state(api_key_hash);
        let cur_key_gen = key_state.generation;
        let master_state = if master_hash == api_key_hash {
            key_state
        } else {
            self.gen_state(master_hash)
        };
        let cur_master_gen = master_state.generation;
        let cur_global_epoch = self.global_epoch;

        let raced = cur_key_gen != pre.key_gen
            || cur_global_epoch != pre.global_epoch
            || match pre.master_hash {
                Some(m) if m == master_hash => cur_master_gen != pre.master_gen,
                // Master was not known (or changed) when the RPC started: check
                // whether THIS discovered master (not an unrelated account) was
                // invalidated after `pre.bumps`.
                _ => master_state.last_bump_seq > pre.bumps,
            };
        if raced {
            return ReadValidation::RacedInvalidation;
        }

        let cacheable = !self.is_pair_uncacheable(api_key_hash, master_hash);
        ReadValidation::Fresh {
            meta: CachedMeta {
                key_gen: cur_key_gen,
                master_hash,
                master_gen: cur_master_gen,
                global_epoch: cur_global_epoch,
            },
            cacheable,
        }
    }

    fn has_current_master_mappings(&self, api_key_hash: U256, master_hash: U256) -> bool {
        self.key_to_master.get(&api_key_hash) == Some(&master_hash)
            && (master_hash == api_key_hash
                || self.key_to_master.get(&master_hash) == Some(&master_hash))
    }

    /// Record `api_key_hash -> master_hash` in the current generation, rotating
    /// to `prev` if full and returning any retired map for deallocation outside
    /// the write lock.
    fn record_master(
        &mut self,
        api_key_hash: U256,
        master_hash: U256,
    ) -> Option<HashMap<U256, U256>> {
        if master_hash.is_zero() {
            return None;
        }
        let mut retired = None;
        if self.key_to_master.len() >= MAX_KEY_TO_MASTER_GEN_ENTRIES
            && !self.key_to_master.contains_key(&api_key_hash)
        {
            let prev_curr = std::mem::take(&mut self.key_to_master);
            retired = Some(std::mem::replace(&mut self.key_to_master_prev, prev_curr));
        }
        self.key_to_master_prev.remove(&api_key_hash);
        self.key_to_master.insert(api_key_hash, master_hash);
        retired
    }

    fn remove_master_mapping(&mut self, hash: U256) {
        self.key_to_master.remove(&hash);
        self.key_to_master_prev.remove(&hash);
    }

    /// Compact `generations` if it exceeds `MAX_GENERATIONS_ENTRIES`, bumping
    /// `global_epoch` (making all prior moka entries unreachable) and advancing
    /// `global_min_block` so no watermark is ever lost. Returns the retired map
    /// so the caller drops it outside the write lock.
    fn maybe_compact_generations(&mut self, target_hash: U256) -> Option<HashMap<U256, GenState>> {
        if self.generations.len() < MAX_GENERATIONS_ENTRIES
            || self.generations.contains_key(&target_hash)
        {
            return None;
        }
        self.global_epoch = self.global_epoch.wrapping_add(1);
        self.global_min_block = self.global_min_block.max(self.max_hash_min_block);
        self.max_hash_min_block = 0;
        self.bumps = self.bumps.wrapping_add(1);
        Some(std::mem::take(&mut self.generations))
    }

    fn bump_hash(
        &mut self,
        hash: U256,
        min_block: Option<u64>,
        clear_master_mapping: bool,
        uncacheable_until: Option<Instant>,
    ) -> (u64, u64, Option<HashMap<U256, GenState>>) {
        let retired = self.maybe_compact_generations(hash);
        self.bumps = self.bumps.wrapping_add(1);
        let bump_seq = self.bumps;

        let entry = self.generations.entry(hash).or_default();
        entry.generation = entry.generation.wrapping_add(1);
        entry.last_bump_seq = bump_seq;
        if let Some(block) = min_block {
            entry.min_block = entry.min_block.max(block);
            self.max_hash_min_block = self.max_hash_min_block.max(entry.min_block);
            // A real confirmed block watermark supersedes any temporary
            // uncacheable fallback window.
            entry.uncacheable_until = None;
        } else if let Some(until) = uncacheable_until {
            entry.uncacheable_until = Some(match entry.uncacheable_until {
                Some(existing) => existing.max(until),
                None => until,
            });
        }
        let next = entry.generation;
        let next_min_block = entry.min_block;
        if clear_master_mapping {
            self.remove_master_mapping(hash);
        }
        (next, next_min_block, retired)
    }

    /// Clear any stale `hash -> other_master` mapping without inserting into
    /// `key_to_master` (handles squat eviction where a former usage key becomes
    /// its own master while preventing permissionless event spam from filling
    /// `key_to_master`).
    fn clear_non_self_master_mapping(&mut self, hash: U256) {
        if matches!(self.key_to_master.get(&hash), Some(&m) if m != hash) {
            self.key_to_master.remove(&hash);
        }
        if matches!(self.key_to_master_prev.get(&hash), Some(&m) if m != hash) {
            self.key_to_master_prev.remove(&hash);
        }
    }

    fn bump_global_epoch(&mut self, min_block: Option<u64>) -> (u64, u64) {
        self.global_epoch = self.global_epoch.wrapping_add(1);
        if let Some(block) = min_block {
            self.global_min_block = self.global_min_block.max(block);
        }
        self.bumps = self.bumps.wrapping_add(1);
        (self.global_epoch, self.global_min_block)
    }

    /// Reset block watermarks on a confirmed deep reorg or chain reset while
    /// bumping `global_epoch` (invalidating every warm entry in O(1)) and
    /// preserving any local writes committed after `preserve_after_seq` (i.e.
    /// during the backward-reset confirmation window). Returns the retired
    /// `generations` map so it is dropped outside the write lock.
    fn reset_global_epoch_preserving_after(
        &mut self,
        block: u64,
        preserve_after_seq: u64,
    ) -> (u64, u64, HashMap<U256, GenState>) {
        self.global_epoch = self.global_epoch.wrapping_add(1);
        self.global_min_block = block;
        self.bumps = self.bumps.wrapping_add(1);

        let old = std::mem::take(&mut self.generations);
        self.max_hash_min_block = 0;

        // If any hash was invalidated after `preserve_after_seq` (during the
        // confirmation window), retain its watermark in the fresh map.
        if preserve_after_seq < self.bumps.saturating_sub(1) {
            for (&hash, &state) in &old {
                if state.last_bump_seq > preserve_after_seq {
                    self.max_hash_min_block = self.max_hash_min_block.max(state.min_block);
                    self.generations.insert(hash, state);
                }
            }
        }

        (self.global_epoch, self.global_min_block, old)
    }
}

/// Point-in-time snapshot of a key's generations and global epoch captured
/// under a single read lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VersionSnapshot {
    pub(crate) key_gen: u64,
    pub(crate) master_hash: Option<U256>,
    pub(crate) master_gen: u64,
    pub(crate) global_epoch: u64,
    pub(crate) bumps: u64,
    pub(crate) uncacheable: bool,
}

/// Outcome of validating a `*WithMeta` read against current invalidation state.
enum ReadValidation {
    /// The read is at or after every relevant block watermark and no relevant
    /// generation changed while it was in flight. Safe to serve (and cache
    /// when `cacheable` is true).
    Fresh { meta: CachedMeta, cacheable: bool },
    /// The read came from a lagging RPC node (`block_number < required_min_block`).
    Lagging {
        block_number: u64,
        required_min_block: u64,
    },
    /// A relevant generation or global epoch bumped while this read was in
    /// flight (covers same-block / pre-confirmation races).
    RacedInvalidation,
    /// The contract/RPC returned a zero `masterAccountHash`, which no live
    /// `*WithMeta` view ever emits. Fail closed rather than caching an entry
    /// that cannot be invalidated by master account.
    ZeroMasterHash,
}

/// Caches blockchain permission check results with master-keyed invalidation
/// and block-watermark freshness enforcement.
pub struct BlockchainCache {
    /// `can_execute_action` results.
    execute_action: Cache<ExecuteActionKey, CachedPermission<bool>>,
    /// `can_use_wallet_in_action` results.
    use_wallet: Cache<UseWalletKey, CachedPermission<bool>>,
    /// `can_execute_action_and_use_wallet` results.
    execute_and_wallet: Cache<ExecuteAndWalletKey, CachedPermission<(bool, bool)>>,
    /// `get_wallet_derivation` results.
    wallet_derivation: Cache<WalletDerivationKey, CachedValue<U256>>,
    /// Admin and effective billing wallets for the private-key export guard.
    protected_wallets: Cache<ProtectedWalletsKey, CachedValue<(Address, Address)>>,
    /// Generations, block watermarks, `key_to_master` index, and global epoch.
    state: RwLock<InvalidationState>,
    /// Delay schedule used between stale-read retries (overridable in unit tests).
    retry_backoffs: [Duration; STALE_READ_MAX_ATTEMPTS - 1],
    /// Per-attempt timeout bounding each cold-miss metadata fetch.
    fetch_timeout: Duration,
    /// Overall wall-clock deadline across retries of a single cold-miss fill.
    cold_fill_deadline: Duration,
}

impl BlockchainCache {
    fn new() -> Self {
        Self::with_timeouts(
            STALE_READ_BACKOFFS_MS.map(Duration::from_millis),
            RPC_STEP_TIMEOUT,
            COLD_FILL_DEADLINE,
        )
    }

    #[cfg(test)]
    fn with_retry_backoffs(retry_backoffs: [Duration; STALE_READ_MAX_ATTEMPTS - 1]) -> Self {
        Self::with_timeouts(retry_backoffs, RPC_STEP_TIMEOUT, COLD_FILL_DEADLINE)
    }

    fn with_timeouts(
        retry_backoffs: [Duration; STALE_READ_MAX_ATTEMPTS - 1],
        fetch_timeout: Duration,
        cold_fill_deadline: Duration,
    ) -> Self {
        let ttl = Duration::from_secs(CACHE_TTL_SECS);
        // Permission expiry renews grants on reads, never past their deadline,
        // and leaves denials fixed. Do not add a hard TTL: it would cap the
        // sliding window of keys that never expire.
        let execute_action = Cache::builder()
            .max_capacity(MAX_CAPACITY)
            .expire_after(PermissionExpiry)
            .build();
        let use_wallet = Cache::builder()
            .max_capacity(MAX_CAPACITY)
            .expire_after(PermissionExpiry)
            .build();
        let execute_and_wallet = Cache::builder()
            .max_capacity(MAX_CAPACITY)
            .expire_after(PermissionExpiry)
            .build();
        let wallet_derivation = Cache::builder()
            .max_capacity(MAX_CAPACITY)
            .time_to_idle(ttl)
            .time_to_live(ttl)
            .build();
        let protected_wallets = Cache::builder()
            .max_capacity(MAX_CAPACITY)
            .time_to_live(ttl)
            .build();
        Self {
            execute_action,
            use_wallet,
            execute_and_wallet,
            wallet_derivation,
            protected_wallets,
            state: RwLock::new(InvalidationState::default()),
            retry_backoffs,
            fetch_timeout,
            cold_fill_deadline,
        }
    }

    fn read_state(&self) -> std::sync::RwLockReadGuard<'_, InvalidationState> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_state(&self) -> std::sync::RwLockWriteGuard<'_, InvalidationState> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Snapshot the calling key's current generations, known master, and global epoch.
    pub(crate) fn snapshot(&self, api_key_hash: U256) -> VersionSnapshot {
        self.read_state().snapshot(api_key_hash)
    }

    /// Read the current generation for a hash (0 if unseen).
    #[cfg(test)]
    pub(crate) fn generation(&self, hash: U256) -> u64 {
        self.read_state().gen_state(hash).generation
    }

    /// Read the current minimum acceptable block watermark for a hash (0 if none).
    #[cfg(test)]
    fn min_block(&self, hash: U256) -> u64 {
        self.read_state().gen_state(hash).min_block
    }

    /// Look up the cached master account hash for `api_key_hash`, if known.
    pub(crate) fn known_master(&self, api_key_hash: U256) -> Option<U256> {
        self.read_state().lookup_master(api_key_hash)
    }

    /// Read the current global epoch.
    #[cfg(test)]
    pub(crate) fn global_epoch(&self) -> u64 {
        self.read_state().global_epoch
    }

    /// Record a verified `api_key_hash -> master_hash` mapping (dropping any
    /// rotated map outside the write lock).
    #[cfg(test)]
    pub(crate) fn record_master(&self, api_key_hash: U256, master_hash: U256) {
        let retired = { self.write_state().record_master(api_key_hash, master_hash) };
        drop(retired);
    }

    /// Current monotonic invalidation bump sequence number.
    pub(crate) fn current_bump_seq(&self) -> u64 {
        self.read_state().bumps
    }

    /// Build a cache key for `can_execute_action`.
    pub fn execute_action_key(&self, api_key_hash: U256, cid_hash: U256) -> ExecuteActionKey {
        let snap = self.snapshot(api_key_hash);
        ExecuteActionKey {
            api_key_hash,
            key_gen: snap.key_gen,
            master_gen: snap.master_gen,
            global_epoch: snap.global_epoch,
            cid_hash,
        }
    }

    /// Build a cache key for `can_use_wallet_in_action`.
    pub fn use_wallet_key(
        &self,
        api_key_hash: U256,
        cid_hash: U256,
        wallet: Address,
    ) -> UseWalletKey {
        let snap = self.snapshot(api_key_hash);
        UseWalletKey {
            api_key_hash,
            key_gen: snap.key_gen,
            master_gen: snap.master_gen,
            global_epoch: snap.global_epoch,
            cid_hash,
            wallet,
        }
    }

    /// Build a cache key for `can_execute_action_and_use_wallet`.
    pub fn execute_and_wallet_key(
        &self,
        api_key_hash: U256,
        cid_hash: U256,
        wallet: Address,
    ) -> ExecuteAndWalletKey {
        let snap = self.snapshot(api_key_hash);
        ExecuteAndWalletKey {
            api_key_hash,
            key_gen: snap.key_gen,
            master_gen: snap.master_gen,
            global_epoch: snap.global_epoch,
            cid_hash,
            wallet,
        }
    }

    /// Build a cache key for `get_wallet_derivation`.
    pub fn wallet_derivation_key(
        &self,
        api_key_hash: U256,
        wallet: Address,
    ) -> WalletDerivationKey {
        let snap = self.snapshot(api_key_hash);
        WalletDerivationKey {
            api_key_hash,
            key_gen: snap.key_gen,
            master_gen: snap.master_gen,
            global_epoch: snap.global_epoch,
            wallet,
        }
    }

    /// Build a cache key for `protected_wallets`.
    pub fn protected_wallets_key(&self, api_key_hash: U256) -> ProtectedWalletsKey {
        let snap = self.snapshot(api_key_hash);
        ProtectedWalletsKey {
            api_key_hash,
            key_gen: snap.key_gen,
            master_gen: snap.master_gen,
            global_epoch: snap.global_epoch,
        }
    }

    /// Reference to the `can_execute_action` cache.
    pub fn execute_action_cache(&self) -> &Cache<ExecuteActionKey, CachedPermission<bool>> {
        &self.execute_action
    }

    /// Reference to the `can_use_wallet_in_action` cache.
    pub fn use_wallet_cache(&self) -> &Cache<UseWalletKey, CachedPermission<bool>> {
        &self.use_wallet
    }

    /// Reference to the `can_execute_action_and_use_wallet` cache.
    pub fn execute_and_wallet_cache(
        &self,
    ) -> &Cache<ExecuteAndWalletKey, CachedPermission<(bool, bool)>> {
        &self.execute_and_wallet
    }

    /// Reference to the `get_wallet_derivation` cache.
    pub fn wallet_derivation_cache(&self) -> &Cache<WalletDerivationKey, CachedValue<U256>> {
        &self.wallet_derivation
    }

    /// Reference to the `protected_wallets` cache.
    pub fn protected_wallets_cache(
        &self,
    ) -> &Cache<ProtectedWalletsKey, CachedValue<(Address, Address)>> {
        &self.protected_wallets
    }

    /// Verify that a cached value's embedded [`CachedMeta`] still matches the
    /// current key generation, master generation, master ownership, and global
    /// epoch.
    ///
    /// Fast path: when `snap` already resolved the same `master_hash` as `meta`,
    /// no second lock is needed. Explicit master mismatches (`Some(other)`) and
    /// zero `master_hash` entries are always rejected.
    fn is_meta_fresh(&self, api_key_hash: U256, snap: &VersionSnapshot, meta: &CachedMeta) -> bool {
        if meta.key_gen != snap.key_gen
            || meta.global_epoch != snap.global_epoch
            || meta.master_hash.is_zero()
        {
            return false;
        }
        match snap.master_hash {
            Some(m) if m == meta.master_hash => meta.master_gen == snap.master_gen,
            // Explicit ownership mismatch (e.g. key rebound from master A to B):
            // never accept an entry cached under the previous master.
            Some(_) => false,
            None => {
                let state = self.read_state();
                meta.key_gen == state.gen_state(api_key_hash).generation
                    && meta.global_epoch == state.global_epoch
                    && meta.master_gen == state.gen_state(meta.master_hash).generation
                    && state
                        .lookup_master(api_key_hash)
                        .is_none_or(|m| m == meta.master_hash)
            }
        }
    }

    /// Validate a completed `*WithMeta` read against the current invalidation
    /// state and the pre-call snapshot `pre`.
    ///
    /// Takes only the read lock when `key_to_master` already holds the
    /// verified mappings, upgrading to a write lock (and re-validating) only
    /// when a new or changed mapping needs to be recorded. If a validated read
    /// discovers that `api_key_hash` changed ownership from an earlier master
    /// to a new one, bumps `api_key_hash`'s generation atomically so entries
    /// cached under the previous master become unreachable immediately.
    fn validate_read(
        &self,
        api_key_hash: U256,
        master_hash: U256,
        block_number: u64,
        pre: &VersionSnapshot,
    ) -> ReadValidation {
        {
            let state = self.read_state();
            let validation = state.check_read(api_key_hash, master_hash, block_number, pre);
            match validation {
                ReadValidation::Fresh { .. }
                    if state.has_current_master_mappings(api_key_hash, master_hash) =>
                {
                    return validation;
                }
                ReadValidation::Fresh { .. } => {}
                other => return other,
            }
        }

        let (validation, retired_a, retired_b, retired_gens) = {
            let mut state = self.write_state();
            let mut validation = state.check_read(api_key_hash, master_hash, block_number, pre);
            let mut retired_a = None;
            let mut retired_b = None;
            let mut retired_gens = None;

            if let ReadValidation::Fresh {
                ref mut meta,
                cacheable: _,
            } = validation
            {
                let ownership_changed = state
                    .lookup_master(api_key_hash)
                    .is_some_and(|prev| prev != master_hash);
                if ownership_changed {
                    let (next_key_gen, _, r_gens) =
                        state.bump_hash(api_key_hash, Some(block_number), false, None);
                    retired_gens = r_gens;
                    meta.key_gen = next_key_gen;
                    if master_hash == api_key_hash {
                        meta.master_gen = next_key_gen;
                    }
                    meta.global_epoch = state.global_epoch;
                }
                retired_a = state.record_master(api_key_hash, master_hash);
                if master_hash != api_key_hash {
                    retired_b = state.record_master(master_hash, master_hash);
                }
            }
            (validation, retired_a, retired_b, retired_gens)
        };
        drop(retired_a);
        drop(retired_b);
        drop(retired_gens);
        validation
    }

    /// Execute a `*WithMeta` read with bounded per-attempt timeouts, an overall
    /// cold-fill deadline, and bounded retries if a lagging RPC replica answers
    /// from a block older than a known invalidation watermark or if a relevant
    /// generation bumps while the call is in flight.
    ///
    /// Fails closed (returns `Err`) if the RPC times out or remains behind the
    /// watermark across all attempts, so a stale pre-revocation response is
    /// never served or cached.
    async fn fetch_validated<T, F, Fut>(
        &self,
        api_key_hash: U256,
        fetch: &F,
    ) -> anyhow::Result<(MetaRead<T>, CachedMeta, bool)>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = anyhow::Result<MetaRead<T>>>,
    {
        let deadline = Instant::now() + self.cold_fill_deadline;
        let mut attempt = 0usize;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                tracing::warn!(
                    api_key_hash = %api_key_hash,
                    attempts = attempt,
                    "blockchain_cache: cold permission fill exceeded overall deadline; failing closed"
                );
                anyhow::bail!(
                    "blockchain verification timed out while waiting for fresh state; please retry"
                );
            }

            let pre = self.snapshot(api_key_hash);
            let step_budget = remaining.min(self.fetch_timeout);
            let read = match tokio::time::timeout(step_budget, fetch()).await {
                Ok(Ok(read)) => read,
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    tracing::warn!(
                        api_key_hash = %api_key_hash,
                        attempt = attempt + 1,
                        timeout = ?step_budget,
                        "blockchain_cache: metadata RPC fetch timed out; failing closed"
                    );
                    anyhow::bail!(
                        "blockchain permission read timed out after {step_budget:?}; please retry"
                    );
                }
            };

            match self.validate_read(api_key_hash, read.master_hash, read.block_number, &pre) {
                ReadValidation::Fresh { meta, cacheable } => return Ok((read, meta, cacheable)),
                ReadValidation::ZeroMasterHash => {
                    tracing::warn!(
                        api_key_hash = %api_key_hash,
                        block_number = read.block_number,
                        "blockchain_cache: contract view returned zero master account hash; failing closed"
                    );
                    anyhow::bail!("contract view returned invalid zero master account hash");
                }
                ReadValidation::Lagging {
                    block_number,
                    required_min_block,
                } => {
                    if let Some(&delay) = self.retry_backoffs.get(attempt) {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            anyhow::bail!(
                                "blockchain state temporarily lagging behind recent account update; please retry"
                            );
                        }
                        tracing::debug!(
                            api_key_hash = %api_key_hash,
                            block_number,
                            required_min_block,
                            attempt = attempt + 1,
                            "blockchain_cache: lagging RPC read behind invalidation watermark; retrying"
                        );
                        tokio::time::sleep(delay.min(rem)).await;
                        attempt += 1;
                    } else {
                        tracing::warn!(
                            api_key_hash = %api_key_hash,
                            block_number,
                            required_min_block,
                            attempts = STALE_READ_MAX_ATTEMPTS,
                            "blockchain_cache: RPC remained behind invalidation watermark; failing closed"
                        );
                        anyhow::bail!(
                            "blockchain state temporarily lagging behind recent account update; please retry"
                        );
                    }
                }
                ReadValidation::RacedInvalidation => {
                    if let Some(&delay) = self.retry_backoffs.get(attempt) {
                        tracing::debug!(
                            api_key_hash = %api_key_hash,
                            attempt = attempt + 1,
                            "blockchain_cache: invalidation occurred during RPC read; retrying"
                        );
                        if !delay.is_zero() {
                            let rem = deadline.saturating_duration_since(Instant::now());
                            let race_backoff = Duration::from_millis(10 * (attempt as u64 + 1));
                            tokio::time::sleep(race_backoff.min(rem)).await;
                        }
                        attempt += 1;
                    } else {
                        tracing::warn!(
                            api_key_hash = %api_key_hash,
                            attempts = STALE_READ_MAX_ATTEMPTS,
                            "blockchain_cache: permission read raced concurrent invalidations across all attempts"
                        );
                        anyhow::bail!(
                            "account permissions updated concurrently during verification; please retry"
                        );
                    }
                }
            }
        }
    }

    /// Serve a permission decision from `cache`, fetching and validating via
    /// `fetch` on a miss.
    ///
    /// Hot path (warm hit): one `RwLock::read` + one moka lookup + wall-clock
    /// deadline check — zero allocations and zero RPCs.
    ///
    /// Cold miss: coalesced via `try_get_with`, validates `block_number >=
    /// required_min_block` and in-flight generations, populates `key_to_master`,
    /// re-verifies all three versions (`key_gen`, `master_gen`, `global_epoch`)
    /// for coalesced waiters, and caches the decision paired with its atomic
    /// `GrantDeadline`.
    pub async fn get_or_fetch_permission<K, T, KeyFn, F, Fut>(
        &self,
        cache: &Cache<K, CachedPermission<T>>,
        api_key_hash: U256,
        build_key: KeyFn,
        fetch: F,
    ) -> anyhow::Result<T>
    where
        K: Copy + Eq + Hash + Send + Sync + 'static,
        T: PermissionResult,
        KeyFn: Fn(u64, u64, u64) -> K,
        F: Fn() -> Fut,
        Fut: Future<Output = anyhow::Result<MetaRead<T>>>,
    {
        let snap = self.snapshot(api_key_hash);
        if !snap.uncacheable {
            let key = build_key(snap.key_gen, snap.master_gen, snap.global_epoch);
            if let Some(cached) = cache.get(&key).await {
                if self.is_meta_fresh(api_key_hash, &snap, &cached.meta)
                    && cached.deadline.allows(unix_now())
                {
                    return Ok(cached.result);
                }
                cache.invalidate(&key).await;
            }
        }

        for _ in 0..STALE_READ_MAX_ATTEMPTS {
            let snap = self.snapshot(api_key_hash);
            if snap.uncacheable {
                let (read, _, _) = self.fetch_validated(api_key_hash, &fetch).await?;
                return Ok(read.value);
            }
            let key = build_key(snap.key_gen, snap.master_gen, snap.global_epoch);

            let mut fetched = false;
            let mut was_uncacheable = false;
            let mut fetched_canonical: Option<(K, CachedPermission<T>)> = None;
            let cached = cache
                .try_get_with(key, async {
                    fetched = true;
                    let (read, meta, cacheable) =
                        self.fetch_validated(api_key_hash, &fetch).await?;
                    let deadline = if read.value.grants_any() {
                        GrantDeadline::from_expiration(read.expiration)
                    } else {
                        GrantDeadline::Never
                    };
                    let entry = CachedPermission::with_meta(read.value, deadline, meta);
                    if !cacheable {
                        was_uncacheable = true;
                    } else {
                        let canonical_key =
                            build_key(meta.key_gen, meta.master_gen, meta.global_epoch);
                        if canonical_key != key {
                            fetched_canonical = Some((canonical_key, entry.clone()));
                        }
                    }
                    Ok::<_, anyhow::Error>(entry)
                })
                .await
                .map_err(|e: Arc<anyhow::Error>| anyhow::anyhow!("{:#}", e))?;

            if was_uncacheable {
                cache.invalidate(&key).await;
                return Ok(cached.result);
            }

            let post_snap = self.snapshot(api_key_hash);
            let meta_fresh = self.is_meta_fresh(api_key_hash, &post_snap, &cached.meta);

            // If `key` was built while `key_to_master` was cold (e.g. master_gen=0
            // vs actual master_gen=5), also warm the canonical key when still fresh
            // and drop the cold placeholder key.
            if let Some((canonical_key, entry)) = fetched_canonical {
                if meta_fresh && !post_snap.uncacheable {
                    cache.insert(canonical_key, entry).await;
                }
                cache.invalidate(&key).await;
            }

            // Both initializers and coalesced waiters must observe fresh
            // `(key_gen, master_gen, global_epoch)` after `try_get_with`
            // resumes; a freshly fetched result is allowed even if wall-clock
            // skew puts it right at `deadline` (moka TTL is already 0).
            if meta_fresh && (fetched || cached.deadline.allows(unix_now())) {
                return Ok(cached.result);
            }

            cache.invalidate(&key).await;
        }

        anyhow::bail!("account permissions updated concurrently during verification; please retry")
    }

    /// Serve a fixed-TTL cached value (`wallet_derivation`, `protected_wallets`)
    /// with master-keyed invalidation and block-watermark validation.
    pub async fn get_or_fetch_value<K, T, KeyFn, F, Fut>(
        &self,
        cache: &Cache<K, CachedValue<T>>,
        api_key_hash: U256,
        build_key: KeyFn,
        fetch: F,
    ) -> anyhow::Result<T>
    where
        K: Copy + Eq + Hash + Send + Sync + 'static,
        T: Clone + Send + Sync + 'static,
        KeyFn: Fn(u64, u64, u64) -> K,
        F: Fn() -> Fut,
        Fut: Future<Output = anyhow::Result<MetaRead<T>>>,
    {
        let snap = self.snapshot(api_key_hash);
        if !snap.uncacheable {
            let key = build_key(snap.key_gen, snap.master_gen, snap.global_epoch);
            if let Some(cached) = cache.get(&key).await {
                if self.is_meta_fresh(api_key_hash, &snap, &cached.meta) {
                    return Ok(cached.value);
                }
                cache.invalidate(&key).await;
            }
        }

        for _ in 0..STALE_READ_MAX_ATTEMPTS {
            let snap = self.snapshot(api_key_hash);
            if snap.uncacheable {
                let (read, _, _) = self.fetch_validated(api_key_hash, &fetch).await?;
                return Ok(read.value);
            }
            let key = build_key(snap.key_gen, snap.master_gen, snap.global_epoch);

            let mut was_uncacheable = false;
            let mut fetched_canonical: Option<(K, CachedValue<T>)> = None;
            let cached = cache
                .try_get_with(key, async {
                    let (read, meta, cacheable) =
                        self.fetch_validated(api_key_hash, &fetch).await?;
                    let entry = CachedValue::new(read.value, meta);
                    if !cacheable {
                        was_uncacheable = true;
                    } else {
                        let canonical_key =
                            build_key(meta.key_gen, meta.master_gen, meta.global_epoch);
                        if canonical_key != key {
                            fetched_canonical = Some((canonical_key, entry.clone()));
                        }
                    }
                    Ok::<_, anyhow::Error>(entry)
                })
                .await
                .map_err(|e: Arc<anyhow::Error>| anyhow::anyhow!("{:#}", e))?;

            if was_uncacheable {
                cache.invalidate(&key).await;
                return Ok(cached.value);
            }

            let post_snap = self.snapshot(api_key_hash);
            let meta_fresh = self.is_meta_fresh(api_key_hash, &post_snap, &cached.meta);

            if let Some((canonical_key, entry)) = fetched_canonical {
                if meta_fresh && !post_snap.uncacheable {
                    cache.insert(canonical_key, entry).await;
                }
                cache.invalidate(&key).await;
            }

            if meta_fresh {
                return Ok(cached.value);
            }

            cache.invalidate(&key).await;
        }

        anyhow::bail!("account data updated concurrently during verification; please retry")
    }

    /// Resolve `can_execute_action` through the cache.
    pub async fn execute_action<F, Fut>(
        &self,
        api_key_hash: U256,
        cid_hash: U256,
        fetch: F,
    ) -> anyhow::Result<bool>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = anyhow::Result<MetaRead<bool>>>,
    {
        self.get_or_fetch_permission(
            &self.execute_action,
            api_key_hash,
            |key_gen, master_gen, global_epoch| ExecuteActionKey {
                api_key_hash,
                key_gen,
                master_gen,
                global_epoch,
                cid_hash,
            },
            fetch,
        )
        .await
    }

    /// Resolve `can_use_wallet_in_action` through the cache.
    pub async fn use_wallet<F, Fut>(
        &self,
        api_key_hash: U256,
        cid_hash: U256,
        wallet: Address,
        fetch: F,
    ) -> anyhow::Result<bool>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = anyhow::Result<MetaRead<bool>>>,
    {
        self.get_or_fetch_permission(
            &self.use_wallet,
            api_key_hash,
            |key_gen, master_gen, global_epoch| UseWalletKey {
                api_key_hash,
                key_gen,
                master_gen,
                global_epoch,
                cid_hash,
                wallet,
            },
            fetch,
        )
        .await
    }

    /// Resolve `can_execute_action_and_use_wallet` through the cache.
    pub async fn execute_and_wallet<F, Fut>(
        &self,
        api_key_hash: U256,
        cid_hash: U256,
        wallet: Address,
        fetch: F,
    ) -> anyhow::Result<(bool, bool)>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = anyhow::Result<MetaRead<(bool, bool)>>>,
    {
        self.get_or_fetch_permission(
            &self.execute_and_wallet,
            api_key_hash,
            |key_gen, master_gen, global_epoch| ExecuteAndWalletKey {
                api_key_hash,
                key_gen,
                master_gen,
                global_epoch,
                cid_hash,
                wallet,
            },
            fetch,
        )
        .await
    }

    /// Resolve `get_wallet_derivation` through the cache.
    pub async fn wallet_derivation<F, Fut>(
        &self,
        api_key_hash: U256,
        wallet: Address,
        fetch: F,
    ) -> anyhow::Result<U256>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = anyhow::Result<MetaRead<U256>>>,
    {
        self.get_or_fetch_value(
            &self.wallet_derivation,
            api_key_hash,
            |key_gen, master_gen, global_epoch| WalletDerivationKey {
                api_key_hash,
                key_gen,
                master_gen,
                global_epoch,
                wallet,
            },
            fetch,
        )
        .await
    }

    /// Resolve protected wallets `(admin, billing)` through the cache.
    pub async fn protected_wallets<F, Fut>(
        &self,
        api_key_hash: U256,
        fetch: F,
    ) -> anyhow::Result<(Address, Address)>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = anyhow::Result<MetaRead<(Address, Address)>>>,
    {
        self.get_or_fetch_value(
            &self.protected_wallets,
            api_key_hash,
            |key_gen, master_gen, global_epoch| ProtectedWalletsKey {
                api_key_hash,
                key_gen,
                master_gen,
                global_epoch,
            },
            fetch,
        )
        .await
    }

    /// Bump the generation for a single hash (and optionally advance its
    /// minimum acceptable block watermark). Used for usage-key-scoped events
    /// and direct key invalidations; clears any cached `key_to_master` mapping
    /// for `hash` in case the key was removed or re-bound.
    pub(crate) fn bump_key(&self, hash: U256, min_block: Option<u64>) {
        self.bump_key_with_uncacheable(hash, min_block, None);
    }

    fn bump_key_with_uncacheable(
        &self,
        hash: U256,
        min_block: Option<u64>,
        uncacheable_until: Option<Instant>,
    ) {
        let (generation, effective_min_block, retired) = {
            let mut state = self.write_state();
            state.bump_hash(hash, min_block, true, uncacheable_until)
        };
        drop(retired);
        tracing::debug!(
            hash = %hash,
            generation,
            min_block = effective_min_block,
            "blockchain_cache: bumped key generation"
        );
    }

    /// Bump a single hash's generation without modifying `key_to_master`
    /// (used for cold local mutations before `resolveToMaster` confirms the
    /// caller's master, so a transient resolve failure cannot poison
    /// `key_to_master`).
    pub(crate) fn bump_hash_keep_mapping(
        &self,
        hash: U256,
        min_block: Option<u64>,
        uncacheable_until: Option<Instant>,
    ) {
        let (generation, effective_min_block, retired) = {
            let mut state = self.write_state();
            state.bump_hash(hash, min_block, false, uncacheable_until)
        };
        drop(retired);
        tracing::debug!(
            hash = %hash,
            generation,
            min_block = effective_min_block,
            "blockchain_cache: bumped caller generation"
        );
    }

    /// Bump the generation for a master account hash in O(1) memory (zero RPCs).
    /// Invalidates the master account and every usage key belonging to it.
    /// Does NOT insert into `key_to_master` (preventing permissionless events
    /// from thrashing the index), while clearing any stale non-self mapping if
    /// a former usage key became a master via squat eviction.
    pub(crate) fn bump_account(&self, master_hash: U256, min_block: Option<u64>) {
        self.bump_account_with_uncacheable(master_hash, min_block, None);
    }

    fn bump_account_with_uncacheable(
        &self,
        master_hash: U256,
        min_block: Option<u64>,
        uncacheable_until: Option<Instant>,
    ) {
        let (generation, effective_min_block, retired) = {
            let mut state = self.write_state();
            let res = state.bump_hash(master_hash, min_block, false, uncacheable_until);
            state.clear_non_self_master_mapping(master_hash);
            res
        };
        drop(retired);
        tracing::debug!(
            master_hash = %master_hash,
            generation,
            min_block = effective_min_block,
            "blockchain_cache: bumped account generation"
        );
    }

    /// Atomically bump both a known master hash and its calling usage key
    /// without clearing the verified `caller_hash -> master_hash` mapping.
    pub(crate) fn bump_account_and_caller(
        &self,
        master_hash: U256,
        caller_hash: U256,
        min_block: Option<u64>,
        uncacheable_until: Option<Instant>,
        record_verified_mapping: bool,
    ) {
        let ((master_gen, master_min, r1), (caller_gen, caller_min, r2), rm1, rm2) = {
            let mut state = self.write_state();
            let m = state.bump_hash(master_hash, min_block, false, uncacheable_until);
            state.clear_non_self_master_mapping(master_hash);
            let c = if caller_hash != master_hash {
                // Only `master_hash` carries the account-wide `uncacheable_until`
                // window so a subsequent confirmed account watermark clears it
                // for both the master and all usage keys without masking any
                // independent per-key uncacheable window.
                state.bump_hash(caller_hash, min_block, false, None)
            } else {
                (m.0, m.1, None)
            };
            let (rm1, rm2) = if record_verified_mapping {
                let a = state.record_master(caller_hash, master_hash);
                let b = if master_hash != caller_hash {
                    state.record_master(master_hash, master_hash)
                } else {
                    None
                };
                (a, b)
            } else {
                (None, None)
            };
            (m, c, rm1, rm2)
        };
        drop(r1);
        drop(r2);
        drop(rm1);
        drop(rm2);
        tracing::debug!(
            master_hash = %master_hash,
            master_gen,
            master_min,
            caller_hash = %caller_hash,
            caller_gen,
            caller_min,
            "blockchain_cache: bumped account and caller generations"
        );
    }

    /// Atomically validate that `caller_hash` was not removed/re-bound while
    /// `resolveToMaster` was in flight (`pre_key_gen`, `pre_epoch`), then record
    /// `caller_hash -> master_hash` and bump `master_hash` if distinct.
    ///
    /// Even if `caller_hash` changed concurrently, `master_hash` is still
    /// bumped (never hurts freshness), while the potentially obsolete
    /// `caller_hash -> master_hash` mapping is NOT recorded.
    pub(crate) fn apply_resolved_master(
        &self,
        caller_hash: U256,
        master_hash: U256,
        pre_key_gen: u64,
        pre_epoch: u64,
        min_block: Option<u64>,
        uncacheable_until: Option<Instant>,
    ) {
        let (retired_gens, rm1, rm2) = {
            let mut state = self.write_state();
            let still_unmodified = state.gen_state(caller_hash).generation == pre_key_gen
                && state.global_epoch == pre_epoch
                && state.lookup_master(caller_hash).is_none();
            let (rm1, rm2) = if still_unmodified {
                let a = state.record_master(caller_hash, master_hash);
                let b = if master_hash != caller_hash {
                    state.record_master(master_hash, master_hash)
                } else {
                    None
                };
                (a, b)
            } else {
                (None, None)
            };
            let retired_gens = if master_hash != caller_hash {
                let (_, _, r) = state.bump_hash(master_hash, min_block, false, uncacheable_until);
                state.clear_non_self_master_mapping(master_hash);
                r
            } else {
                None
            };
            (retired_gens, rm1, rm2)
        };
        drop(retired_gens);
        drop(rm1);
        drop(rm2);
    }

    /// Event-listener variant of [`Self::bump_key`]: skips bumping when
    /// `event_block` is strictly older than the hash's already-enforced
    /// watermark (`event_block < effective_min_block`). Equal-block events still
    /// bump so same-block external revocations (e.g. Base Flashblocks) are
    /// never missed.
    pub(crate) fn bump_key_from_event(&self, hash: U256, event_block: Option<u64>) -> bool {
        let (generation, min_block, retired) = {
            let mut state = self.write_state();
            if let Some(block) = event_block {
                let effective_min = state.gen_state(hash).min_block.max(state.global_min_block);
                if block < effective_min {
                    return false;
                }
            }
            state.bump_hash(hash, event_block, true, None)
        };
        drop(retired);
        tracing::debug!(
            hash = %hash,
            generation,
            min_block,
            "blockchain_cache: bumped key generation from event"
        );
        true
    }

    /// Event-listener variant of [`Self::bump_account`]: skips bumping when
    /// `event_block` is strictly older than the master hash's already-enforced
    /// watermark (`event_block < effective_min_block`). Equal-block events still
    /// bump so same-block external revocations (Base Flashblocks) and failed
    /// local `resolveToMaster` fallbacks are always applied.
    pub(crate) fn bump_account_from_event(
        &self,
        master_hash: U256,
        event_block: Option<u64>,
    ) -> bool {
        let (generation, min_block, retired) = {
            let mut state = self.write_state();
            if let Some(block) = event_block {
                let effective_min = state
                    .gen_state(master_hash)
                    .min_block
                    .max(state.global_min_block);
                if block < effective_min {
                    return false;
                }
            }
            let res = state.bump_hash(master_hash, event_block, false, None);
            state.clear_non_self_master_mapping(master_hash);
            res
        };
        drop(retired);
        tracing::debug!(
            master_hash = %master_hash,
            generation,
            min_block,
            "blockchain_cache: bumped account generation from event"
        );
        true
    }

    /// Bump the global cache epoch and advance `global_min_block`, invalidating
    /// every cached entry across all accounts in O(1).
    pub(crate) fn bump_global_epoch_internal(&self, min_block: Option<u64>) {
        let (global_epoch, global_min_block) = {
            let mut state = self.write_state();
            state.bump_global_epoch(min_block)
        };
        tracing::info!(
            global_epoch,
            global_min_block,
            "blockchain_cache: bumped global epoch"
        );
    }

    /// Bump the global cache epoch and reset stale block watermarks to `block`
    /// after a confirmed deep reorg or chain reset, preserving any local
    /// mutations recorded after `preserve_after_seq`.
    pub(crate) fn reset_global_epoch_preserving_internal(
        &self,
        block: u64,
        preserve_after_seq: u64,
    ) {
        let (global_epoch, global_min_block, retired) = {
            let mut state = self.write_state();
            state.reset_global_epoch_preserving_after(block, preserve_after_seq)
        };
        drop(retired);
        tracing::warn!(
            global_epoch,
            global_min_block,
            preserve_after_seq,
            "blockchain_cache: reset watermarks and bumped global epoch"
        );
    }
}

static BLOCKCHAIN_CACHE_INSTANCE: OnceLock<BlockchainCache> = OnceLock::new();

/// Initialize the global blockchain cache. Call once during startup.
pub fn init() {
    BLOCKCHAIN_CACHE_INSTANCE.get_or_init(BlockchainCache::new);
    tracing::info!(
        "blockchain_cache: initialized (grant idle expiry={CACHE_TTL_SECS}s, negative TTL={NEGATIVE_CACHE_TTL_SECS}s)"
    );
}

/// Get the global cache instance. Returns `None` if not initialized.
pub fn get() -> Option<&'static BlockchainCache> {
    BLOCKCHAIN_CACHE_INSTANCE.get()
}

/// Invalidate cached entries for a single `api_key_hash` at `min_block`.
///
/// Clears any `key_to_master` mapping for `api_key_hash` so removed or
/// re-bound usage keys cannot retain a stale master association.
pub fn invalidate_for_hash_at_block(api_key_hash: U256, min_block: Option<u64>) {
    if let Some(cache) = get() {
        cache.bump_key(api_key_hash, min_block);
    }
}

/// Invalidate cached entries for a single `api_key_hash` without advancing a
/// block watermark.
pub fn invalidate_for_hash(api_key_hash: U256) {
    invalidate_for_hash_at_block(api_key_hash, None);
}

/// Event-listener variant of [`invalidate_for_hash_at_block`] that skips logs
/// strictly older than the hash's already-enforced watermark.
pub fn invalidate_for_hash_from_event(api_key_hash: U256, event_block: Option<u64>) -> bool {
    get().is_some_and(|cache| cache.bump_key_from_event(api_key_hash, event_block))
}

/// Invalidate cached entries for an entire account (master key and every usage
/// key under it, regardless of key count) in O(1) memory with zero RPC calls.
///
/// Used by the on-chain account-event listener ([`crate::account_events`]) for
/// account-wide mutations (`Group*`, `Action*`, `Pkp*`, `WalletDerivation*`,
/// `Account*`). Because it makes no `listApiKeys` RPC, it cannot fail on a
/// transient enumeration error and has no 1,000-key pagination cap.
pub fn invalidate_for_account_hash_at_block(account_api_key_hash: U256, min_block: Option<u64>) {
    if let Some(cache) = get() {
        cache.bump_account(account_api_key_hash, min_block);
    }
}

/// Event-listener variant of [`invalidate_for_account_hash_at_block`] that
/// skips logs strictly older than the account's already-enforced watermark.
pub fn invalidate_for_account_hash_from_event(
    account_api_key_hash: U256,
    event_block: Option<u64>,
) -> bool {
    get().is_some_and(|cache| cache.bump_account_from_event(account_api_key_hash, event_block))
}

/// Invalidate cached entries for an entire account by master hash without
/// advancing a block watermark.
pub fn invalidate_for_account_hash(account_api_key_hash: U256) {
    invalidate_for_account_hash_at_block(account_api_key_hash, None);
}

/// Bump the global cache epoch and require all subsequent refills to observe a
/// block at or after `min_block`.
///
/// Called once when the account-event listener establishes its initial block
/// cursor (clearing any grants warmed before event monitoring came online) and
/// if an unreplayable outage gap occurs.
pub fn bump_global_epoch(min_block: Option<u64>) {
    if let Some(cache) = get() {
        cache.bump_global_epoch_internal(min_block);
    }
}

/// Current monotonic invalidation bump sequence (0 if cache not initialized).
pub fn current_bump_seq() -> u64 {
    get().map_or(0, BlockchainCache::current_bump_seq)
}

/// Bump the global cache epoch and reset stale watermarks to `block` on a
/// confirmed deep reorg or chain reset, preserving any mutations committed
/// after `preserve_after_seq`.
pub fn reset_global_epoch_preserving(block: u64, preserve_after_seq: u64) {
    if let Some(cache) = get() {
        cache.reset_global_epoch_preserving_internal(block, preserve_after_seq);
    }
}

/// Bump the global cache epoch and reset all watermarks to `block` on a
/// confirmed deep reorg or chain reset.
pub fn reset_global_epoch(block: u64) {
    reset_global_epoch_preserving(block, u64::MAX);
}

/// Invalidate cached entries for the given raw API key at `min_block`.
pub fn invalidate_for_key_at_block(api_key: &str, min_block: Option<u64>) {
    if let Some(cache) = get() {
        let hash = crate::utils::parse_with_hash::api_key_hash(api_key);
        cache.bump_key(hash, min_block);
    }
}

/// Invalidate cached entries for the given raw API key.
pub fn invalidate_for_key(api_key: &str) {
    invalidate_for_key_at_block(api_key, None);
}

/// Invalidate cached entries for an entire account after a local HTTP mutation,
/// preferring the authoritative `receipt_master_hash` decoded directly from
/// the mined transaction's receipt logs (0 extra RPCs even for cold usage keys).
///
/// If `min_block` is `None` (a pathological RPC omitted the receipt height),
/// affected hashes are also placed into a short uncacheable window so a stale
/// pre-mutation refill cannot be pinned for 5 minutes.
pub async fn invalidate_for_account_with_receipt(
    api_key: &str,
    min_block: Option<u64>,
    receipt_master_hash: Option<U256>,
) {
    let Some(cache) = get() else { return };
    let caller_hash = crate::utils::parse_with_hash::api_key_hash(api_key);
    let uncacheable_until = if min_block.is_none() {
        Some(Instant::now() + UNCACHEABLE_FALLBACK_WINDOW)
    } else {
        None
    };

    if let Some(master_hash) = receipt_master_hash.filter(|m| !m.is_zero()) {
        cache.bump_account_and_caller(master_hash, caller_hash, min_block, uncacheable_until, true);
        return;
    }

    if let Some(master_hash) = cache.known_master(caller_hash) {
        if master_hash == caller_hash {
            cache.bump_account_with_uncacheable(master_hash, min_block, uncacheable_until);
        } else {
            // Bump both master and caller without clearing `caller -> master`,
            // so subsequent mutations by the same usage key stay on the 0-RPC
            // fast path.
            cache.bump_account_and_caller(
                master_hash,
                caller_hash,
                min_block,
                uncacheable_until,
                false,
            );
        }
        return;
    }

    // Always invalidate `caller_hash` immediately without recording a
    // self-mapping: if `resolveToMaster` below fails or hits a lagging replica,
    // we must not poison `key_to_master` with `caller -> caller`.
    cache.bump_hash_keep_mapping(caller_hash, min_block, uncacheable_until);
    let pre = cache.snapshot(caller_hash);

    // If the caller is actually a cold usage key and the receipt did not carry
    // a decoded account event, resolve its owning master and record the mapping
    // only if `caller_hash` was not concurrently modified while in flight.
    match super::resolve_to_master_by_hash(caller_hash).await {
        Ok(Some(master_hash)) => {
            cache.apply_resolved_master(
                caller_hash,
                master_hash,
                pre.key_gen,
                pre.global_epoch,
                min_block,
                uncacheable_until,
            );
        }
        Ok(None) => {}
        Err(e) => {
            tracing::debug!(
                caller_hash = %caller_hash,
                "blockchain_cache: resolveToMaster fallback failed during local invalidation: {e:#}; \
                 event listener will invalidate the master hash on next poll"
            );
        }
    }
}

/// Invalidate cached entries for an entire account after a local HTTP mutation
/// without receipt-decoded event logs.
pub async fn invalidate_for_account_at_block(api_key: &str, min_block: Option<u64>) {
    invalidate_for_account_with_receipt(api_key, min_block, None).await;
}

/// Invalidate cached entries for an entire account after a local HTTP mutation
/// without a block watermark.
pub async fn invalidate_for_account(api_key: &str) {
    invalidate_for_account_at_block(api_key, None).await;
}

/// Invalidate cached entries for a usage API key after a local usage-key
/// mutation (`setUsageApiKey` / `removeUsageApiKey`).
///
/// Only the affected usage key is bumped (not the parent master account), so
/// creating, updating, or revoking one usage key does not flush unrelated
/// sibling usage keys in the same account. If `min_block` is `None`, the key
/// is kept uncacheable briefly so a lagging refill cannot stick.
pub fn invalidate_for_usage_key_at_block(usage_api_key: &str, min_block: Option<u64>) {
    if let Some(cache) = get() {
        let usage_hash = crate::utils::parse_with_hash::usage_api_key_to_hash(usage_api_key);
        let uncacheable_until = if min_block.is_none() {
            Some(Instant::now() + UNCACHEABLE_FALLBACK_WINDOW)
        } else {
            None
        };
        cache.bump_key_with_uncacheable(usage_hash, min_block, uncacheable_until);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_cache() -> BlockchainCache {
        BlockchainCache::with_retry_backoffs([Duration::ZERO; STALE_READ_MAX_ATTEMPTS - 1])
    }

    fn addr_from_low_u64(n: u64) -> Address {
        let mut bytes = [0u8; 20];
        bytes[12..].copy_from_slice(&n.to_be_bytes());
        Address::from(bytes)
    }

    fn cached<T>(result: T) -> CachedPermission<T> {
        CachedPermission::with_meta(
            result,
            GrantDeadline::Never,
            CachedMeta {
                key_gen: 0,
                master_hash: U256::from(1u64),
                master_gen: 0,
                global_epoch: 0,
            },
        )
    }

    fn expiring<T>(result: T, deadline: Duration) -> CachedPermission<T> {
        CachedPermission::with_meta(
            result,
            GrantDeadline::At(deadline),
            CachedMeta {
                key_gen: 0,
                master_hash: U256::from(1u64),
                master_gen: 0,
                global_epoch: 0,
            },
        )
    }

    fn meta_read<T>(value: T, master: U256, expiration: u64, block: u64) -> MetaRead<T> {
        MetaRead {
            value,
            master_hash: master,
            expiration: U256::from(expiration),
            block_number: block,
        }
    }

    // ── Generation counters & master-keyed invalidation ──────────────

    #[test]
    fn generation_starts_at_zero_and_increments_per_hash() {
        let cache = test_cache();
        let (a, b, c) = (U256::from(1u64), U256::from(2u64), U256::from(3u64));
        assert_eq!(cache.generation(a), 0);
        cache.bump_key(a, Some(10));
        cache.bump_key(a, Some(12));
        cache.bump_key(b, Some(5));
        assert_eq!(cache.generation(a), 2);
        assert_eq!(cache.min_block(a), 12);
        assert_eq!(cache.generation(b), 1);
        assert_eq!(cache.min_block(b), 5);
        assert_eq!(cache.generation(c), 0);
        // Min block is monotonic: an older block never lowers the watermark.
        cache.bump_key(a, Some(8));
        assert_eq!(cache.min_block(a), 12);
    }

    #[test]
    fn wrapping_add_at_u64_max() {
        let cache = test_cache();
        let h = U256::from(999u64);
        cache.write_state().generations.insert(
            h,
            GenState {
                generation: u64::MAX,
                min_block: 0,
                last_bump_seq: 0,
                uncacheable_until: None,
            },
        );
        cache.bump_key(h, None);
        assert_eq!(cache.generation(h), 0);
    }

    #[tokio::test]
    async fn master_bump_invalidates_arbitrary_number_of_usage_keys_in_o1() {
        // Account invalidation requires zero `listApiKeys` RPCs and invalidates
        // usage keys well past 1,000 while leaving unrelated accounts warm.
        let cache = test_cache();
        let master = U256::from(0xAAAu64);
        let other_master = U256::from(0xBBBu64);
        let cid = U256::from(42u64);
        let wallet = addr_from_low_u64(0x1234);

        // Warm 1,200 usage keys under `master` (past the old 1,000-key page cap)
        // plus one key under `other_master`.
        for i in 1..=1_200u64 {
            let usage = U256::from(10_000 + i);
            let allowed = cache
                .execute_action(
                    usage,
                    cid,
                    || async move { Ok(meta_read(true, master, 0, 100)) },
                )
                .await
                .unwrap();
            assert!(allowed);
        }
        let tail_key = U256::from(11_200u64);
        assert_eq!(
            cache
                .wallet_derivation(tail_key, wallet, || async move {
                    Ok(meta_read(U256::from(77u64), master, 0, 100))
                })
                .await
                .unwrap(),
            U256::from(77u64)
        );
        let protected = (addr_from_low_u64(1), addr_from_low_u64(2));
        assert_eq!(
            cache
                .protected_wallets(tail_key, || async move {
                    Ok(meta_read(protected, master, 0, 100))
                })
                .await
                .unwrap(),
            protected
        );

        let unrelated_key = U256::from(99_999u64);
        assert!(
            cache
                .execute_action(unrelated_key, cid, || async move {
                    Ok(meta_read(true, other_master, 0, 100))
                })
                .await
                .unwrap()
        );

        // Single O(1) in-memory bump on `master` at block 105.
        cache.bump_account(master, Some(105));

        // First key AND tail key #1,200 both miss and re-fetch across all caches.
        for usage in [U256::from(10_001u64), tail_key] {
            let fetched = AtomicUsize::new(0);
            let allowed = cache
                .execute_action(usage, cid, || {
                    fetched.fetch_add(1, Ordering::SeqCst);
                    async move { Ok(meta_read(false, master, 0, 105)) }
                })
                .await
                .unwrap();
            assert!(!allowed);
            assert_eq!(fetched.load(Ordering::SeqCst), 1);
        }
        assert_eq!(
            cache
                .wallet_derivation(tail_key, wallet, || async move {
                    Ok(meta_read(U256::ZERO, master, 0, 105))
                })
                .await
                .unwrap(),
            U256::ZERO
        );
        let updated_protected = (addr_from_low_u64(3), addr_from_low_u64(2));
        assert_eq!(
            cache
                .protected_wallets(tail_key, || async move {
                    Ok(meta_read(updated_protected, master, 0, 105))
                })
                .await
                .unwrap(),
            updated_protected
        );

        // Unrelated account stays warm (0 fetches).
        assert!(
            cache
                .execute_action(unrelated_key, cid, || async move {
                    anyhow::bail!("unrelated account must stay warm")
                })
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn usage_key_bump_keeps_sibling_usage_keys_warm() {
        let cache = test_cache();
        let master = U256::from(1u64);
        let usage_a = U256::from(10u64);
        let usage_b = U256::from(20u64);
        let cid = U256::from(99u64);

        for u in [usage_a, usage_b] {
            assert!(
                cache
                    .execute_action(u, cid, || async move { Ok(meta_read(true, master, 0, 50)) })
                    .await
                    .unwrap()
            );
        }

        // Revoking `usage_a` bumps only `usage_a`, leaving `usage_b` warm.
        cache.bump_key(usage_a, Some(51));

        assert!(
            !cache
                .execute_action(usage_a, cid, || async move {
                    Ok(meta_read(false, master, 0, 51))
                })
                .await
                .unwrap()
        );
        assert!(
            cache
                .execute_action(usage_b, cid, || async move {
                    anyhow::bail!("sibling usage key must remain cached")
                })
                .await
                .unwrap()
        );
    }

    // ── Block-watermark freshness ───────────────────────────────────

    #[tokio::test]
    async fn lagging_rpc_behind_invalidation_watermark_is_rejected_and_retried() {
        // After revocation at block 1000, a lagging RPC returning
        // `(true, block=999)` must NEVER be cached or served.
        let cache = test_cache();
        let master = U256::from(1u64);
        let usage = U256::from(2u64);
        let cid = U256::from(3u64);
        let wallet = addr_from_low_u64(0xbeef);

        // Warm grant at block 999.
        assert!(
            cache
                .use_wallet(usage, cid, wallet, || async move {
                    Ok(meta_read(true, master, 0, 999))
                })
                .await
                .unwrap()
        );

        // Account revocation mined at block 1000.
        cache.bump_account(master, Some(1000));

        // First two attempts hit lagging replicas at blocks 998 and 999; third
        // attempt hits a caught-up replica at block 1000 returning `false`.
        let responses = Mutex::new(vec![
            meta_read(true, master, 0, 998),
            meta_read(true, master, 0, 999),
            meta_read(false, master, 0, 1000),
        ]);
        let allowed = cache
            .use_wallet(usage, cid, wallet, || {
                let next = responses.lock().unwrap().remove(0);
                async move { Ok(next) }
            })
            .await
            .unwrap();
        assert!(!allowed, "caught-up denial must win over lagging true");
        assert!(responses.lock().unwrap().is_empty());

        // Subsequent hit serves the cached fresh denial without touching RPC.
        assert!(
            !cache
                .use_wallet(usage, cid, wallet, || async move {
                    anyhow::bail!("fresh denial should be cached")
                })
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn persistent_lagging_rpc_fails_closed_without_caching() {
        // If every retry stays behind `min_block`, fail closed and cache nothing.
        let cache = test_cache();
        let master = U256::from(10u64);
        let usage = U256::from(20u64);
        let cid = U256::from(30u64);

        cache.bump_account(master, Some(500));

        let attempts = AtomicUsize::new(0);
        let err = cache
            .execute_action(usage, cid, || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async move { Ok(meta_read(true, master, 0, 499)) }
            })
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("temporarily lagging behind recent account update"),
            "unexpected error: {err}"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), STALE_READ_MAX_ATTEMPTS);

        // Nothing was cached under the new generation; once the RPC catches up
        // to block 500, the next call succeeds with fresh state.
        let allowed = cache
            .execute_action(usage, cid, || async move {
                Ok(meta_read(false, master, 0, 500))
            })
            .await
            .unwrap();
        assert!(!allowed);
    }

    #[tokio::test]
    async fn shortened_expiration_cannot_be_reverted_by_later_group_invalidation() {
        // UsageApiKeySet shortens expiration at block 200, then an unrelated
        // group event bumps the account at block 205. Any lagging refill with
        // block < 205 (e.g. block 199 with the old later expiry) is rejected;
        // the fresh refill at block 205 stores the shortened deadline.
        let cache = test_cache();
        let master = U256::from(100u64);
        let usage = U256::from(200u64);
        let cid = U256::from(300u64);
        let now_secs = unix_now().as_secs();
        let old_exp = now_secs + 3_600;
        let shortened_exp = now_secs + 60;

        // Warm with old long expiration at block 199.
        assert!(
            cache
                .execute_action(usage, cid, || async move {
                    Ok(meta_read(true, master, old_exp, 199))
                })
                .await
                .unwrap()
        );

        // Key expiration shortened at block 200, then group event at block 205.
        cache.bump_key(usage, Some(200));
        cache.bump_account(master, Some(205));

        let responses = Mutex::new(vec![
            meta_read(true, master, old_exp, 199),
            meta_read(true, master, shortened_exp, 205),
        ]);
        assert!(
            cache
                .execute_action(usage, cid, || {
                    let next = responses.lock().unwrap().remove(0);
                    async move { Ok(next) }
                })
                .await
                .unwrap()
        );

        let key = cache.execute_action_key(usage, cid);
        let stored = cache.execute_action.get(&key).await.unwrap();
        assert_eq!(
            stored.deadline,
            GrantDeadline::At(Duration::from_secs(shortened_exp))
        );
    }

    #[tokio::test]
    async fn in_flight_same_block_invalidation_retries_instead_of_caching_stale() {
        // Covers the Flashblocks / same-block in-flight invalidation race:
        // even when the RPC reports the same block number as the invalidation,
        // a generation bump while the RPC is in flight triggers a clean retry.
        let cache = &test_cache();
        let master = U256::from(7u64);
        let usage = U256::from(8u64);
        let cid = U256::from(9u64);

        let calls = AtomicUsize::new(0);
        let allowed = cache
            .execute_action(usage, cid, || {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        // Invalidation happens in-flight at the exact same block.
                        cache.bump_account(master, Some(100));
                        Ok(meta_read(true, master, 0, 100))
                    } else {
                        Ok(meta_read(false, master, 0, 100))
                    }
                }
            })
            .await
            .unwrap();
        assert!(!allowed);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn global_epoch_bump_invalidates_all_accounts_and_sets_floor_block() {
        // Cold-boot sync or unreplayable gap clears all pre-existing warm
        // grants and requires refills at >= head block.
        let cache = test_cache();
        let (m1, u1) = (U256::from(1u64), U256::from(11u64));
        let (m2, u2) = (U256::from(2u64), U256::from(22u64));
        let cid = U256::from(5u64);

        for (m, u) in [(m1, u1), (m2, u2)] {
            assert!(
                cache
                    .execute_action(u, cid, || async move { Ok(meta_read(true, m, 0, 50)) })
                    .await
                    .unwrap()
            );
        }

        cache.bump_global_epoch_internal(Some(100));

        // Lagging block 99 rejected; block 100 accepted for both accounts.
        let responses = Mutex::new(vec![
            meta_read(true, m1, 0, 99),
            meta_read(false, m1, 0, 100),
        ]);
        assert!(
            !cache
                .execute_action(u1, cid, || {
                    let next = responses.lock().unwrap().remove(0);
                    async move { Ok(next) }
                })
                .await
                .unwrap()
        );
        assert!(
            !cache
                .execute_action(u2, cid, || async move { Ok(meta_read(false, m2, 0, 100)) })
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn cold_first_read_with_prior_master_bumps_warms_canonical_key() {
        // If `master` already had gen=3 before `usage` was ever seen, `usage`'s
        // first call discovers `master`, warms the canonical (master_gen=3) key,
        // and the second call hits with zero extra RPCs.
        let cache = test_cache();
        let master = U256::from(100u64);
        let usage = U256::from(101u64);
        let cid = U256::from(102u64);

        cache.bump_account(master, Some(10));
        cache.bump_account(master, Some(11));
        cache.bump_account(master, Some(12));

        let fetches = AtomicUsize::new(0);
        assert!(
            cache
                .execute_action(usage, cid, || {
                    fetches.fetch_add(1, Ordering::SeqCst);
                    async move { Ok(meta_read(true, master, 0, 12)) }
                })
                .await
                .unwrap()
        );
        assert!(
            cache
                .execute_action(usage, cid, || {
                    fetches.fetch_add(1, Ordering::SeqCst);
                    async move { anyhow::bail!("second call must hit canonical key") }
                })
                .await
                .unwrap()
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn key_to_master_eviction_still_enforces_master_invalidation_on_hit() {
        // Even if `key_to_master` is cleared, hit-time verification against
        // `CachedMeta` still catches a master bump.
        let cache = test_cache();
        let master = U256::from(50u64);
        let usage = U256::from(51u64);
        let cid = U256::from(52u64);

        assert!(
            cache
                .execute_action(
                    usage,
                    cid,
                    || async move { Ok(meta_read(true, master, 0, 10)) }
                )
                .await
                .unwrap()
        );
        // Simulate clearing `key_to_master`, then bump `master`.
        cache.write_state().key_to_master.clear();
        cache.bump_account(master, Some(11));

        // Lookup builds key with master_gen=0, hits the old entry, sees
        // `meta.master_gen (0) != current (1)`, invalidates, and refetches.
        let allowed = cache
            .execute_action(
                usage,
                cid,
                || async move { Ok(meta_read(false, master, 0, 11)) },
            )
            .await
            .unwrap();
        assert!(!allowed);
    }

    #[tokio::test]
    async fn protected_wallets_hit_invalidation_and_failed_fill() {
        let cache = test_cache();
        let master = U256::from(40u64);
        let usage = U256::from(42u64);
        let original = (Address::repeat_byte(1), Address::repeat_byte(2));
        let updated = (Address::repeat_byte(3), original.1);

        assert_eq!(
            cache
                .protected_wallets(
                    usage,
                    || async move { Ok(meta_read(original, master, 0, 10)) }
                )
                .await
                .unwrap(),
            original
        );
        assert_eq!(
            cache
                .protected_wallets(usage, || async move {
                    panic!("warm protected-wallet lookup must not fetch")
                })
                .await
                .unwrap(),
            original
        );

        // Master account invalidation invalidates the usage key's protected wallets.
        cache.bump_account(master, Some(11));
        assert!(
            cache
                .protected_wallets(usage, || async move { anyhow::bail!("billing RPC failed") })
                .await
                .is_err()
        );
        // Lagging block 10 is rejected; block 11 succeeds.
        let responses = Mutex::new(vec![
            meta_read(original, master, 0, 10),
            meta_read(updated, master, 0, 11),
        ]);
        assert_eq!(
            cache
                .protected_wallets(usage, || {
                    let next = responses.lock().unwrap().remove(0);
                    async move { Ok(next) }
                })
                .await
                .unwrap(),
            updated
        );
    }

    // ── Per-entry expiry policy & deadlines ─────────────────────────

    #[test]
    fn permission_reads_extend_only_grants() {
        let now = Instant::now();
        let key = 0u64;
        let remaining = Some(Duration::from_secs(7));
        assert_eq!(
            PermissionExpiry.expire_after_read(&key, &cached(true), now, remaining, now),
            Some(Duration::from_secs(CACHE_TTL_SECS))
        );
        assert_eq!(
            PermissionExpiry.expire_after_read(&key, &cached(false), now, remaining, now),
            remaining
        );
    }

    #[test]
    fn pair_permission_reads_extend_only_complete_grants() {
        let now = Instant::now();
        let key = 0u64;
        let remaining = Some(Duration::from_secs(7));
        for value in [(true, true), (true, false), (false, true), (false, false)] {
            assert_eq!(
                PermissionExpiry.expire_after_read(&key, &cached(value), now, remaining, now),
                if value.0 && value.1 {
                    Some(Duration::from_secs(CACHE_TTL_SECS))
                } else {
                    remaining
                }
            );
        }
    }

    #[test]
    fn permission_ttl_and_expiry_hooks() {
        let now = Instant::now();
        let key = 0u64;
        let full = Some(Duration::from_secs(CACHE_TTL_SECS));
        let short = Some(Duration::from_secs(NEGATIVE_CACHE_TTL_SECS));
        assert_eq!(
            PermissionExpiry.expire_after_create(&key, &cached(true), now),
            full
        );
        assert_eq!(
            PermissionExpiry.expire_after_create(&key, &cached(false), now),
            short
        );
        assert_eq!(
            PermissionExpiry.expire_after_update(&key, &cached(true), now, short),
            full
        );
        assert_eq!(
            PermissionExpiry.expire_after_update(&key, &cached(false), now, full),
            short
        );
        assert_eq!(
            PermissionExpiry.expire_after_create(&key, &cached((true, true)), now),
            full
        );
        assert_eq!(
            PermissionExpiry.expire_after_create(&key, &cached((true, false)), now),
            short
        );
    }

    #[test]
    fn deadline_mirrors_contract_expiration_and_caps_ttl() {
        assert_eq!(
            GrantDeadline::from_expiration(U256::ZERO),
            GrantDeadline::Never
        );
        assert_eq!(
            GrantDeadline::from_expiration(U256::MAX),
            GrantDeadline::At(Duration::from_secs(u64::MAX))
        );
        let deadline = GrantDeadline::from_expiration(U256::from(1_000u64));
        assert!(deadline.allows(Duration::from_millis(999_999)));
        assert!(!deadline.allows(Duration::from_secs(1_000)));
        assert!(!deadline.allows(Duration::from_secs(1_001)));
        assert!(GrantDeadline::Never.allows(Duration::MAX));

        let secs = Duration::from_secs;
        let now = secs(1_000_000);
        let full = secs(CACHE_TTL_SECS);
        let short = secs(NEGATIVE_CACHE_TTL_SECS);
        assert_eq!(cached(true).ttl(now), full);
        assert_eq!(expiring(true, now + secs(10)).ttl(now), secs(10));
        assert_eq!(expiring(true, now + secs(10_000)).ttl(now), full);
        assert_eq!(expiring(true, now).ttl(now), Duration::ZERO);
        assert_eq!(expiring(true, now - secs(1)).ttl(now), Duration::ZERO);
        assert_eq!(expiring((true, true), now + secs(10)).ttl(now), secs(10));
        assert_eq!(expiring((true, false), now + secs(10)).ttl(now), secs(10));
        assert_eq!(expiring((true, false), now + secs(10_000)).ttl(now), short);
    }

    #[tokio::test]
    async fn sustained_reads_cannot_keep_grant_past_deadline() {
        let cache = test_cache();
        let deadline = unix_now() + Duration::from_millis(300);
        let cid = U256::from(2u64);
        let expiring_key = cache.execute_action_key(U256::from(1u64), cid);
        let never_key = cache.execute_action_key(U256::from(3u64), cid);
        cache
            .execute_action
            .insert(expiring_key, expiring(true, deadline))
            .await;
        cache.execute_action.insert(never_key, cached(true)).await;
        let (mut hits_before, mut reads_after) = (0, 0);
        while unix_now() < deadline + Duration::from_millis(200) {
            let started = unix_now();
            let hit = cache.execute_action.get(&expiring_key).await;
            if started >= deadline {
                assert_eq!(
                    hit,
                    None,
                    "grant served {:?} past its deadline",
                    started - deadline
                );
                reads_after += 1;
            } else if hit.is_some() {
                hits_before += 1;
            }
            assert_eq!(
                cache.execute_action.get(&never_key).await,
                Some(cached(true))
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(hits_before > 0 && reads_after > 0);
    }

    #[tokio::test]
    async fn concurrent_waiters_coalesce_and_share_validated_fill() {
        let cache = Arc::new(test_cache());
        let master = U256::from(701u64);
        let usage = U256::from(702u64);
        let cid = U256::from(703u64);
        let fetches = Arc::new(AtomicUsize::new(0));
        let start_barrier = Arc::new(tokio::sync::Barrier::new(8));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache = cache.clone();
            let fetches = fetches.clone();
            let barrier = start_barrier.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                cache
                    .execute_action(usage, cid, || {
                        let fetches = fetches.clone();
                        async move {
                            fetches.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(25)).await;
                            Ok(meta_read(true, master, 0, 42))
                        }
                    })
                    .await
                    .unwrap()
            }));
        }

        for h in handles {
            assert!(h.await.unwrap());
        }
        assert_eq!(
            fetches.load(Ordering::SeqCst),
            1,
            "concurrent misses on the same key must coalesce into a single RPC"
        );
    }

    #[tokio::test]
    async fn raced_invalidation_exhaustion_fails_closed_without_caching() {
        let cache = &test_cache();
        let master = U256::from(801u64);
        let usage = U256::from(802u64);
        let cid = U256::from(803u64);

        let attempts = AtomicUsize::new(0);
        let err = cache
            .execute_action(usage, cid, || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async move {
                    // Bump on every attempt to simulate continuous concurrent mutations.
                    cache.bump_account(master, Some(100));
                    Ok(meta_read(true, master, 0, 100))
                }
            })
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("updated concurrently"),
            "unexpected error: {err}"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), STALE_READ_MAX_ATTEMPTS);

        // Nothing stale was cached; once mutations stop, the next read succeeds.
        let allowed = cache
            .execute_action(usage, cid, || async move {
                Ok(meta_read(false, master, 0, 100))
            })
            .await
            .unwrap();
        assert!(!allowed);
    }

    #[tokio::test]
    async fn zero_master_hash_is_rejected_on_read_and_hit() {
        let cache = test_cache();
        let usage = U256::from(901u64);
        let cid = U256::from(902u64);

        // A bogus RPC returning master_hash == 0 fails closed immediately without retrying.
        let attempts = AtomicUsize::new(0);
        let err = cache
            .execute_action(usage, cid, || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async move { Ok(meta_read(true, U256::ZERO, 0, 50)) }
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("zero master account hash"));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Even if a synthetic zero-master entry were manually inserted, hit-time
        // verification refuses to serve it and refetches.
        let key = cache.execute_action_key(usage, cid);
        cache
            .execute_action
            .insert(
                key,
                CachedPermission::with_meta(true, GrantDeadline::Never, CachedMeta::default()),
            )
            .await;
        let master = U256::from(900u64);
        let allowed = cache
            .execute_action(
                usage,
                cid,
                || async move { Ok(meta_read(false, master, 0, 51)) },
            )
            .await
            .unwrap();
        assert!(!allowed);
    }

    #[tokio::test]
    async fn reset_global_epoch_clears_high_watermarks_and_invalidates_warm_entries() {
        let cache = test_cache();
        let master = U256::from(1_001u64);
        let usage = U256::from(1_002u64);
        let cid = U256::from(1_003u64);

        // Warm at block 5000, then push both per-hash and global watermarks high.
        assert!(
            cache
                .execute_action(usage, cid, || async move {
                    Ok(meta_read(true, master, 0, 5_000))
                })
                .await
                .unwrap()
        );
        cache.bump_account(master, Some(99_999));
        cache.bump_global_epoch_internal(Some(100_000));

        // Confirmed deep reorg / chain reset to block 200 clears stale high
        // watermarks while bumping global_epoch (making prior entries unreachable)
        // and preserving any local writes committed after `preserve_after_seq`.
        let seq_before = cache.current_bump_seq();
        let preserved_master = U256::from(1_099u64);
        cache.bump_account(preserved_master, Some(250));

        cache.reset_global_epoch_preserving_internal(200, seq_before);
        assert_eq!(cache.min_block(master), 0);
        assert_eq!(
            cache.min_block(preserved_master),
            250,
            "local writes committed during backward-reset confirmation must retain their watermark"
        );

        // Block 199 is still behind the new global watermark (200) and rejected;
        // block 200 succeeds instead of wedging forever against 100_000.
        let responses = Mutex::new(vec![
            meta_read(true, master, 0, 199),
            meta_read(false, master, 0, 200),
        ]);
        assert!(
            !cache
                .execute_action(usage, cid, || {
                    let next = responses.lock().unwrap().remove(0);
                    async move { Ok(next) }
                })
                .await
                .unwrap()
        );
    }

    #[test]
    fn bump_account_does_not_populate_key_to_master_and_clears_squatted_mapping() {
        let cache = test_cache();
        let master = U256::from(1_101u64);
        let squatted_usage = U256::from(1_102u64);
        let spam_account = U256::from(1_103u64);

        // Permissionless AccountCreated spam must not pollute `key_to_master`.
        cache.bump_account(spam_account, Some(10));
        assert_eq!(cache.known_master(spam_account), None);

        // A squatted usage key previously mapped to `master` has its stale
        // mapping cleared when it becomes its own master.
        cache.record_master(squatted_usage, master);
        assert_eq!(cache.known_master(squatted_usage), Some(master));
        cache.bump_account(squatted_usage, Some(11));
        assert_eq!(cache.known_master(squatted_usage), None);

        // A known master's self-mapping is preserved on normal account bumps.
        cache.record_master(master, master);
        cache.bump_account(master, Some(12));
        assert_eq!(cache.known_master(master), Some(master));
    }

    #[test]
    fn event_invalidation_skips_strictly_older_blocks_but_applies_equal_blocks() {
        let cache = test_cache();
        let master = U256::from(1_201u64);
        let usage = U256::from(1_202u64);

        // Local mutation recorded at block 500.
        cache.bump_account(master, Some(500));
        cache.bump_key(usage, Some(500));
        let m_gen = cache.generation(master);
        let u_gen = cache.generation(usage);

        // Strictly older event (block 499 < 500) is skipped.
        assert!(!cache.bump_account_from_event(master, Some(499)));
        assert!(!cache.bump_key_from_event(usage, Some(499)));
        assert_eq!(cache.generation(master), m_gen);
        assert_eq!(cache.generation(usage), u_gen);

        // Same-block event (block 500 == 500) STILL bumps so same-block external
        // revocations (e.g. Base Flashblocks) are never missed.
        assert!(cache.bump_account_from_event(master, Some(500)));
        assert!(cache.bump_key_from_event(usage, Some(500)));
        assert_eq!(cache.generation(master), m_gen + 1);
        assert_eq!(cache.generation(usage), u_gen + 1);
    }

    #[tokio::test]
    async fn coalesced_waiter_rejects_grant_after_usage_key_revocation() {
        // A coalesced waiter resuming after a usage-key-only revocation
        // (`key_gen` bumped, `master_gen` & `global_epoch` unchanged) must NOT
        // return the revoked grant.
        let cache = Arc::new(test_cache());
        let master = U256::from(1_301u64);
        let usage = U256::from(1_302u64);
        let cid = U256::from(1_303u64);

        // Pre-populate key_to_master and a stale entry at key_gen=0 as if an
        // initializer just finished filling before UsageApiKeyRemoved landed.
        cache.record_master(usage, master);
        cache.record_master(master, master);
        let stale_key = cache.execute_action_key(usage, cid);
        cache
            .execute_action
            .insert(
                stale_key,
                CachedPermission::with_meta(
                    true,
                    GrantDeadline::Never,
                    CachedMeta {
                        key_gen: 0,
                        master_hash: master,
                        master_gen: 0,
                        global_epoch: 0,
                    },
                ),
            )
            .await;

        // Usage-key-only revocation bumps key_gen to 1 while master_gen stays 0.
        cache.bump_key(usage, Some(100));
        let post_snap = cache.snapshot(usage);
        assert_eq!(post_snap.key_gen, 1);
        assert_eq!(post_snap.master_gen, 0);
        let stale_meta = CachedMeta {
            key_gen: 0,
            master_hash: master,
            master_gen: 0,
            global_epoch: 0,
        };
        assert!(
            !cache.is_meta_fresh(usage, &post_snap, &stale_meta),
            "key_gen mismatch must reject stale coalesced entry even when master_gen and global_epoch match"
        );
    }

    #[tokio::test]
    async fn ownership_mismatch_is_rejected_and_bumps_key_generation() {
        // If key U is rebound from master A to master B with matching master
        // generations (both 0), cached entries under A are rejected and
        // recording U -> B bumps U's key_gen.
        let cache = test_cache();
        let master_a = U256::from(1_401u64);
        let master_b = U256::from(1_402u64);
        let usage = U256::from(1_403u64);
        let cid_1 = U256::from(1_404u64);
        let cid_2 = U256::from(1_405u64);

        // Warm cid_1 under master A.
        assert!(
            cache
                .execute_action(usage, cid_1, || async move {
                    Ok(meta_read(true, master_a, 0, 10))
                })
                .await
                .unwrap()
        );
        let key_gen_before = cache.generation(usage);

        // Now a validated read for cid_2 discovers U belongs to master B (gen 0 == gen(A)).
        assert!(
            !cache
                .execute_action(usage, cid_2, || async move {
                    Ok(meta_read(false, master_b, 0, 11))
                })
                .await
                .unwrap()
        );
        assert_eq!(cache.known_master(usage), Some(master_b));
        assert_eq!(
            cache.generation(usage),
            key_gen_before + 1,
            "ownership change must bump usage key generation"
        );

        // Explicit master mismatch check rejects A's entry even if looked up with same key_gen.
        let snap_b = cache.snapshot(usage);
        let meta_a = CachedMeta {
            key_gen: snap_b.key_gen,
            master_hash: master_a,
            master_gen: 0,
            global_epoch: snap_b.global_epoch,
        };
        assert!(!cache.is_meta_fresh(usage, &snap_b, &meta_a));

        // cid_1 must miss and refetch under master B instead of serving A's cached true.
        assert!(
            !cache
                .execute_action(usage, cid_1, || async move {
                    Ok(meta_read(false, master_b, 0, 11))
                })
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn unrelated_account_writes_do_not_exhaust_cold_reads() {
        // Bumping unrelated accounts while a brand-new key's first cold RPC is
        // in flight must not cause RacedInvalidation.
        let cache = &test_cache();
        let master = U256::from(1_501u64);
        let usage = U256::from(1_502u64);
        let cid = U256::from(1_503u64);

        let attempts = AtomicUsize::new(0);
        let allowed = cache
            .execute_action(usage, cid, || {
                let n = attempts.fetch_add(1, Ordering::SeqCst);
                async move {
                    // Unrelated accounts mutate during our cold read.
                    for i in 0..10u64 {
                        cache.bump_account(U256::from(9_000 + n as u64 * 100 + i), Some(50));
                    }
                    Ok(meta_read(true, master, 0, 50))
                }
            })
            .await
            .unwrap();
        assert!(allowed);
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "unrelated account mutations must not force retries on our cold read"
        );
    }

    #[tokio::test]
    async fn missing_receipt_block_keeps_account_temporarily_uncacheable() {
        // If a local mutation has no block height, refills are served directly
        // without caching until a confirmed block watermark arrives.
        let cache = test_cache();
        let master = U256::from(1_601u64);
        let usage = U256::from(1_602u64);
        let cid = U256::from(1_603u64);

        cache.record_master(usage, master);
        cache.record_master(master, master);
        cache.bump_account_and_caller(
            master,
            usage,
            None,
            Some(Instant::now() + Duration::from_secs(30)),
            false,
        );

        let calls = AtomicUsize::new(0);
        for _ in 0..2 {
            let allowed = cache
                .execute_action(usage, cid, || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async move { Ok(meta_read(true, master, 0, 50)) }
                })
                .await
                .unwrap();
            assert!(allowed);
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "uncacheable fallback window must not pin a potentially stale read in moka"
        );

        // Once a real block watermark arrives, normal caching resumes.
        cache.bump_account(master, Some(51));
        assert!(
            !cache
                .execute_action(
                    usage,
                    cid,
                    || async move { Ok(meta_read(false, master, 0, 51)) }
                )
                .await
                .unwrap()
        );
        assert!(
            !cache
                .execute_action(usage, cid, || async move {
                    anyhow::bail!("confirmed watermark must re-enable caching")
                })
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn stalled_metadata_fetch_times_out_cleanly() {
        // A stalled metadata RPC cannot hold the coalesced initializer and
        // waiters forever.
        let cache = BlockchainCache::with_timeouts(
            [Duration::ZERO; STALE_READ_MAX_ATTEMPTS - 1],
            Duration::from_millis(30),
            Duration::from_millis(100),
        );
        let usage = U256::from(1_701u64);
        let cid = U256::from(1_702u64);

        let err = cache
            .execute_action(usage, cid, || async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok(meta_read(true, U256::from(1u64), 0, 1))
            })
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("timed out"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn apply_resolved_master_skips_stale_mapping_after_concurrent_key_bump() {
        // If `caller_hash` was bumped while an out-of-band `resolveToMaster`
        // was in flight, we still bump the master hash but refuse to record the
        // potentially obsolete mapping.
        let cache = test_cache();
        let caller = U256::from(1_801u64);
        let stale_master = U256::from(1_802u64);

        let pre = cache.snapshot(caller);
        // Concurrent UsageApiKeyRemoved bumps caller_hash while resolveToMaster is in flight.
        cache.bump_key(caller, Some(200));

        cache.apply_resolved_master(
            caller,
            stale_master,
            pre.key_gen,
            pre.global_epoch,
            Some(199),
            None,
        );
        assert_eq!(
            cache.known_master(caller),
            None,
            "stale resolveToMaster must not restore a mapping after concurrent key bump"
        );
        assert_eq!(
            cache.generation(stale_master),
            1,
            "master hash is still defensively bumped"
        );
    }

    #[test]
    fn key_to_master_rotates_generations_without_dropping_recent_entries() {
        // Generational rotation preserves the most recent generation instead of
        // clearing all entries at once.
        let mut state = InvalidationState::default();
        let old_key = U256::from(1u64);
        let old_master = U256::from(10u64);
        state.key_to_master_prev.insert(old_key, old_master);

        let recent_key = U256::from(2u64);
        let recent_master = U256::from(20u64);
        state.key_to_master.insert(recent_key, recent_master);

        assert_eq!(state.lookup_master(old_key), Some(old_master));
        assert_eq!(state.lookup_master(recent_key), Some(recent_master));

        // Remove drops from both generations.
        state.remove_master_mapping(old_key);
        assert_eq!(state.lookup_master(old_key), None);
    }

    #[test]
    fn module_invalidation_helpers_without_init_do_not_panic() {
        invalidate_for_key("some_api_key");
        invalidate_for_usage_key_at_block("usage", Some(1));
        invalidate_for_account_hash(U256::from(1u64));
        assert!(!invalidate_for_account_hash_from_event(
            U256::from(1u64),
            Some(1)
        ));
        assert!(!invalidate_for_hash_from_event(U256::from(1u64), Some(1)));
        assert_eq!(current_bump_seq(), 0);
        bump_global_epoch(Some(1));
        reset_global_epoch(1);
    }
}
