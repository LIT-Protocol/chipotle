use crate::account_events::{EventInvalidation, invalidation_from_log};
pub use crate::accounts::contracts::account_config_contract::AccountConfig;
use crate::accounts::decode_revert::decode_contract_revert;
use crate::accounts::signer_pool::{SignerLease, SignerPool};
use crate::config::GLOBAL_NODE_CONFIG;
pub use crate::utils::chain_info::Chain;
pub use alloy::contract::CallBuilder;
pub use alloy::network::{Ethereum, TransactionBuilder, TxSigner};
pub use alloy::primitives::{Address, B256, U256};
pub use alloy::providers::{DynProvider, PendingTransactionBuilder, Provider, ProviderBuilder};
pub use alloy::rpc::types::BlockNumberOrTag;
pub use alloy::rpc::types::TransactionRequest;
use alloy::signers::Signer;
pub use alloy::signers::local::PrivateKeySigner;
pub use anyhow::Result;
pub use lit_core::utils::binary::hex_to_bytes;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration;

/// Upper bound on waiting for a broadcast transaction to be mined. The
/// configured chains mine ~2s blocks, so a healthy transaction confirms in
/// seconds; without a bound, a dropped or nonce-gapped transaction pins the
/// calling HTTP request (and its signer lease) forever. During the 2026-09-03
/// prod incident an RPC outage left two payers sending nonce-gapped
/// transactions, and every request that borrowed them hung until the client
/// gave up.
pub(crate) const TX_RECEIPT_TIMEOUT: Duration = Duration::from_secs(30);

/// Grace added to [`TX_RECEIPT_TIMEOUT`] for the *outer* deadline around
/// `get_receipt()`. Alloy's `with_timeout` only bounds the watcher's
/// `select!`; the receipt-fetch RPC awaits in `get_receipt` sit outside it
/// (see alloy heart.rs), so a blackholed RPC could outlast the watcher
/// timeout. The outer `tokio::time::timeout` is the hard bound.
pub(crate) const TX_RECEIPT_GRACE: Duration = Duration::from_secs(10);

/// Hard deadline for each single RPC round-trip in the send pipeline
/// (simulation, nonce fetch, broadcast). Alloy's HTTP transport sets no
/// request timeout of its own, so without this a blackholed RPC pins the
/// request forever even though the receipt wait is bounded.
pub(crate) const RPC_STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the receipt watcher polls for a pending transaction. Alloy
/// defaults non-local HTTP transports to 7s, but the configured chains mine
/// ~2s blocks, so 7s adds up to a full extra poll cycle of latency to every
/// write (and holds the signer lease that much longer).
pub(crate) const RPC_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// The shared signing client. A single instance is held for the lifetime of
/// the process. Nonces are pinned explicitly per send from [`NONCE_CACHE`]
/// rather than left to Alloy's `NonceFiller` cache. Signer-pool leasing still
/// serializes normal use per payer, while the oldest-lease fallback remains
/// non-blocking.
pub(crate) type SigningClient = DynProvider<Ethereum>;
pub(crate) type AccountConfigInstance = AccountConfig::AccountConfigInstance<SigningClient>;

static GLOBAL_READ_ONLY_CLIENT: OnceLock<SigningClient> = OnceLock::new();

fn rpc_url() -> Result<url::Url> {
    let node_config = GLOBAL_NODE_CONFIG
        .get()
        .ok_or_else(|| anyhow::anyhow!("Node configuration not found"))?;
    Ok(node_config.chain.rpc_url().parse()?)
}

fn read_only_provider() -> Result<SigningClient> {
    let provider = ProviderBuilder::new().connect_http(rpc_url()?).erased();
    provider.client().set_poll_interval(RPC_POLL_INTERVAL);
    Ok(provider)
}

pub(crate) fn signer_provider(wallet: PrivateKeySigner) -> Result<SigningClient> {
    let provider = ProviderBuilder::new()
        .wallet(wallet)
        .connect_http(rpc_url()?)
        .erased();
    provider.client().set_poll_interval(RPC_POLL_INTERVAL);
    Ok(provider)
}

/// Initialise the global read-only client. Must be called once at startup,
/// after `init_config()`, before account contract access.
pub async fn init_chain_clients() -> Result<()> {
    let provider = read_only_provider()?;
    GLOBAL_READ_ONLY_CLIENT.get_or_init(|| provider);
    Ok(())
}

pub(crate) async fn get_signable_account_config_contract(
    signer_pool: std::sync::Arc<SignerPool>,
) -> Result<(AccountConfigInstance, SignerLease, SigningClient), anyhow::Error> {
    let signer_handle = signer_pool.request().await?;
    let client = signer_handle
        .client
        .ok_or(anyhow::anyhow!("No signer available"))?;
    let lease = signer_handle.lease;
    let contract = get_account_config_contract(client.clone()).await?;

    Ok((contract, lease, client))
}

pub async fn get_account_config_contract(client: SigningClient) -> Result<AccountConfigInstance> {
    let node_config = GLOBAL_NODE_CONFIG
        .get()
        .ok_or_else(|| anyhow::anyhow!("Node configuration not found"))?;
    let account_config_address = hex_to_bytes(&node_config.contract_address)?;
    let account_config_address = Address::from_slice(&account_config_address);
    let contract = AccountConfig::new(account_config_address, client);
    Ok(contract)
}

pub async fn get_admin_api_payer_contract() -> Result<AccountConfigInstance> {
    let admin_signer = get_admin_api_signer().await?;
    let contract = get_account_config_contract(admin_signer).await?;
    Ok(contract)
}

pub async fn get_admin_api_signer() -> Result<SigningClient> {
    Ok(get_admin_api_signer_with_address().await?.0)
}

/// The admin signing client together with its own address. Callers that
/// broadcast from the admin wallet need the sender address to pin an
/// explicitly fetched nonce (all sends in this crate pin nonces; alloy's
/// `NonceFiller` stays installed but inert).
pub(crate) async fn get_admin_api_signer_with_address() -> Result<(SigningClient, Address)> {
    let node_config = GLOBAL_NODE_CONFIG
        .get()
        .ok_or_else(|| anyhow::anyhow!("Node configuration not found"))?;
    let chain_info = node_config.chain.info();
    let secret = crate::dstack::v1::get_admin_api_payer_key()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to get admin api payer key: {e}"))?;
    let wallet = PrivateKeySigner::from_bytes(&B256::from_slice(&secret))?
        .with_chain_id(Some(chain_info.chain_id));
    let address = wallet.address();

    Ok((signer_provider(wallet)?, address))
}

/// The shared read-only provider for the node's configured chain. Used by
/// callers that need a raw `eth_call` (e.g. EIP-1271 smart-contract-wallet
/// signature verification) rather than the account-config contract instance.
pub(crate) fn get_read_only_client() -> Result<SigningClient> {
    GLOBAL_READ_ONLY_CLIENT.get().cloned().ok_or_else(|| {
        anyhow::anyhow!("Read-only client not initialised — call init_chain_clients() at startup")
    })
}

pub(crate) async fn get_read_only_account_config_contract() -> Result<AccountConfigInstance> {
    let client = GLOBAL_READ_ONLY_CLIENT
        .get()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Read-only client not initialised — call init_chain_clients() at startup"
            )
        })?
        .clone();

    let contract = get_account_config_contract(client).await?;
    Ok(contract)
}

/// Authoritative metadata extracted from a mined transaction receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MinedTx {
    pub tx_hash: B256,
    pub block_number: Option<u64>,
    /// Owning master account hash decoded directly from the receipt's
    /// `WritesFacet` mutation event logs (when present), avoiding any
    /// `resolveToMaster` RPC on cold local writes.
    pub account_hash: Option<U256>,
}

/// Convert a mined transaction receipt into [`MinedTx`] (or a revert error).
///
/// `get_receipt()` resolves successfully even when the transaction reverted
/// on-chain — the receipt simply carries an EIP-658 status of 0. Treating that
/// as success would report a failed write (e.g. a reverted `newAccount`) as
/// having succeeded, leaving callers to act on state that was never persisted.
/// We inspect the status explicitly and surface a revert as an error. Returning
/// both `block_number` (falling back to receipt log heights if the outer field
/// is omitted) and any `WritesFacet` account hash decoded from the receipt's
/// logs lets callers advance watermarks and invalidate the owning master
/// account with zero extra RPCs.
fn receipt_to_mined_tx(receipt: alloy::rpc::types::TransactionReceipt) -> Result<MinedTx> {
    if !receipt.status() {
        return Err(anyhow::anyhow!(
            "transaction reverted on-chain (tx hash: {:#x}, block: {:?})",
            receipt.transaction_hash,
            receipt.block_number
        ));
    }

    let expected_emitter = receipt.to;
    let block_number = receipt
        .block_number
        .or_else(|| receipt.logs().iter().filter_map(|l| l.block_number).max());

    let account_hash = receipt.logs().iter().find_map(|log| {
        if let Some(to) = expected_emitter
            && log.address() != to
        {
            return None;
        }
        match invalidation_from_log(&log.inner) {
            Some(EventInvalidation::Account(master)) => Some(master),
            Some(EventInvalidation::UsageKey { account, .. }) => Some(account),
            None => None,
        }
    });

    Ok(MinedTx {
        tx_hash: receipt.transaction_hash,
        block_number,
        account_hash,
    })
}

/// Per-signer nonce allocator, replacing alloy's `NonceFiller`.
///
/// Differs from `NonceFiller` in two ways that both mattered in production:
///
/// 1. **Invalidated on failure.** `NonceFiller` increments optimistically and
///    is never rolled back after a failed or dropped broadcast, so one RPC
///    outage mid-send leaves the signer emitting nonce-gapped transactions
///    that can never mine (2026-09-03 prod incident). Here any broadcast
///    failure or receipt timeout removes the entry, and the next send
///    re-derives the nonce from the chain — the signer self-heals.
/// 2. **Reserved at read time.** `reserve`/`reserve_seeded` hand out a nonce
///    and advance the counter in the same locked operation, so two concurrent
///    borrowers of one signer (possible via the pool's all-busy fallback or a
///    force-freed stale lease) get *distinct* nonces instead of colliding on
///    the same one.
///
/// The happy path costs no RPC (reservation is a map lookup); a fetch happens
/// only on a cold or invalidated entry.
pub(crate) struct NonceCache(Mutex<HashMap<Address, u64>>);

impl NonceCache {
    fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Address, u64>> {
        // A poisoned mutex means a panic while holding the (await-free) lock;
        // the map itself can't be left mid-update, so recover the guard.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Atomically take the signer's next nonce and advance the counter.
    /// `None` on a cold/invalidated entry — the caller must fetch the pending
    /// nonce and call [`Self::reserve_seeded`].
    fn reserve(&self, signer: Address) -> Option<u64> {
        let mut map = self.lock();
        let next = map.get_mut(&signer)?;
        let taken = *next;
        *next = taken + 1;
        Some(taken)
    }

    /// Seed from a freshly fetched pending nonce and reserve in one locked
    /// step. `max(entry, fetched)` resolves both races: a concurrent cold-start
    /// borrower who fetched the same pending nonce gets the next slot instead
    /// of a duplicate, and a stale-low entry (the chain advanced behind our
    /// back) is corrected by the fetch.
    fn reserve_seeded(&self, signer: Address, fetched: u64) -> u64 {
        let mut map = self.lock();
        let entry = map.entry(signer).or_insert(fetched);
        let taken = (*entry).max(fetched);
        *entry = taken + 1;
        taken
    }

    /// Forget the signer's counter after a failed broadcast or a receipt
    /// timeout, when we can't know whether the nonce was consumed. The next
    /// send falls back to fetching the pending nonce from the RPC. In-flight
    /// reservations already handed out are unaffected.
    fn invalidate(&self, signer: Address) {
        self.lock().remove(&signer);
    }
}

static NONCE_CACHE: LazyLock<NonceCache> = LazyLock::new(NonceCache::new);

/// Drop a signer's nonce counter so the next send re-derives it from the
/// chain. For callers outside this module (e.g. the pool's rebalancer) after
/// a failed broadcast.
pub(crate) fn invalidate_nonce(signer: Address) {
    NONCE_CACHE.invalidate(signer);
}

/// Fetch the signer's pending-block nonce from the RPC, bounded by
/// [`RPC_STEP_TIMEOUT`].
pub(crate) async fn fetch_pending_nonce(client: &SigningClient, signer: Address) -> Result<u64> {
    let fetch = client
        .get_transaction_count(signer)
        .block_id(alloy::eips::BlockId::Number(BlockNumberOrTag::Pending));
    match tokio::time::timeout(RPC_STEP_TIMEOUT, fetch).await {
        Ok(Ok(nonce)) => Ok(nonce),
        Ok(Err(e)) => Err(anyhow::anyhow!(
            "pending-nonce fetch for {signer} failed: {e}"
        )),
        Err(_) => Err(anyhow::anyhow!(
            "pending-nonce fetch for {signer} timed out after {RPC_STEP_TIMEOUT:?}"
        )),
    }
}

/// Reserve the signer's next nonce: from the cache when warm (no RPC), else
/// from a bounded pending-nonce fetch seeded into the cache.
pub(crate) async fn reserve_nonce(client: &SigningClient, signer: Address) -> Result<u64> {
    if let Some(nonce) = NONCE_CACHE.reserve(signer) {
        return Ok(nonce);
    }
    let fetched = fetch_pending_nonce(client, signer).await?;
    Ok(NONCE_CACHE.reserve_seeded(signer, fetched))
}

/// Wait for a broadcast transaction to be mined and convert the receipt into
/// a success/failure result. Two nested bounds: alloy's watcher timeout
/// (`with_timeout`) and an outer `tokio::time::timeout` — the watcher timeout
/// alone does not bound the receipt-fetch RPC awaits inside `get_receipt`
/// (they sit outside its `select!`), so a blackholed RPC could otherwise hang
/// past it. On any failure the signer's nonce counter is invalidated (the
/// nonce may or may not have been consumed); a mined receipt — even a revert,
/// which still consumes its nonce — needs no cache update because the nonce
/// was reserved up front.
pub(crate) async fn wait_for_receipt(
    tx: PendingTransactionBuilder<Ethereum>,
    signer_address: Address,
) -> Result<MinedTx> {
    let tx_hash = *tx.tx_hash();
    let hard_bound = TX_RECEIPT_TIMEOUT + TX_RECEIPT_GRACE;
    let outcome = tokio::time::timeout(
        hard_bound,
        tx.with_timeout(Some(TX_RECEIPT_TIMEOUT)).get_receipt(),
    )
    .await;
    match outcome {
        Ok(Ok(receipt)) => receipt_to_mined_tx(receipt),
        Ok(Err(e)) => {
            NONCE_CACHE.invalidate(signer_address);
            Err(anyhow::anyhow!(
                "no receipt for transaction {tx_hash:#x} within {TX_RECEIPT_TIMEOUT:?}: {e}"
            ))
        }
        Err(_) => {
            NONCE_CACHE.invalidate(signer_address);
            Err(anyhow::anyhow!(
                "no receipt for transaction {tx_hash:#x}: receipt wait exceeded hard bound of {hard_bound:?}"
            ))
        }
    }
}

/// Complete a mined transaction's metadata if an unusual RPC omitted its
/// `block_number`. Uses the original receipt directly (0 RPCs) on the normal
/// path; if `block_number` is `None`, performs one bounded receipt re-query
/// rather than trusting a potentially-lagging `eth_blockNumber`. If still
/// `None`, leaves `block_number: None` so `blockchain_cache` activates its
/// temporary uncacheable fallback window.
async fn resolve_mined_tx(client: &SigningClient, mut mined: MinedTx) -> MinedTx {
    if mined.block_number.is_some() {
        return mined;
    }
    match tokio::time::timeout(
        RPC_STEP_TIMEOUT,
        client.get_transaction_receipt(mined.tx_hash),
    )
    .await
    {
        Ok(Ok(Some(receipt))) => {
            if let Ok(refreshed) = receipt_to_mined_tx(receipt) {
                mined.block_number = refreshed.block_number;
                if mined.account_hash.is_none() {
                    mined.account_hash = refreshed.account_hash;
                }
            }
        }
        Ok(Ok(None)) => {
            tracing::debug!(
                tx_hash = %mined.tx_hash,
                "mined receipt omitted block_number and receipt re-query returned None"
            );
        }
        Ok(Err(e)) => {
            tracing::debug!(
                tx_hash = %mined.tx_hash,
                "mined receipt omitted block_number and receipt re-query failed: {e}"
            );
        }
        Err(_) => {
            tracing::debug!(
                tx_hash = %mined.tx_hash,
                "mined receipt omitted block_number and receipt re-query timed out after {RPC_STEP_TIMEOUT:?}"
            );
        }
    }
    mined
}

pub async fn send_transaction<D>(
    function_call: CallBuilder<&SigningClient, D, Ethereum>,
    signer_pool: std::sync::Arc<SignerPool>,
    lease: SignerLease,
    client: SigningClient,
) -> Result<bool>
where
    D: alloy::contract::CallDecoder + Clone,
{
    send_transaction_with_block(function_call, signer_pool, lease, client)
        .await
        .map(|_| true)
}

pub async fn send_transaction_with_block<D>(
    function_call: CallBuilder<&SigningClient, D, Ethereum>,
    signer_pool: std::sync::Arc<SignerPool>,
    lease: SignerLease,
    client: SigningClient,
) -> Result<MinedTx>
where
    D: alloy::contract::CallDecoder + Clone,
{
    let signer_address = lease.address;

    // Call-before-send: dry-run via eth_call so any revert surfaces as a
    // decoded, human-readable error before we broadcast. No nonce is consumed
    // and no gas is spent on a failed simulation.
    match tokio::time::timeout(RPC_STEP_TIMEOUT, function_call.call()).await {
        Ok(Ok(_)) => {}
        Ok(Err(sim_err)) => {
            let decoded = decode_contract_revert(&sim_err);
            if let Err(release_err) = signer_pool.release(&lease).await {
                tracing::warn!("signer release after sim failure failed: {release_err}");
            }
            return Err(anyhow::anyhow!("Simulation failed: {decoded}"));
        }
        Err(_) => {
            if let Err(release_err) = signer_pool.release(&lease).await {
                tracing::warn!("signer release after sim timeout failed: {release_err}");
            }
            return Err(anyhow::anyhow!(
                "Simulation timed out after {RPC_STEP_TIMEOUT:?}"
            ));
        }
    }

    let nonce = match reserve_nonce(&client, signer_address).await {
        Ok(nonce) => nonce,
        Err(nonce_err) => {
            if let Err(release_err) = signer_pool.release(&lease).await {
                tracing::warn!("signer release after nonce failure failed: {release_err}");
            }
            return Err(anyhow::anyhow!("Failed to send transaction: {nonce_err}"));
        }
    };

    let first_err =
        match tokio::time::timeout(RPC_STEP_TIMEOUT, function_call.clone().nonce(nonce).send())
            .await
        {
            Ok(Ok(tx)) => {
                let result = match wait_for_receipt(tx, signer_address).await {
                    Ok(mined) => Ok(resolve_mined_tx(&client, mined).await),
                    Err(e) => Err(e),
                };
                // Never let a pool-release error mask a mined transaction:
                // callers rely on `Ok(block)` to run local cache invalidation.
                if let Err(release_err) = signer_pool.release(&lease).await {
                    tracing::warn!("signer release after transaction failed: {release_err}");
                }
                return result;
            }
            Ok(Err(e)) => {
                // The broadcast failed after the nonce was reserved; whether it
                // was consumed is unknowable here, so make the next send
                // re-derive it.
                NONCE_CACHE.invalidate(signer_address);
                e
            }
            Err(_) => {
                NONCE_CACHE.invalidate(signer_address);
                if let Err(release_err) = signer_pool.release(&lease).await {
                    tracing::warn!("signer release after broadcast timeout failed: {release_err}");
                }
                return Err(anyhow::anyhow!(
                    "Transaction broadcast timed out after {RPC_STEP_TIMEOUT:?}"
                ));
            }
        };

    let is_nonce_too_low = |err: &dyn std::error::Error| -> bool {
        let mut current = err;
        loop {
            let msg = current.to_string();
            if msg.contains("nonce too low")
                || msg.contains("transaction nonce is too low")
                || msg.contains("replacement transaction underpriced")
            {
                return true;
            }
            if let Some(source) = current.source() {
                current = source;
            } else {
                break;
            }
        }
        false
    };

    if !is_nonce_too_low(&first_err) {
        let decoded = decode_contract_revert(&first_err);
        if let Err(release_err) = signer_pool.release(&lease).await {
            tracing::warn!("signer release after broadcast failure failed: {release_err}");
        }
        return Err(anyhow::anyhow!("Failed to send transaction: {decoded}"));
    }

    // Another sender raced us to this nonce (a shared lease from the pool's
    // all-busy fallback, or a nonce consumed outside this process). Reserve a
    // fresh one and retry once; the cache was invalidated above, so this
    // re-derives from the chain unless a concurrent borrower re-seeded it.
    let fresh_nonce = match reserve_nonce(&client, signer_address).await {
        Ok(nonce) => nonce,
        Err(nonce_err) => {
            tracing::warn!("nonce resync failed: {nonce_err}");
            if let Err(release_err) = signer_pool.release(&lease).await {
                tracing::warn!("signer release after nonce resync failure failed: {release_err}");
            }
            return Err(anyhow::anyhow!(
                "Failed to send transaction (nonce resync failed): original error: {first_err}, nonce fetch error: {nonce_err}"
            ));
        }
    };

    let tx = match tokio::time::timeout(RPC_STEP_TIMEOUT, function_call.nonce(fresh_nonce).send())
        .await
    {
        Ok(Ok(tx)) => tx,
        Ok(Err(retry_err)) => {
            // The retry's reservation is dead too — a concurrent borrower may
            // have re-seeded the cache since the first invalidation, so this
            // second invalidation is not redundant.
            NONCE_CACHE.invalidate(signer_address);
            let decoded = decode_contract_revert(&retry_err);
            if let Err(release_err) = signer_pool.release(&lease).await {
                tracing::warn!("signer release after retry failure failed: {release_err}");
            }
            return Err(anyhow::anyhow!("Failed to send transaction: {decoded}"));
        }
        Err(_) => {
            NONCE_CACHE.invalidate(signer_address);
            if let Err(release_err) = signer_pool.release(&lease).await {
                tracing::warn!(
                    "signer release after retry broadcast timeout failed: {release_err}"
                );
            }
            return Err(anyhow::anyhow!(
                "Transaction retry broadcast timed out after {RPC_STEP_TIMEOUT:?}"
            ));
        }
    };

    let result = match wait_for_receipt(tx, signer_address).await {
        Ok(mined) => Ok(resolve_mined_tx(&client, mined).await),
        Err(e) => Err(e),
    };
    if let Err(release_err) = signer_pool.release(&lease).await {
        tracing::warn!("signer release after retry transaction failed: {release_err}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    // Lives here so the RPC fixture can install the private read-only client
    // without exposing a production setter. No live RPC or TEE is involved.
    #[tokio::test]
    async fn wallet_removal_invalidates_master_and_usage_key_caches() {
        // Run this fixture in its own test process: these OnceLocks cannot be
        // reset, and other tests intentionally exercise uninitialized clients.
        if !in_isolated_child(
            "wallet_removal_invalidates_master_and_usage_key_caches",
            "LIT_TEST_WALLET_REMOVAL_CHILD",
        ) {
            return;
        }

        use crate::accounts::blockchain_cache::{
            self, CachedMeta, CachedPermission, CachedValue, GrantDeadline,
        };
        use alloy::primitives::U256;
        use alloy::sol_types::SolEvent;

        let account = U256::from(0x103001u64);
        let usage_keys = [
            U256::from(0x103002u64),
            U256::from(0x103004u64),
            // Represents a tail-page key past the old 1,000-key listApiKeys cap.
            U256::from(0x104500u64),
        ];
        let unrelated = U256::from(0x103003u64);
        let cid = U256::from(42u64);
        let wallet = Address::repeat_byte(0x42);
        let path = U256::from(123u64);
        let contract_address = Address::repeat_byte(0x73);

        // No selectors allowed — account-wide invalidation must make ZERO RPCs.
        let rpc = SelectorTransport::new(&[]);
        rpc.install();
        let cache = blockchain_cache::get().unwrap();

        let seed_entry = |hash: U256, master: U256| async move {
            cache.record_master(hash, master);
            let meta = CachedMeta {
                key_gen: cache.generation(hash),
                master_hash: master,
                master_gen: cache.generation(master),
                global_epoch: 0,
            };
            cache
                .wallet_derivation_cache()
                .insert(
                    cache.wallet_derivation_key(hash, wallet),
                    CachedValue::new(path, meta),
                )
                .await;
            cache
                .use_wallet_cache()
                .insert(
                    cache.use_wallet_key(hash, cid, wallet),
                    CachedPermission::with_meta(true, GrantDeadline::Never, meta),
                )
                .await;
            cache
                .execute_and_wallet_cache()
                .insert(
                    cache.execute_and_wallet_key(hash, cid, wallet),
                    CachedPermission::with_meta((true, true), GrantDeadline::Never, meta),
                )
                .await;
        };

        seed_entry(account, account).await;
        for u in usage_keys {
            seed_entry(u, account).await;
        }
        seed_entry(unrelated, unrelated).await;

        let log = alloy::rpc::types::Log {
            inner: alloy::primitives::Log {
                address: contract_address,
                data: AccountConfig::WalletDerivationRemoved {
                    apiKeyHash: account,
                    pkpId: wallet,
                }
                .encode_log_data(),
            },
            block_number: Some(500),
            ..Default::default()
        };
        crate::account_events::process_logs(&[log.clone(), log]);

        assert!(
            rpc.calls().is_empty(),
            "master-keyed invalidation must issue ZERO RPCs"
        );

        for hash in [account, usage_keys[0], usage_keys[1], usage_keys[2]] {
            assert_eq!(
                cache
                    .wallet_derivation_cache()
                    .get(&cache.wallet_derivation_key(hash, wallet))
                    .await,
                None,
                "deleted wallet derivation must miss for {hash}"
            );
            assert_eq!(
                cache
                    .use_wallet_cache()
                    .get(&cache.use_wallet_key(hash, cid, wallet))
                    .await,
                None,
                "wallet permission must miss for {hash}"
            );
            assert_eq!(
                cache
                    .execute_and_wallet_cache()
                    .get(&cache.execute_and_wallet_key(hash, cid, wallet))
                    .await,
                None,
                "combined permission must miss for {hash}"
            );
        }
        assert!(
            cache
                .wallet_derivation_cache()
                .get(&cache.wallet_derivation_key(unrelated, wallet))
                .await
                .is_some()
        );
        assert!(
            cache
                .use_wallet_cache()
                .get(&cache.use_wallet_key(unrelated, cid, wallet))
                .await
                .is_some()
        );
        assert!(
            cache
                .execute_and_wallet_cache()
                .get(&cache.execute_and_wallet_key(unrelated, cid, wallet))
                .await
                .is_some()
        );
    }

    // The deadline a grant is cached with comes atomically from
    // `canExecuteActionWithMeta` (1 RPC per key), and sustained use cannot keep
    // the grant past it.
    #[tokio::test]
    async fn cached_grant_is_rechecked_on_chain_at_usage_key_expiration() {
        if !in_isolated_child(
            "cached_grant_is_rechecked_on_chain_at_usage_key_expiration",
            "LIT_TEST_GRANT_EXPIRY_CHILD",
        ) {
            return;
        }

        use crate::accounts::blockchain_cache::{self, GrantDeadline};
        use crate::accounts::can_execute_action;
        use crate::utils::parse_with_hash::api_key_hash;
        use alloy::primitives::U256;
        use alloy::sol_types::SolCall;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        let unix_now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let (expiring, never) = ("issue-165-expiring", "issue-165-never");
        let (master, cid) = (U256::from(0x165u64), U256::from(165u64));
        // Use +3s so subsecond truncation still leaves >= 2s for setup/assertions on loaded CI.
        let expiration = unix_now().as_secs() + 3;
        let deadline = Duration::from_secs(expiration);

        let check = AccountConfig::canExecuteActionWithMetaCall::SELECTOR;
        let encode = |allowed: bool, exp: u64, blk: u64| {
            AccountConfig::canExecuteActionWithMetaCall::abi_encode_returns(
                &AccountConfig::canExecuteActionWithMetaReturn {
                    allowed,
                    masterAccountHash: master,
                    expiration: U256::from(exp),
                    blockNumber: U256::from(blk),
                },
            )
        };

        let rpc = SelectorTransport::new(&[check]);
        // Each key's first lookup costs ONE atomic RPC (no listApiKeys call).
        rpc.push(check, encode(true, expiration, 100));
        rpc.push(check, encode(true, 0, 100));
        // The re-check once `expiring` has expired.
        rpc.push(check, encode(false, expiration, 101));
        rpc.install();
        let cache = blockchain_cache::get().unwrap();

        let mut uses = 0;
        while unix_now() + Duration::from_millis(150) < deadline {
            assert!(can_execute_action(expiring, cid).await.unwrap());
            assert!(can_execute_action(never, cid).await.unwrap());
            uses += 1;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(uses > 1, "{uses} uses before expiry");
        assert_eq!(rpc.calls().len(), 2, "only one RPC per cold key");

        let deadline_of = |api_key| async move {
            let key = cache.execute_action_key(api_key_hash(api_key), cid);
            cache
                .execute_action_cache()
                .get(&key)
                .await
                .map(|p| p.deadline)
        };
        assert_eq!(
            deadline_of(expiring).await,
            Some(GrantDeadline::At(deadline))
        );
        assert_eq!(deadline_of(never).await, Some(GrantDeadline::Never));

        tokio::time::sleep(deadline.saturating_sub(unix_now()) + Duration::from_millis(20)).await;
        assert!(
            can_execute_action(never, cid).await.unwrap(),
            "a key that never expires keeps its cached grant"
        );
        assert!(
            !can_execute_action(expiring, cid).await.unwrap(),
            "an expired key's grant must be re-checked on chain"
        );
        assert!(!can_execute_action(expiring, cid).await.unwrap());
        assert_eq!(rpc.calls().len(), 3, "exactly one post-expiry re-check");
    }

    /// End-to-end test for atomic expiration & block watermarks:
    /// - `UsageApiKeySet` at block 200 shortens expiration.
    /// - A subsequent group mutation at block 205 bumps the master account.
    /// - A lagging RPC response at block 199 (carrying the pre-change expiry)
    ///   is rejected and retried; block 205's shortened expiration wins and is
    ///   enforced without relying on any `listApiKeys` seeding.
    #[tokio::test]
    async fn usage_key_set_event_rederives_grant_deadline_and_rejects_lagging_rpc() {
        if !in_isolated_child(
            "usage_key_set_event_rederives_grant_deadline_and_rejects_lagging_rpc",
            "LIT_TEST_DEADLINE_REDERIVE_CHILD",
        ) {
            return;
        }

        use crate::account_events::process_logs;
        use crate::accounts::blockchain_cache::{self, GrantDeadline};
        use crate::accounts::can_execute_action;
        use crate::utils::parse_with_hash::api_key_hash;
        use alloy::primitives::U256;
        use alloy::sol_types::{SolCall, SolEvent};
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        let unix_now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let key = "issue-468-expiration-shortened";
        let (master, hash) = (U256::from(2u64), api_key_hash(key));
        let cid = U256::from(468u64);
        let check = AccountConfig::canExecuteActionWithMetaCall::SELECTOR;
        let encode = |allowed: bool, exp: u64, blk: u64| {
            AccountConfig::canExecuteActionWithMetaCall::abi_encode_returns(
                &AccountConfig::canExecuteActionWithMetaReturn {
                    allowed,
                    masterAccountHash: master,
                    expiration: U256::from(exp),
                    blockNumber: U256::from(blk),
                },
            )
        };

        let rpc = SelectorTransport::new(&[check]);
        // Initial warm fill: never expires, block 199.
        rpc.push(check, encode(true, 0, 199));
        // Owner shortens expiration at block 200, then updates a group at block 205.
        // Use +3s so subsecond truncation still leaves >= 2s for setup/assertions on loaded CI.
        let expiration = unix_now().as_secs() + 3;
        let deadline = Duration::from_secs(expiration);
        // First refill hits a lagging replica at block 199 (still claiming no expiry!) — MUST be rejected.
        rpc.push(check, encode(true, 0, 199));
        // Retry lands on a caught-up replica at block 205 with the shortened expiration.
        rpc.push(check, encode(true, expiration, 205));
        // Post-expiry re-check returns false at block 206.
        rpc.push(check, encode(false, expiration, 206));
        rpc.install();

        let cache = blockchain_cache::get().unwrap();
        let deadline_of = || async move {
            let k = cache.execute_action_key(hash, cid);
            cache
                .execute_action_cache()
                .get(&k)
                .await
                .map(|p| p.deadline)
        };

        assert!(can_execute_action(key, cid).await.unwrap());
        assert!(can_execute_action(key, cid).await.unwrap());
        assert_eq!(deadline_of().await, Some(GrantDeadline::Never));
        assert_eq!(rpc.calls().len(), 1);

        // Deliver UsageApiKeySet (block 200) followed by GroupUpdated (block 205).
        process_logs(&[
            alloy::rpc::types::Log {
                inner: alloy::primitives::Log {
                    address: Address::ZERO,
                    data: AccountConfig::UsageApiKeySet {
                        accountApiKeyHash: master,
                        usageApiKeyHash: hash,
                    }
                    .encode_log_data(),
                },
                block_number: Some(200),
                ..Default::default()
            },
            alloy::rpc::types::Log {
                inner: alloy::primitives::Log {
                    address: Address::ZERO,
                    data: AccountConfig::GroupUpdated {
                        accountApiKeyHash: master,
                        groupId: U256::from(1u64),
                    }
                    .encode_log_data(),
                },
                block_number: Some(205),
                ..Default::default()
            },
        ]);

        assert!(can_execute_action(key, cid).await.unwrap());
        assert_eq!(
            deadline_of().await,
            Some(GrantDeadline::At(deadline)),
            "lagging block 199 must be rejected and shortened expiry adopted"
        );
        // 1 initial + 1 rejected lagging read + 1 caught-up read = 3 total.
        assert_eq!(rpc.calls().len(), 3);

        tokio::time::sleep(deadline.saturating_sub(unix_now()) + Duration::from_millis(20)).await;
        assert!(
            !can_execute_action(key, cid).await.unwrap(),
            "the shortened expiration must be enforced"
        );
        assert!(!can_execute_action(key, cid).await.unwrap());
        assert_eq!(rpc.calls().len(), 4);
    }

    /// Re-run test `name` alone in a child process with `child_env` set, as
    /// the fixtures above do: the read-only client they install is
    /// process-wide and cannot be reset. Returns whether this is the child,
    /// which runs the test body.
    fn in_isolated_child(name: &str, child_env: &str) -> bool {
        if std::env::var_os(child_env).is_some() {
            return true;
        }
        let test = format!("accounts::signable_contract::tests::{name}");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test.as_str(), "--nocapture"])
            .env(child_env, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "isolated {name} must run and pass: {stdout}\n{stderr}"
        );
        false
    }

    /// Read-only RPC fixture that answers each `eth_call` from the mock queue
    /// of its function selector, so calls in flight together cannot take each
    /// other's responses. It records the selectors called and runs `on_call`
    /// as each call is sent. With a `barrier`, no call is answered until that
    /// many are in flight.
    #[derive(Clone)]
    struct SelectorTransport {
        queues: std::sync::Arc<HashMap<[u8; 4], alloy::transports::mock::Asserter>>,
        calls: std::sync::Arc<Mutex<Vec<[u8; 4]>>>,
        on_call: std::sync::Arc<dyn Fn([u8; 4]) + Send + Sync>,
        barrier: Option<std::sync::Arc<tokio::sync::Barrier>>,
    }

    impl SelectorTransport {
        fn new(selectors: &[[u8; 4]]) -> Self {
            Self {
                queues: std::sync::Arc::new(
                    selectors
                        .iter()
                        .map(|selector| (*selector, Default::default()))
                        .collect(),
                ),
                calls: Default::default(),
                on_call: std::sync::Arc::new(|_| {}),
                barrier: None,
            }
        }

        fn push(&self, selector: [u8; 4], response: Vec<u8>) {
            self.queues[&selector].push_success(&alloy::primitives::Bytes::from(response));
        }

        /// Selectors called so far, sorted: concurrent calls have no order.
        fn calls(&self) -> Vec<[u8; 4]> {
            Self::sorted(self.calls.lock().unwrap().clone())
        }

        /// [`Self::calls`], then forget them.
        fn take_calls(&self) -> Vec<[u8; 4]> {
            Self::sorted(std::mem::take(&mut *self.calls.lock().unwrap()))
        }

        fn sorted(mut selectors: Vec<[u8; 4]>) -> Vec<[u8; 4]> {
            selectors.sort();
            selectors
        }

        /// Install as the process's read-only client and start the cache.
        fn install(&self) {
            let client = ProviderBuilder::new()
                .connect_client(alloy::rpc::client::RpcClient::new(self.clone(), true))
                .erased();
            assert!(GLOBAL_READ_ONLY_CLIENT.set(client).is_ok());
            GLOBAL_NODE_CONFIG
                .set(crate::config::NodeConfig {
                    chain: Chain::Anvil,
                    contract_address: Address::repeat_byte(0x73).to_string(),
                })
                .unwrap();
            crate::accounts::blockchain_cache::init();
        }
    }

    impl tonic::codegen::Service<alloy::rpc::json_rpc::RequestPacket> for SelectorTransport {
        type Response = alloy::rpc::json_rpc::ResponsePacket;
        type Error = alloy::transports::TransportError;
        type Future = alloy::transports::TransportFut<'static>;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: alloy::rpc::json_rpc::RequestPacket) -> Self::Future {
            let json = serde_json::to_value(&request).unwrap();
            assert_eq!(json["method"], "eth_call", "unexpected RPC: {json}");
            let transaction: TransactionRequest =
                serde_json::from_value(json["params"][0].clone()).unwrap();
            let selector: [u8; 4] = transaction.input.input().unwrap()[..4].try_into().unwrap();
            self.calls.lock().unwrap().push(selector);
            (self.on_call)(selector);
            let asserter = self.queues.get(&selector).unwrap_or_else(|| {
                panic!(
                    "unexpected call to {}",
                    alloy::primitives::hex::encode(selector)
                )
            });
            let mut inner = alloy::transports::mock::MockTransport::new(asserter.clone());
            let barrier = self.barrier.clone();
            Box::pin(async move {
                if let Some(barrier) = barrier {
                    barrier.wait().await;
                }
                tonic::codegen::Service::call(&mut inner, request).await
            })
        }
    }

    /// End-to-end test for local HTTP invalidation (`invalidate_for_account_at_block`)
    /// when a cold usage key performs an account mutation: resolves master once
    /// via `resolveToMaster`, invalidates master + sibling usage keys + caller,
    /// and makes zero RPCs on subsequent mutations.
    #[tokio::test]
    async fn local_usage_key_mutation_resolves_master_once_then_zero_rpcs() {
        if !in_isolated_child(
            "local_usage_key_mutation_resolves_master_once_then_zero_rpcs",
            "LIT_TEST_LOCAL_RESOLVE_MASTER_CHILD",
        ) {
            return;
        }

        use crate::accounts::blockchain_cache;
        use crate::accounts::can_execute_action;
        use alloy::primitives::U256;
        use alloy::sol_types::SolCall;

        let check = AccountConfig::canExecuteActionWithMetaCall::SELECTOR;
        let resolve = AccountConfig::resolveToMasterCall::SELECTOR;
        let (caller_usage, sibling_usage) = ("local-mut-caller", "local-mut-sibling");
        let (master, cid) = (U256::from(0x555u64), U256::from(1u64));
        let encode = |allowed: bool, blk: u64| {
            AccountConfig::canExecuteActionWithMetaCall::abi_encode_returns(
                &AccountConfig::canExecuteActionWithMetaReturn {
                    allowed,
                    masterAccountHash: master,
                    expiration: U256::ZERO,
                    blockNumber: U256::from(blk),
                },
            )
        };

        let rpc = SelectorTransport::new(&[check, resolve]);
        // Warm sibling usage key (caller_usage has never been seen on this node).
        rpc.push(check, encode(true, 100));
        // First local invalidation by cold caller_usage calls resolveToMaster once.
        rpc.push(
            resolve,
            AccountConfig::resolveToMasterCall::abi_encode_returns(&master),
        );
        // Sibling misses at new master gen and sees revocation at block 101.
        rpc.push(check, encode(false, 101));
        // After 2nd and 3rd mutations by caller_usage, sibling re-fetches again.
        rpc.push(check, encode(true, 103));
        rpc.install();

        assert!(can_execute_action(sibling_usage, cid).await.unwrap());
        assert_eq!(rpc.take_calls(), vec![check]);

        blockchain_cache::invalidate_for_account_at_block(caller_usage, Some(101)).await;
        assert_eq!(rpc.take_calls(), vec![resolve]);

        // Sibling is invalidated immediately.
        assert!(!can_execute_action(sibling_usage, cid).await.unwrap());
        assert_eq!(rpc.take_calls(), vec![check]);

        // 2nd AND 3rd mutations by caller_usage must BOTH stay on the 0-RPC
        // fast path (verifying `caller -> master` was NOT cleared on the 2nd
        // mutation) and still invalidate sibling usage keys.
        blockchain_cache::invalidate_for_account_at_block(caller_usage, Some(102)).await;
        assert!(rpc.take_calls().is_empty());
        blockchain_cache::invalidate_for_account_at_block(caller_usage, Some(103)).await;
        assert!(rpc.take_calls().is_empty());

        assert!(can_execute_action(sibling_usage, cid).await.unwrap());
        assert_eq!(rpc.take_calls(), vec![check]);
    }

    /// Regression for M3: if a cold usage key performs a local account mutation
    /// and `resolveToMaster` fails (RPC error) or returns `0` (lagging replica),
    /// `key_to_master` must NOT be poisoned with `caller -> caller`. Once
    /// `resolveToMaster` succeeds on a subsequent mutation, the real master is
    /// resolved, cached, and sibling keys are invalidated immediately.
    #[tokio::test]
    async fn cold_usage_key_resolve_error_and_none_do_not_poison_mapping() {
        if !in_isolated_child(
            "cold_usage_key_resolve_error_and_none_do_not_poison_mapping",
            "LIT_TEST_COLD_RESOLVE_NO_POISON_CHILD",
        ) {
            return;
        }

        use crate::accounts::blockchain_cache;
        use crate::accounts::can_execute_action;
        use crate::utils::parse_with_hash::api_key_hash;
        use alloy::primitives::U256;
        use alloy::sol_types::SolCall;

        let check = AccountConfig::canExecuteActionWithMetaCall::SELECTOR;
        let resolve = AccountConfig::resolveToMasterCall::SELECTOR;
        let (caller_usage, sibling_usage) = ("cold-poison-caller", "cold-poison-sibling");
        let (master, cid) = (U256::from(0x666u64), U256::from(2u64));
        let encode = |allowed: bool, blk: u64| {
            AccountConfig::canExecuteActionWithMetaCall::abi_encode_returns(
                &AccountConfig::canExecuteActionWithMetaReturn {
                    allowed,
                    masterAccountHash: master,
                    expiration: U256::ZERO,
                    blockNumber: U256::from(blk),
                },
            )
        };

        let rpc = SelectorTransport::new(&[check, resolve]);
        // Warm sibling usage key.
        rpc.push(check, encode(true, 100));
        // 1st mutation: resolveToMaster returns an RPC error.
        rpc.queues
            .get(&resolve)
            .unwrap()
            .push_failure_msg("transient rpc error");
        // 2nd mutation: resolveToMaster returns 0 (lagging replica -> Ok(None)).
        rpc.push(
            resolve,
            AccountConfig::resolveToMasterCall::abi_encode_returns(&U256::ZERO),
        );
        // 3rd mutation: resolveToMaster succeeds and returns `master`.
        rpc.push(
            resolve,
            AccountConfig::resolveToMasterCall::abi_encode_returns(&master),
        );
        // Sibling sees revocation at block 103.
        rpc.push(check, encode(false, 103));
        rpc.install();

        let cache = blockchain_cache::get().unwrap();
        let caller_hash = api_key_hash(caller_usage);

        assert!(can_execute_action(sibling_usage, cid).await.unwrap());
        assert_eq!(rpc.take_calls(), vec![check]);

        // 1st mutation (RPC error): mapping must remain None, never poisoned to caller -> caller.
        blockchain_cache::invalidate_for_account_at_block(caller_usage, Some(101)).await;
        assert_eq!(rpc.take_calls(), vec![resolve]);
        assert_eq!(cache.known_master(caller_hash), None);

        // 2nd mutation (Ok(None) / 0): mapping must still remain None.
        blockchain_cache::invalidate_for_account_at_block(caller_usage, Some(102)).await;
        assert_eq!(rpc.take_calls(), vec![resolve]);
        assert_eq!(cache.known_master(caller_hash), None);

        // 3rd mutation (Ok(Some(master))): resolves, records U -> M, and bumps M immediately.
        blockchain_cache::invalidate_for_account_at_block(caller_usage, Some(103)).await;
        assert_eq!(rpc.take_calls(), vec![resolve]);
        assert_eq!(cache.known_master(caller_hash), Some(master));

        assert!(!can_execute_action(sibling_usage, cid).await.unwrap());
        assert_eq!(rpc.take_calls(), vec![check]);
    }

    /// Loop-level regression test for `account_events::run_event_listener_with_interval`
    /// covering M1 (64-block late-log overlap + `eth_blockNumber` outage epoch
    /// bump), M2 (2-poll confirmation for forward jumps and backward resets +
    /// watermark reset on deep reorg), and L6 (actual-span chunk halving +
    /// 5-failure min-chunk epoch bump).
    #[tokio::test]
    async fn account_event_listener_handles_anomalous_heads_late_logs_and_outages() {
        if !in_isolated_child(
            "account_event_listener_handles_anomalous_heads_late_logs_and_outages",
            "LIT_TEST_EVENT_LISTENER_EDGE_BRANCHES_CHILD",
        ) {
            return;
        }

        use crate::account_events::{
            new_block_watermark, run_event_listener_with_config, run_event_listener_with_interval,
        };
        use crate::accounts::blockchain_cache::{self, MetaRead};
        use crate::supervisor::TaskHealth;
        use alloy::primitives::U256;
        use alloy::rpc::client::RpcClient;
        use alloy::rpc::json_rpc::{RequestPacket, ResponsePacket};
        use alloy::sol_types::SolEvent;
        use alloy::transports::{TransportError, TransportFut};
        use std::collections::{HashMap, VecDeque};
        use std::sync::Arc;
        use tonic::codegen::Service;

        let contract_address = Address::repeat_byte(0x73);
        let master = U256::from(0x777001u64);
        let usage = U256::from(0x777002u64);
        let cid = U256::from(11u64);

        type LogBatchQueue = Arc<Mutex<VecDeque<Result<Vec<alloy::rpc::types::Log>, String>>>>;
        type BlockHashesMap = Arc<Mutex<HashMap<u64, Option<B256>>>>;

        fn mock_block_json(block_num: u64, hash: B256) -> serde_json::Value {
            let mut header: alloy::rpc::types::Header = Default::default();
            header.inner.number = block_num;
            header.hash = hash;
            let block = alloy::rpc::types::Block::<alloy::rpc::types::Transaction>::empty(header);
            serde_json::to_value(block).unwrap()
        }

        #[derive(Clone)]
        struct ScriptedRpc {
            heads: Arc<Mutex<VecDeque<Result<u64, String>>>>,
            logs_behavior: LogBatchQueue,
            log_queries: Arc<Mutex<Vec<(u64, u64)>>>,
            block_hashes: BlockHashesMap,
        }

        impl Service<RequestPacket> for ScriptedRpc {
            type Response = ResponsePacket;
            type Error = TransportError;
            type Future = TransportFut<'static>;

            fn poll_ready(
                &mut self,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }

            fn call(&mut self, request: RequestPacket) -> Self::Future {
                let json = serde_json::to_value(&request).unwrap();
                let id = json["id"].clone();
                let method = json["method"].as_str().unwrap().to_string();
                let response_json = match method.as_str() {
                    "eth_blockNumber" => {
                        let mut q = self.heads.lock().unwrap();
                        let next = if q.len() > 1 {
                            q.pop_front().unwrap()
                        } else {
                            q.front().cloned().unwrap_or(Ok(100))
                        };
                        match next {
                            Ok(n) => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": format!("0x{n:x}")
                            }),
                            Err(msg) => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32000, "message": msg }
                            }),
                        }
                    }
                    "eth_getBlockByNumber" => {
                        let num_str = json["params"][0].as_str().unwrap();
                        let num =
                            u64::from_str_radix(num_str.trim_start_matches("0x"), 16).unwrap();
                        let hashes = self.block_hashes.lock().unwrap();
                        let result = match hashes.get(&num) {
                            Some(None) => serde_json::Value::Null,
                            Some(Some(h)) => mock_block_json(num, *h),
                            None => mock_block_json(num, B256::from(U256::from(num + 1))),
                        };
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": result
                        })
                    }
                    "eth_getLogs" => {
                        let filter = &json["params"][0];
                        let parse_hex =
                            |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
                        let from = parse_hex(filter["fromBlock"].as_str().unwrap());
                        let to = parse_hex(filter["toBlock"].as_str().unwrap());
                        self.log_queries.lock().unwrap().push((from, to));

                        let mut q = self.logs_behavior.lock().unwrap();
                        let next = q.pop_front().unwrap_or_else(|| Ok(vec![]));
                        match next {
                            Ok(logs) => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": logs
                            }),
                            Err(msg) => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32005, "message": msg }
                            }),
                        }
                    }
                    other => panic!("unexpected RPC method: {other}"),
                };
                let packet: ResponsePacket = serde_json::from_value(response_json).unwrap();
                Box::pin(async move { Ok(packet) })
            }
        }

        let heads = Arc::new(Mutex::new(VecDeque::from([
            // Cold start at block 100 (watermark=99, floor=100, global_epoch=1).
            Ok(100),
            // Advance to block 130 (empty logs).
            Ok(130),
            // Bogus single-poll forward jump (> 20k) -> must be IGNORED when
            // next poll returns normal head 135!
            Ok(50_000),
            // Normal head 135: delayed log from block 100 appears within the
            // 64-block overlap window (72..=135 clamped to floor=100 -> 100..=135)!
            Ok(135),
            Ok(135),
        ])));

        let late_log = alloy::rpc::types::Log {
            inner: alloy::primitives::Log {
                address: contract_address,
                data: AccountConfig::GroupRemoved {
                    apiKeyHash: master,
                    groupId: U256::from(1u64),
                }
                .encode_log_data(),
            },
            block_number: Some(100),
            block_hash: Some(B256::repeat_byte(0xCC)),
            log_index: Some(0),
            ..Default::default()
        };

        let logs_behavior = Arc::new(Mutex::new(VecDeque::from([
            // Poll for 100..=130: lagging indexer hasn't indexed block 100 yet.
            Ok(vec![]),
            // Poll for 100..=135 (via 64-block overlap): late log at block 100 appears!
            Ok(vec![late_log]),
        ])));
        let log_queries = Arc::new(Mutex::new(Vec::new()));
        let block_hashes: BlockHashesMap = Arc::new(Mutex::new(HashMap::new()));

        let transport = ScriptedRpc {
            heads: heads.clone(),
            logs_behavior: logs_behavior.clone(),
            log_queries: log_queries.clone(),
            block_hashes: block_hashes.clone(),
        };
        let client = ProviderBuilder::new()
            .connect_client(RpcClient::new(transport, true))
            .erased();
        assert!(GLOBAL_READ_ONLY_CLIENT.set(client).is_ok());
        GLOBAL_NODE_CONFIG
            .set(crate::config::NodeConfig {
                chain: Chain::Anvil,
                contract_address: contract_address.to_string(),
            })
            .unwrap();
        blockchain_cache::init();
        let cache = blockchain_cache::get().unwrap();
        let health = TaskHealth::new();
        let state = health.register("account_event_listener");
        let watermark = new_block_watermark();

        let handle = tokio::spawn(run_event_listener_with_interval(
            watermark.clone(),
            state.clone(),
            Duration::from_millis(5),
        ));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while (watermark.load_watermark() != 135 || cache.generation(master) == 0)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            watermark.load_watermark(),
            135,
            "bogus 50_000 head must not advance cursor"
        );
        assert!(
            cache.generation(master) >= 1,
            "late log from block 100 must be caught by 64-block overlap window"
        );
        // Verify global_min_block was NOT poisoned to 50_000: a read at block 135 succeeds.
        assert!(
            cache
                .execute_action(usage, cid, || async move {
                    Ok(MetaRead {
                        value: true,
                        master_hash: master,
                        expiration: U256::ZERO,
                        block_number: 135,
                    })
                })
                .await
                .unwrap()
        );

        // Next: shallow reorg at same height 135 replaces block 135
        // with a different block hash and ZERO matching logs -> canonical tip
        // divergence detects the reorg and bumps global epoch!
        let epoch_before_zero_log_reorg = cache.snapshot(usage).global_epoch;
        {
            block_hashes
                .lock()
                .unwrap()
                .insert(135, Some(B256::repeat_byte(0xFE)));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while cache.snapshot(usage).global_epoch == epoch_before_zero_log_reorg
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            cache.snapshot(usage).global_epoch > epoch_before_zero_log_reorg,
            "zero-log shallow reorg must be detected via canonical block hash checkpoint"
        );

        // Next: confirmed forward jump (40_000 twice) -> jumps cursor & bumps global epoch.
        let epoch_before_fwd = cache.snapshot(usage).global_epoch;
        {
            let mut q = heads.lock().unwrap();
            q.clear();
            q.push_back(Ok(40_000));
            q.push_back(Ok(40_001));
            q.push_back(Ok(40_001));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while watermark.load_watermark() < 40_001 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(watermark.load_watermark(), 40_001);
        assert!(
            cache.snapshot(usage).global_epoch > epoch_before_fwd,
            "confirmed forward jump must bump global epoch"
        );

        // Next: two stale backward heads (200 twice) while canonical
        // block 40_001 STILL exists with its recorded hash must be REJECTED
        // (lagging replica must NOT wipe watermarks!).
        let epoch_before_lagging_back = cache.snapshot(usage).global_epoch;
        {
            let mut q = heads.lock().unwrap();
            q.clear();
            q.push_back(Ok(200));
            q.push_back(Ok(200));
            q.push_back(Ok(40_001));
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            watermark.load_watermark(),
            40_001,
            "lagging backward head must be rejected while canonical block 40_001 still matches"
        );
        assert_eq!(
            cache.snapshot(usage).global_epoch,
            epoch_before_lagging_back
        );

        // Now simulate a REAL chain reset where block 40_001 no longer exists
        // (`None`) -> confirmed backward reset clears stale high watermarks so
        // reads at block 200 succeed!
        let epoch_before_back = cache.snapshot(usage).global_epoch;
        {
            block_hashes.lock().unwrap().insert(40_001, None);
            let mut q = heads.lock().unwrap();
            q.clear();
            q.push_back(Ok(200));
            q.push_back(Ok(200));
            q.push_back(Ok(200));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while cache.snapshot(usage).global_epoch == epoch_before_back
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(cache.snapshot(usage).global_epoch > epoch_before_back);
        assert!(
            !cache
                .execute_action(usage, cid, || async move {
                    Ok(MetaRead {
                        value: false,
                        master_hash: master,
                        expiration: U256::ZERO,
                        block_number: 200,
                    })
                })
                .await
                .unwrap(),
            "backward reset must clear stale high watermarks so block 200 succeeds"
        );

        // Next: persistent eth_getLogs failures at small span (200..=205) ->
        // actual_span <= 10 immediately counts toward 5 consecutive failures
        // (no wasted halving polls!) and bumps global epoch + advances cursor to 205.
        let epoch_before_getlogs_fail = cache.snapshot(usage).global_epoch;
        {
            let mut lq = logs_behavior.lock().unwrap();
            lq.clear();
            for _ in 0..6 {
                lq.push_back(Err("eth_getLogs unavailable".to_string()));
            }
            let mut q = heads.lock().unwrap();
            q.clear();
            q.push_back(Ok(205));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while (cache.snapshot(usage).global_epoch == epoch_before_getlogs_fail
            || watermark.load_watermark() != 205)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(watermark.load_watermark(), 205);
        assert!(
            cache.snapshot(usage).global_epoch > epoch_before_getlogs_fail,
            "5 consecutive min-chunk eth_getLogs failures must bump global epoch"
        );

        // Finally: 5 consecutive eth_blockNumber failures must bump global epoch
        // so warm grants cannot slide indefinitely during an RPC outage.
        let epoch_before_head_fail = cache.snapshot(usage).global_epoch;
        {
            let mut q = heads.lock().unwrap();
            q.clear();
            q.push_back(Err("rpc down".to_string()));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while cache.snapshot(usage).global_epoch == epoch_before_head_fail
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        handle.abort();
        let _ = handle.await;
        assert!(
            cache.snapshot(usage).global_epoch > epoch_before_head_fail,
            "persistent eth_blockNumber failures must bump global epoch"
        );

        // Frozen RPC head with short `max_no_progress` bumps global epoch once
        // stalled instead of staying green forever.
        let epoch_before_stall = cache.snapshot(usage).global_epoch;
        {
            let mut q = heads.lock().unwrap();
            q.clear();
            q.push_back(Ok(205));
        }
        let stall_handle = tokio::spawn(run_event_listener_with_config(
            watermark.clone(),
            state.clone(),
            Duration::from_millis(5),
            Duration::from_millis(35),
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while cache.snapshot(usage).global_epoch == epoch_before_stall
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stall_handle.abort();
        let _ = stall_handle.await;
        assert!(
            cache.snapshot(usage).global_epoch > epoch_before_stall,
            "frozen head exceeding max_no_progress must trigger protective global-epoch bump"
        );
    }

    /// `probe_views_facet_compatibility()` queries `IDiamondLoupe.facets()` and
    /// validates all 43 unified `ViewsFacet` selectors, rejecting missing
    /// metadata selectors and split legacy facets.
    #[tokio::test]
    async fn views_facet_startup_preflight_probe_detects_missing_and_split_facets() {
        if !in_isolated_child(
            "views_facet_startup_preflight_probe_detects_missing_and_split_facets",
            "LIT_TEST_VIEWS_FACET_PREFLIGHT_CHILD",
        ) {
            return;
        }

        use crate::accounts::{
            IDiamondLoupe, ViewsFacetProbe, all_expected_views_selectors,
            probe_views_facet_compatibility,
        };
        use alloy::sol_types::SolCall;

        let facets_sel = IDiamondLoupe::facetsCall::SELECTOR;
        let all_selectors = all_expected_views_selectors();
        assert_eq!(all_selectors.len(), 43);

        let facet_a = Address::repeat_byte(0xAA);
        let facet_b = Address::repeat_byte(0xBB);

        let rpc = SelectorTransport::new(&[facets_sel]);
        // 1. Legacy diamond missing all 6 new selectors -> Incompatible.
        rpc.push(
            facets_sel,
            IDiamondLoupe::facetsCall::abi_encode_returns(&vec![IDiamondLoupe::Facet {
                facetAddress: facet_a,
                functionSelectors: all_selectors[6..].to_vec(),
            }]),
        );
        // 2. Partial Add-6 diamond with split legacy vs meta facets -> Incompatible.
        rpc.push(
            facets_sel,
            IDiamondLoupe::facetsCall::abi_encode_returns(&vec![
                IDiamondLoupe::Facet {
                    facetAddress: facet_b,
                    functionSelectors: all_selectors[..6].to_vec(),
                },
                IDiamondLoupe::Facet {
                    facetAddress: facet_a,
                    functionSelectors: all_selectors[6..].to_vec(),
                },
            ]),
        );
        // 3. Atomic Replace 37 + Add 6 unified facet -> Compatible.
        rpc.push(
            facets_sel,
            IDiamondLoupe::facetsCall::abi_encode_returns(&vec![IDiamondLoupe::Facet {
                facetAddress: facet_b,
                functionSelectors: all_selectors,
            }]),
        );
        rpc.install();

        assert!(matches!(
            probe_views_facet_compatibility().await,
            ViewsFacetProbe::Incompatible(ref msg) if msg.contains("missing required ViewsFacet selectors")
        ));
        assert!(matches!(
            probe_views_facet_compatibility().await,
            ViewsFacetProbe::Incompatible(ref msg) if msg.contains("cut Replace 37 + Add 6")
        ));
        assert_eq!(
            probe_views_facet_compatibility().await,
            ViewsFacetProbe::Compatible
        );
    }

    #[tokio::test]
    async fn resolve_mined_tx_requeries_receipt_and_decodes_master_log() {
        // `receipt_to_mined_tx` extracts the authoritative master hash and log
        // block height directly from receipt logs, and `resolve_mined_tx`
        // re-queries `eth_getTransactionReceipt` (not a potentially-lagging
        // `eth_blockNumber`) only when `block_number` is `None`.
        use alloy::rpc::client::RpcClient;
        use alloy::rpc::json_rpc::{RequestPacket, ResponsePacket};
        use alloy::sol_types::SolEvent;
        use alloy::transports::{TransportError, TransportFut};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tonic::codegen::Service;

        let contract_address = Address::repeat_byte(0x73);
        let master = U256::from(0xABC123u64);
        let tx_hash = B256::repeat_byte(0x55);

        let log_with_event = alloy::rpc::types::Log {
            inner: alloy::primitives::Log {
                address: contract_address,
                data: AccountConfig::GroupRemoved {
                    apiKeyHash: master,
                    groupId: U256::from(9u64),
                }
                .encode_log_data(),
            },
            block_number: Some(777),
            ..Default::default()
        };

        let receipt_json = serde_json::json!({
            "transactionHash": format!("{tx_hash:#x}"),
            "transactionIndex": "0x0",
            "blockHash": format!("{:#x}", B256::repeat_byte(0x11)),
            "blockNumber": "0x309",
            "from": format!("{:#x}", Address::repeat_byte(0x01)),
            "to": format!("{contract_address:#x}"),
            "cumulativeGasUsed": "0x5208",
            "gasUsed": "0x5208",
            "effectiveGasPrice": "0x1",
            "contractAddress": null,
            "logs": [log_with_event],
            "logsBloom": format!("0x{}", "00".repeat(256)),
            "status": "0x1",
            "type": "0x2"
        });

        #[derive(Clone)]
        struct ReceiptOnlyTransport {
            calls: Arc<AtomicUsize>,
            receipt_json: serde_json::Value,
        }

        impl Service<RequestPacket> for ReceiptOnlyTransport {
            type Response = ResponsePacket;
            type Error = TransportError;
            type Future = TransportFut<'static>;

            fn poll_ready(
                &mut self,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }

            fn call(&mut self, request: RequestPacket) -> Self::Future {
                let json = serde_json::to_value(&request).unwrap();
                assert_eq!(json["method"], "eth_getTransactionReceipt");
                self.calls.fetch_add(1, Ordering::SeqCst);
                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": json["id"],
                    "result": self.receipt_json,
                });
                let packet: ResponsePacket = serde_json::from_value(resp).unwrap();
                Box::pin(async move { Ok(packet) })
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let client = ProviderBuilder::new()
            .connect_client(RpcClient::new(
                ReceiptOnlyTransport {
                    calls: calls.clone(),
                    receipt_json: receipt_json.clone(),
                },
                true,
            ))
            .erased();

        // Receipt with block_number already present: zero RPCs.
        let complete = MinedTx {
            tx_hash,
            block_number: Some(500),
            account_hash: Some(master),
        };
        assert_eq!(resolve_mined_tx(&client, complete).await, complete);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Receipt missing block_number: re-queries eth_getTransactionReceipt and
        // extracts BOTH block_number (777) and authoritative master hash from logs!
        let missing = MinedTx {
            tx_hash,
            block_number: None,
            account_hash: None,
        };
        let resolved = resolve_mined_tx(&client, missing).await;
        assert_eq!(resolved.block_number, Some(777));
        assert_eq!(resolved.account_hash, Some(master));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// End-to-end test driving the real
    /// `account_events::run_event_listener_with_interval` loop against a mock
    /// Alloy JSON-RPC transport:
    /// 1. Startup `eth_blockNumber` failure returns `Err` (supervisor retries
    ///    indefinitely rather than dying permanently).
    /// 2. Cold boot bumps global cache epoch, clearing grants warmed before the
    ///    listener came online.
    /// 3. After a restart with a large outage gap (watermark=100, head=4500),
    ///    the listener resumes from the persisted watermark (never skipping to
    ///    head), adaptively halves oversized `eth_getLogs` chunks on range-cap
    ///    errors, and delivers outage-period revocation logs.
    #[tokio::test]
    async fn account_event_listener_recovers_outage_and_chunks_ranges() {
        if !in_isolated_child(
            "account_event_listener_recovers_outage_and_chunks_ranges",
            "LIT_TEST_EVENT_LISTENER_RECOVERY_CHILD",
        ) {
            return;
        }

        use crate::account_events::{
            new_block_watermark, run_event_listener_with_interval,
            run_supervised_account_event_listener,
        };
        use crate::accounts::blockchain_cache::{
            self, CachedMeta, CachedPermission, GrantDeadline,
        };
        use crate::supervisor::TaskHealth;
        use alloy::primitives::U256;
        use alloy::rpc::client::RpcClient;
        use alloy::rpc::json_rpc::{RequestPacket, ResponsePacket};
        use alloy::sol_types::SolEvent;
        use alloy::transports::{TransportError, TransportFut};
        use std::collections::VecDeque;
        use std::sync::Arc;
        use tonic::codegen::Service;

        let contract_address = Address::repeat_byte(0x73);
        let master = U256::from(0x544001u64);
        let usage = U256::from(0x544002u64);
        let cid = U256::from(7u64);
        let wallet = Address::repeat_byte(0x11);

        let outage_log = alloy::rpc::types::Log {
            inner: alloy::primitives::Log {
                address: contract_address,
                data: AccountConfig::PkpRemovedFromGroup {
                    apiKeyHash: master,
                    groupId: U256::from(1u64),
                    pkpId: wallet,
                }
                .encode_log_data(),
            },
            block_number: Some(250),
            block_hash: Some(B256::repeat_byte(0xAA)),
            log_index: Some(0),
            ..Default::default()
        };

        #[derive(Clone)]
        struct ListenerMockTransport {
            block_numbers: Arc<Mutex<VecDeque<Result<u64, String>>>>,
            log_ranges: Arc<Mutex<Vec<(u64, u64)>>>,
            max_allowed_span: Arc<std::sync::atomic::AtomicU64>,
            outage_log: alloy::rpc::types::Log,
        }

        impl Service<RequestPacket> for ListenerMockTransport {
            type Response = ResponsePacket;
            type Error = TransportError;
            type Future = TransportFut<'static>;

            fn poll_ready(
                &mut self,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }

            fn call(&mut self, request: RequestPacket) -> Self::Future {
                let json = serde_json::to_value(&request).unwrap();
                let id = json["id"].clone();
                let method = json["method"].as_str().unwrap().to_string();
                let response_json = match method.as_str() {
                    "eth_blockNumber" => {
                        let mut q = self.block_numbers.lock().unwrap();
                        let next = if q.len() > 1 {
                            q.pop_front().unwrap()
                        } else {
                            q.front().cloned().unwrap_or(Ok(100))
                        };
                        match next {
                            Ok(n) => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": format!("0x{n:x}")
                            }),
                            Err(msg) => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32000, "message": msg }
                            }),
                        }
                    }
                    "eth_getBlockByNumber" => {
                        let num_str = json["params"][0].as_str().unwrap();
                        let num =
                            u64::from_str_radix(num_str.trim_start_matches("0x"), 16).unwrap();
                        let mut header: alloy::rpc::types::Header = Default::default();
                        header.inner.number = num;
                        header.hash = B256::from(U256::from(num + 1));
                        let block =
                            alloy::rpc::types::Block::<alloy::rpc::types::Transaction>::empty(
                                header,
                            );
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": block
                        })
                    }
                    "eth_getLogs" => {
                        let filter = &json["params"][0];
                        let parse_hex =
                            |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
                        let from = parse_hex(filter["fromBlock"].as_str().unwrap());
                        let to = parse_hex(filter["toBlock"].as_str().unwrap());
                        self.log_ranges.lock().unwrap().push((from, to));
                        let max_span = self
                            .max_allowed_span
                            .load(std::sync::atomic::Ordering::SeqCst);
                        if to.saturating_sub(from) + 1 > max_span {
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32005, "message": "query returned more than max block range" }
                            })
                        } else {
                            let mut matched = Vec::new();
                            let log_blk = self.outage_log.block_number.unwrap();
                            if log_blk >= from && log_blk <= to {
                                matched.push(self.outage_log.clone());
                            }
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": matched
                            })
                        }
                    }
                    other => panic!("unexpected RPC method: {other}"),
                };
                let packet: ResponsePacket = serde_json::from_value(response_json).unwrap();
                Box::pin(async move { Ok(packet) })
            }
        }

        let block_numbers = Arc::new(Mutex::new(VecDeque::from([
            // Phase 1: 5 repeated startup RPC failures across
            // supervised invocations must bump the global cache epoch!
            Err("startup rpc outage 1".to_string()),
            Err("startup rpc outage 2".to_string()),
            Err("startup rpc outage 3".to_string()),
            Err("startup rpc outage 4".to_string()),
            Err("startup rpc outage 5".to_string()),
            // Phase 2: cold start connects at block 100 -> bumps global epoch.
            Ok(100),
            Ok(100),
        ])));
        let log_ranges = Arc::new(Mutex::new(Vec::new()));
        let max_allowed_span = Arc::new(std::sync::atomic::AtomicU64::new(500));
        let transport = ListenerMockTransport {
            block_numbers: block_numbers.clone(),
            log_ranges: log_ranges.clone(),
            max_allowed_span: max_allowed_span.clone(),
            outage_log,
        };
        let client = ProviderBuilder::new()
            .connect_client(RpcClient::new(transport, true))
            .erased();
        assert!(GLOBAL_READ_ONLY_CLIENT.set(client).is_ok());
        GLOBAL_NODE_CONFIG
            .set(crate::config::NodeConfig {
                chain: Chain::Anvil,
                contract_address: contract_address.to_string(),
            })
            .unwrap();
        blockchain_cache::init();
        let cache = blockchain_cache::get().unwrap();
        let health = TaskHealth::new();
        let state = health.register("account_event_listener");
        let watermark = new_block_watermark();

        // Warm a grant BEFORE the listener starts (e.g. during startup outage).
        cache.record_master(usage, master);
        let pre_boot_key = cache.use_wallet_key(usage, cid, wallet);
        cache
            .use_wallet_cache()
            .insert(
                pre_boot_key,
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

        // Phase 1: 5 supervised startup failures bump global epoch
        // even before the first block cursor is established.
        let epoch_before_init_outage = cache.snapshot(usage).global_epoch;
        for _ in 0..5 {
            run_supervised_account_event_listener(watermark.clone(), state.clone()).await;
        }
        assert!(
            cache.snapshot(usage).global_epoch > epoch_before_init_outage,
            "5 supervised startup failures must bump global cache epoch"
        );

        // Phase 2: respawn succeeds at block 100, initializes watermark to 99,
        // and bumps global epoch so any pre-boot warm grant is invalidated.
        let handle = tokio::spawn(run_event_listener_with_interval(
            watermark.clone(),
            state.clone(),
            Duration::from_millis(5),
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while watermark.load_watermark() != 100 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        handle.abort();
        let _ = handle.await;
        assert_eq!(watermark.load_watermark(), 100);
        assert_eq!(
            cache
                .use_wallet_cache()
                .get(&cache.use_wallet_key(usage, cid, wallet))
                .await,
            None,
            "cold-boot global epoch bump must clear pre-listener warm grants"
        );

        // Phase 3: warm a fresh grant, then simulate a listener outage/respawn
        // where the chain advanced from block 100 to block 1200 (larger than
        // max_allowed_span=500) with a revocation at block 250.
        let post_boot_key = cache.use_wallet_key(usage, cid, wallet);
        cache
            .use_wallet_cache()
            .insert(
                post_boot_key,
                CachedPermission::with_meta(
                    true,
                    GrantDeadline::Never,
                    CachedMeta {
                        key_gen: post_boot_key.key_gen,
                        master_hash: master,
                        master_gen: cache.generation(master),
                        global_epoch: post_boot_key.global_epoch,
                    },
                ),
            )
            .await;

        {
            let mut q = block_numbers.lock().unwrap();
            q.clear();
            q.push_back(Ok(1200));
            q.push_back(Ok(1200));
        }

        let handle = tokio::spawn(run_event_listener_with_interval(
            watermark.clone(),
            state.clone(),
            Duration::from_millis(5),
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while watermark.load_watermark() < 1200 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        handle.abort();
        let _ = handle.await;

        assert_eq!(
            watermark.load_watermark(),
            1200,
            "adaptive chunk halving must catch up past provider range caps"
        );
        assert_eq!(
            cache
                .use_wallet_cache()
                .get(&cache.use_wallet_key(usage, cid, wallet))
                .await,
            None,
            "outage-period revocation at block 250 must invalidate warmed usage-key grant"
        );
        let ranges = log_ranges.lock().unwrap().clone();
        assert!(
            ranges
                .iter()
                .any(|&(f, t)| f <= 250 && t >= 250 && (t - f + 1) <= 500),
            "expected halved chunk covering block 250, got: {ranges:?}"
        );

        // Phase 4: strict 10-block provider cap drains a 200-block
        // backlog (1200 -> 1400) smoothly without oscillating forever!
        max_allowed_span.store(10, std::sync::atomic::Ordering::SeqCst);
        {
            let mut q = block_numbers.lock().unwrap();
            q.clear();
            q.push_back(Ok(1400));
        }
        let handle = tokio::spawn(run_event_listener_with_interval(
            watermark.clone(),
            state.clone(),
            Duration::from_millis(5),
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while watermark.load_watermark() < 1400 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        handle.abort();
        let _ = handle.await;
        assert_eq!(
            watermark.load_watermark(),
            1400,
            "strict 10-block cap must drain backlog without oscillating"
        );
    }

    /// Answer the dstack agent's `/GetKey` on a Unix socket so the real KMS
    /// client derives keys in-process. Each key is a fixed function of
    /// (path, purpose), as with the real KMS. No TEE or simulator is involved.
    fn serve_fake_dstack_get_key(socket: std::path::PathBuf) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let (mut request, mut chunk) = (Vec::new(), [0u8; 4096]);
                    let (body_start, body_len) = loop {
                        let n = stream.read(&mut chunk).await.unwrap();
                        assert!(n > 0, "GetKey connection closed before its headers");
                        request.extend_from_slice(&chunk[..n]);
                        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&request[..end]).to_lowercase();
                            let len = headers
                                .lines()
                                .find_map(|line| line.strip_prefix("content-length:"))
                                .map(|len| len.trim().parse::<usize>().unwrap())
                                .expect("GetKey request has a content-length");
                            break (end + 4, len);
                        }
                    };
                    while request.len() < body_start + body_len {
                        let n = stream.read(&mut chunk).await.unwrap();
                        assert!(n > 0, "GetKey connection closed before its body");
                        request.extend_from_slice(&chunk[..n]);
                    }
                    // hyper sends the absolute form: POST http://unix.socket/GetKey
                    let line = String::from_utf8_lossy(&request[..body_start]);
                    let line = line.lines().next().unwrap_or_default();
                    assert!(
                        line.starts_with("POST ") && line.contains("/GetKey "),
                        "unexpected dstack call: {line}"
                    );
                    let body: serde_json::Value =
                        serde_json::from_slice(&request[body_start..body_start + body_len])
                            .unwrap();
                    let key = alloy::primitives::keccak256(format!(
                        "fake-kms|{}|{}",
                        body["path"].as_str().unwrap(),
                        body["purpose"].as_str().unwrap()
                    ));
                    let json = serde_json::json!({
                        "key": alloy::primitives::hex::encode(key),
                        "signature_chain": [],
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{json}",
                        json.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
    }

    /// POST /new_account mints one wallet (listed as "Account Master Wallet")
    /// and base64-encodes its secret as the account's master API key. Lit
    /// Actions run only under usage keys, so a usage key that a group grants
    /// this wallet (by address or through the all-wallets entry) must not get
    /// its private key: that is the master key. That still holds after the
    /// account converts to ChainSecured, when the wallet is no longer the admin
    /// but is still the billing wallet. An ordinary wallet in the same grant
    /// stays exportable until the owner makes it the admin, and an unresolved
    /// lookup fails closed.
    ///
    /// `--features production` (CI runs `--all-features`) pins the KMS socket,
    /// so there no fake KMS is served and the wallets are fixed addresses. The
    /// refusals need no key, so they are checked in every build.
    #[tokio::test]
    async fn usage_key_cannot_export_the_master_key_wallet() {
        const NAME: &str = "usage_key_cannot_export_the_master_key_wallet";
        const CHILD_ENV: &str = "LIT_TEST_MASTER_KEY_WALLET_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            // Own process: the read-only client cannot be reset, and the KMS
            // client reads its socket path from the environment.
            let socket =
                std::env::temp_dir().join(format!("lit-fake-dstack-{}.sock", std::process::id()));
            let test = format!("accounts::signable_contract::tests::{NAME}");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test.as_str(), "--nocapture"])
                .env(CHILD_ENV, "1")
                .env("DSTACK_SOCKET", &socket)
                .output()
                .unwrap();
            let _ = std::fs::remove_file(&socket);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed; 0 failed"),
                "isolated {NAME} must run and pass: {stdout}\n{stderr}"
            );
            return;
        }

        use crate::accounts::blockchain_cache::{
            self, CachedMeta, CachedPermission, CachedValue, GrantDeadline,
        };
        use crate::actions::client::ClientBuilder;
        use crate::core::account_management::{create_new_wallet, encode_api_key_from_secret};
        use crate::utils::parse_with_hash::{api_key_hash, ipfs_cid_to_u256};
        use alloy::primitives::U256;
        use alloy::sol_types::SolCall;
        use lit_actions_grpc::proto::{
            ExecuteJsRequest, GetPrivateKeyRequest, GetPrivateKeyResponse, UnionRequest,
            UnionResponse,
        };

        // Mint as the API does: new_account takes the account wallet and the
        // master key from one secret; create_wallet mints an ordinary wallet.
        let mut minted = None;
        let ((master_wallet, master_path), (other_wallet, other_path)) =
            if cfg!(not(feature = "production")) {
                serve_fake_dstack_get_key(std::env::var("DSTACK_SOCKET").unwrap().into());
                let (_, master, master_secret, master_path) = create_new_wallet().await.unwrap();
                let (_, other, other_secret, other_path) = create_new_wallet().await.unwrap();
                minted = Some((
                    encode_api_key_from_secret(&master_secret).unwrap(),
                    other_secret,
                ));
                ((master, master_path), (other, other_path))
            } else {
                let wallet = |byte: u8| (Address::repeat_byte(byte), U256::from(byte));
                (wallet(0xa1), wallet(0xb2))
            };

        // On chain, an API-mode account's admin and billing wallet are both the
        // account wallet. convertToChainSecuredAccount makes the user's own
        // wallet the admin but keeps the account wallet as the billing wallet,
        // and its key is still the old master API key. Each phase fills the
        // protected-wallet cache in ONE atomic `getProtectedWalletsWithMeta` RPC;
        // subsequent exports reuse the pair.
        let master_hash = U256::from(0x439u64);
        let protected = AccountConfig::getProtectedWalletsWithMetaCall::SELECTOR;
        let encode_protected = |admin_wallet: Address, billing_wallet: Address, blk: u64| {
            AccountConfig::getProtectedWalletsWithMetaCall::abi_encode_returns(
                &AccountConfig::getProtectedWalletsWithMetaReturn {
                    adminWallet: admin_wallet,
                    billingWallet: billing_wallet,
                    masterAccountHash: master_hash,
                    blockNumber: U256::from(blk),
                },
            )
        };
        let rpc = SelectorTransport::new(&[protected]);
        let chain_secured_owner = Address::repeat_byte(0xc3);
        rpc.push(
            protected,
            encode_protected(master_wallet, master_wallet, 10),
        );
        rpc.push(
            protected,
            encode_protected(chain_secured_owner, master_wallet, 11),
        );
        // Then a ChainSecured owner makes one of the account's own PKPs the
        // admin. Its key carries the admin rights, so it is refused as well.
        rpc.push(protected, encode_protected(other_wallet, master_wallet, 12));
        rpc.install();

        // A usage key that a group grants both wallets, e.g. a wildcard
        // execution key plus a group with the dashboard's "All" wallets entry.
        let usage_api_key = "usage key granted every wallet";
        let cid = "QmYRKz97sdQ2DwG4w3uoTKSzycX2DDGQvuUQJuZN1UFdDR";
        let (usage, cid_hash) = (api_key_hash(usage_api_key), ipfs_cid_to_u256(cid).unwrap());
        let cache = blockchain_cache::get().unwrap();
        let seed_grants = async || {
            cache.record_master(usage, master_hash);
            let meta = CachedMeta {
                master_hash,
                key_gen: cache.generation(usage),
                master_gen: cache.generation(master_hash),
                global_epoch: cache.global_epoch(),
            };
            for (wallet, path) in [(master_wallet, master_path), (other_wallet, other_path)] {
                cache
                    .use_wallet_cache()
                    .insert(
                        cache.use_wallet_key(usage, cid_hash, wallet),
                        CachedPermission::with_meta(true, GrantDeadline::Never, meta),
                    )
                    .await;
                cache
                    .wallet_derivation_cache()
                    .insert(
                        cache.wallet_derivation_key(usage, wallet),
                        CachedValue::new(path, meta),
                    )
                    .await;
            }
        };
        let mut action = ClientBuilder::default()
            .api_key(usage_api_key)
            .ipfs_id(cid)
            .build()
            .unwrap();
        let get_private_key = |wallet: Address| {
            UnionResponse::GetPrivateKey(GetPrivateKeyRequest {
                pkp_id: wallet.to_string(),
            })
        };
        let released = |response: ExecuteJsRequest| match response.union {
            Some(UnionRequest::GetPrivateKey(GetPrivateKeyResponse { secret })) => secret,
            _ => panic!("expected a GetPrivateKey response"),
        };

        for (phase, block) in [
            ("API mode", 10u64),
            ("after conversion to ChainSecured", 11u64),
        ] {
            blockchain_cache::invalidate_for_account_hash_at_block(master_hash, Some(block));
            seed_grants().await;
            match action.handle_op(get_private_key(master_wallet), 0).await {
                Ok(response) => {
                    let secret = hex_to_bytes(released(response)).unwrap();
                    let master_api_key = minted.as_ref().map(|(key, _)| key.as_str());
                    panic!(
                        "{phase}: a usage key received the account wallet's private key; \
                         base64 of it equals the master API key: {}",
                        master_api_key == Some(base64_light::base64_encode_bytes(&secret).as_str())
                    );
                }
                Err(e) => assert!(
                    e.to_string().contains("Account Master Wallet"),
                    "{phase}: expected the account-wallet refusal, got: {e}"
                ),
            }

            match action.handle_op(get_private_key(other_wallet), 0).await {
                Ok(response) => {
                    if let Some((_, other_secret)) = &minted {
                        let other = hex_to_bytes(released(response)).unwrap();
                        assert!(other == *other_secret, "{phase}: exported the wrong key");
                    }
                }
                // Without a KMS the request must still get past the refusal.
                Err(e) => assert!(
                    minted.is_none() && !e.to_string().contains("Account Master Wallet"),
                    "{phase}: an ordinary wallet must stay exportable, got: {e}"
                ),
            }
        }

        blockchain_cache::invalidate_for_account_hash_at_block(master_hash, Some(12));
        seed_grants().await;
        let pkp_admin = action.handle_op(get_private_key(other_wallet), 0).await;
        assert!(
            pkp_admin.is_err_and(|e| e.to_string().contains("admin wallet or its billing wallet")),
            "a PKP made the account's admin must not be exportable"
        );

        blockchain_cache::invalidate_for_account_hash_at_block(master_hash, Some(13));
        seed_grants().await;
        let unresolved = action.handle_op(get_private_key(other_wallet), 0).await;
        assert!(
            unresolved.is_err_and(|e| e.to_string().contains("resolve the account's admin")),
            "an unresolved admin wallet must fail closed"
        );
    }

    #[test]
    fn nonce_cache_cold_reserve_misses_then_seeded_reserves_advance() {
        let cache = NonceCache::new();
        let signer = Address::repeat_byte(0x11);

        assert_eq!(cache.reserve(signer), None, "cold cache must miss");
        assert_eq!(cache.reserve_seeded(signer, 100), 100);
        assert_eq!(cache.reserve(signer), Some(101));
        assert_eq!(cache.reserve(signer), Some(102));
    }

    #[test]
    fn nonce_cache_concurrent_cold_starts_get_distinct_nonces() {
        let cache = NonceCache::new();
        let signer = Address::repeat_byte(0x11);

        // Two borrowers both miss the cold cache and fetch the same pending
        // nonce from the RPC. Seeding must hand out distinct values.
        assert_eq!(cache.reserve_seeded(signer, 100), 100);
        assert_eq!(cache.reserve_seeded(signer, 100), 101);
    }

    #[test]
    fn nonce_cache_seed_corrects_stale_low_entry() {
        let cache = NonceCache::new();
        let signer = Address::repeat_byte(0x11);

        cache.reserve_seeded(signer, 100); // counter now 101
        // The chain advanced past our counter (e.g. an external tx from the
        // same payer): a fresh fetch wins over the stale entry.
        assert_eq!(cache.reserve_seeded(signer, 105), 105);
        assert_eq!(cache.reserve(signer), Some(106));
    }

    #[test]
    fn nonce_cache_invalidate_forces_refetch_and_is_per_signer() {
        let cache = NonceCache::new();
        let signer = Address::repeat_byte(0x11);
        let other = Address::repeat_byte(0x22);

        cache.reserve_seeded(signer, 100);
        cache.reserve_seeded(other, 200);
        cache.invalidate(signer);

        assert_eq!(cache.reserve(signer), None, "invalidated signer must miss");
        assert_eq!(cache.reserve(other), Some(201), "other signers unaffected");
    }
}
