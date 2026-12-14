pub mod blockchain_cache;
pub mod chain_config;
pub mod contracts;
pub mod decode_revert;
use std::sync::Arc;

pub use contracts::account_config_contract::{AccountConfig, Metadata};
pub mod signable_contract;
pub mod signer_pool;
pub use anyhow::Result;

use crate::accounts::blockchain_cache::MetaRead;
use crate::accounts::contracts::account_config_contract::{
    KeyValueReturn, PkpData, UsageApiKeyReturn,
};
use crate::accounts::decode_revert::decode_contract_revert;
use crate::accounts::signable_contract::{
    RPC_STEP_TIMEOUT, get_read_only_account_config_contract, get_read_only_client,
    get_signable_account_config_contract, send_transaction, send_transaction_with_block,
};
use crate::accounts::signer_pool::SignerPool;
use crate::config::GLOBAL_NODE_CONFIG;
use crate::core::v1::models::request::{
    AddActionRequest, AddUsageApiKeyRequest, UpdateUsageApiKeyRequest,
};
use crate::utils::chain_info::Chain;
use crate::utils::parse_with_hash::ipfs_cid_to_u256;
use crate::utils::parse_with_hash::{api_key_hash, usage_api_key_to_hash};
#[cfg(test)]
use alloy::primitives::FixedBytes;
use alloy::primitives::{Address, U256};
use alloy::sol_types::SolCall;
use lit_core::utils::binary::hex_to_bytes;
use std::collections::HashMap;
use std::future::IntoFuture;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
use tracing::instrument;

alloy::sol! {
    #[sol(rpc)]
    interface IDiamondLoupe {
        struct Facet {
            address facetAddress;
            bytes4[] functionSelectors;
        }

        function facets() external view returns (Facet[] memory facets_);
    }
}

const VIEWS_FACET_STATE_UNKNOWN: u8 = 0;
const VIEWS_FACET_STATE_COMPATIBLE: u8 = 1;
const VIEWS_FACET_STATE_INCOMPATIBLE: u8 = 2;

/// Fast re-probe interval while compatibility has not yet been confirmed
/// (so a brief RPC blip at boot self-heals within seconds).
const VIEWS_FACET_UNKNOWN_REPROBE_INTERVAL: Duration = Duration::from_secs(5);

/// Re-probe interval when the AccountConfig diamond is definitively
/// incompatible (waiting for a diamondCut upgrade).
const VIEWS_FACET_INCOMPATIBLE_REPROBE_INTERVAL: Duration = Duration::from_secs(30);

/// Low-frequency drift check after compatibility is confirmed, catching an
/// unexpected diamond rollback without impacting request paths.
const VIEWS_FACET_COMPATIBLE_RECHECK_INTERVAL: Duration = Duration::from_secs(300);

/// Metric gauge tracking on-chain ViewsFacet compatibility (`1` confirmed
/// compatible, `0` unverified or incompatible).
const VIEWS_FACET_COMPATIBLE_GAUGE: &str = "views_facet.compatible";

/// Global wakeup channel allowing runtime `*WithMeta` selector-missing reverts
/// to trigger an immediate `ViewsFacet` re-probe (e.g. after a diamond rollback).
static VIEWS_FACET_REPROBE_NOTIFY: OnceLock<Arc<Notify>> = OnceLock::new();

fn views_facet_reprobe_notify() -> Arc<Notify> {
    VIEWS_FACET_REPROBE_NOTIFY
        .get_or_init(|| Arc::new(Notify::new()))
        .clone()
}

fn notify_if_missing_selector(err: &impl std::fmt::Display) {
    let msg = err.to_string();
    if msg.contains("Function does not exist") || msg.contains("Diamond: Function does not exist") {
        views_facet_reprobe_notify().notify_one();
    }
}

async fn bounded_view_call<T, E, Fut>(label: &str, fut: Fut) -> Result<T>
where
    E: std::fmt::Display + Into<anyhow::Error>,
    Fut: IntoFuture<Output = std::result::Result<T, E>>,
{
    match tokio::time::timeout(RPC_STEP_TIMEOUT, fut.into_future()).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => {
            notify_if_missing_selector(&e);
            Err(e.into())
        }
        Err(_) => anyhow::bail!("{label} timed out after {RPC_STEP_TIMEOUT:?}"),
    }
}

/// Lock-free readiness state for the on-chain AccountConfig `ViewsFacet`
/// metadata selectors and chain `block.number` compatibility.
///
/// Checked via `IDiamondLoupe.facets()` at startup and monitored in the
/// background. `/health` requires positive `Compatible` confirmation so an
/// unverified or incompatible deployment cannot pass readiness checks before
/// the atomic `ViewsFacet` upgrade lands.
#[derive(Clone, Debug)]
pub struct ViewsFacetReadiness {
    state: Arc<AtomicU8>,
}

impl ViewsFacetReadiness {
    pub fn new_unknown() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(VIEWS_FACET_STATE_UNKNOWN)),
        }
    }

    pub fn new_compatible() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(VIEWS_FACET_STATE_COMPATIBLE)),
        }
    }

    pub fn new_incompatible() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(VIEWS_FACET_STATE_INCOMPATIBLE)),
        }
    }

    pub fn set_compatible(&self) {
        self.state
            .store(VIEWS_FACET_STATE_COMPATIBLE, Ordering::Release);
    }

    pub fn set_incompatible(&self) {
        self.state
            .store(VIEWS_FACET_STATE_INCOMPATIBLE, Ordering::Release);
    }

    /// True ONLY once compatibility with the configured chain and all 43
    /// unified `ViewsFacet` selectors has been positively confirmed. Neither
    /// `Unknown` (unverified) nor `Incompatible` can approve deployment
    /// readiness.
    pub fn is_ready_for_health(&self) -> bool {
        self.is_confirmed_compatible()
    }

    pub fn is_confirmed_compatible(&self) -> bool {
        self.state.load(Ordering::Acquire) == VIEWS_FACET_STATE_COMPATIBLE
    }
}

/// Outcome of a one-shot on-chain `ViewsFacet` compatibility preflight.
#[derive(Debug, PartialEq, Eq)]
pub enum ViewsFacetProbe {
    /// Chain `block.number` semantics match RPC block heights and all 43
    /// `ViewsFacet` selectors are installed on a single unified facet.
    Compatible,
    /// Definitive mismatch (incompatible chain, missing selector, or split
    /// `ViewsFacet` upgrade).
    Incompatible(String),
    /// Transient RPC or configuration error during the probe.
    Unavailable(String),
}

/// True when EVM `block.number` on `chain` shares the same height space as RPC
/// `eth_blockNumber`, `receipt.block_number`, and `log.block_number`.
///
/// Arbitrum and Orbit chains (including Lit Chronicle Yellowstone) expose the
/// L1 parent-chain block number in Solidity's `block.number` while RPC block,
/// receipt, and log numbers report L2 heights — which would cause every
/// `*WithMeta` refill after an invalidation to fail watermark validation.
pub fn is_block_number_compatible_chain(chain: Chain) -> bool {
    !matches!(
        chain,
        Chain::ArbitrumOne | Chain::ArbitrumSepolia | Chain::Yellowstone
    )
}

/// The 6 metadata-bearing selectors added to `ViewsFacet` for atomic
/// master-keyed cache invalidation and block-watermark freshness.
const REQUIRED_META_VIEWS_SELECTORS: [(&str, [u8; 4]); 6] = [
    (
        "resolveToMaster",
        AccountConfig::resolveToMasterCall::SELECTOR,
    ),
    (
        "getProtectedWalletsWithMeta",
        AccountConfig::getProtectedWalletsWithMetaCall::SELECTOR,
    ),
    (
        "getWalletDerivationWithMeta",
        AccountConfig::getWalletDerivationWithMetaCall::SELECTOR,
    ),
    (
        "canExecuteActionWithMeta",
        AccountConfig::canExecuteActionWithMetaCall::SELECTOR,
    ),
    (
        "canUseWalletInActionWithMeta",
        AccountConfig::canUseWalletInActionWithMetaCall::SELECTOR,
    ),
    (
        "canExecuteActionAndUseWalletWithMeta",
        AccountConfig::canExecuteActionAndUseWalletWithMetaCall::SELECTOR,
    ),
];

/// Complete set of 37 legacy `ViewsFacet` selectors from generated bindings
/// (mirroring `DiamondDeploy.viewsSelectors()[0..37]`). Every legacy selector
/// must live on the exact same facet address as the 6 `*WithMeta` selectors so
/// a partial cut can never split authorization semantics across two facets.
const LEGACY_VIEWS_SELECTORS: [(&str, [u8; 4]); 37] = [
    (
        "adminApiPayerAccount",
        AccountConfig::adminApiPayerAccountCall::SELECTOR,
    ),
    ("api_payers", AccountConfig::api_payersCall::SELECTOR),
    (
        "pricingOperator",
        AccountConfig::pricingOperatorCall::SELECTOR,
    ),
    (
        "configOperator",
        AccountConfig::configOperatorCall::SELECTOR,
    ),
    ("pkpCount", AccountConfig::pkpCountCall::SELECTOR),
    ("accountCount", AccountConfig::accountCountCall::SELECTOR),
    (
        "indexToAccountHashAt",
        AccountConfig::indexToAccountHashAtCall::SELECTOR,
    ),
    ("allPkpIdsAt", AccountConfig::allPkpIdsAtCall::SELECTOR),
    ("pricingAt", AccountConfig::pricingAtCall::SELECTOR),
    ("apiPayerCount", AccountConfig::apiPayerCountCall::SELECTOR),
    (
        "requestedApiPayerCount",
        AccountConfig::requestedApiPayerCountCall::SELECTOR,
    ),
    (
        "rebalanceAmount",
        AccountConfig::rebalanceAmountCall::SELECTOR,
    ),
    (
        "nodeConfigurationKeys",
        AccountConfig::nodeConfigurationKeysCall::SELECTOR,
    ),
    (
        "nodeConfigurationValue",
        AccountConfig::nodeConfigurationValueCall::SELECTOR,
    ),
    (
        "nodeConfigurationValues",
        AccountConfig::nodeConfigurationValuesCall::SELECTOR,
    ),
    (
        "accountExistsAndIsMutable",
        AccountConfig::accountExistsAndIsMutableCall::SELECTOR,
    ),
    (
        "getAccountWalletAddress",
        AccountConfig::getAccountWalletAddressCall::SELECTOR,
    ),
    (
        "getBillingWalletAddress",
        AccountConfig::getBillingWalletAddressCall::SELECTOR,
    ),
    (
        "getWalletDerivation",
        AccountConfig::getWalletDerivationCall::SELECTOR,
    ),
    ("listApiKeys", AccountConfig::listApiKeysCall::SELECTOR),
    ("listGroups", AccountConfig::listGroupsCall::SELECTOR),
    (
        "listGroupContents",
        AccountConfig::listGroupContentsCall::SELECTOR,
    ),
    ("listPkps", AccountConfig::listPkpsCall::SELECTOR),
    (
        "listWalletsInGroup",
        AccountConfig::listWalletsInGroupCall::SELECTOR,
    ),
    ("listActions", AccountConfig::listActionsCall::SELECTOR),
    (
        "listActionsInGroup",
        AccountConfig::listActionsInGroupCall::SELECTOR,
    ),
    (
        "canExecuteAction",
        AccountConfig::canExecuteActionCall::SELECTOR,
    ),
    (
        "canUseWalletInAction",
        AccountConfig::canUseWalletInActionCall::SELECTOR,
    ),
    (
        "apiKeyCanExecuteForAnyGroup",
        AccountConfig::apiKeyCanExecuteForAnyGroupCall::SELECTOR,
    ),
    (
        "groupIdsForAction",
        AccountConfig::groupIdsForActionCall::SELECTOR,
    ),
    (
        "groupIdsForActionAndWallet",
        AccountConfig::groupIdsForActionAndWalletCall::SELECTOR,
    ),
    (
        "canExecuteActionFast",
        AccountConfig::canExecuteActionFastCall::SELECTOR,
    ),
    (
        "canUseWalletInActionFast",
        AccountConfig::canUseWalletInActionFastCall::SELECTOR,
    ),
    (
        "canExecuteActionAndUseWallet",
        AccountConfig::canExecuteActionAndUseWalletCall::SELECTOR,
    ),
    (
        "getPkpOwnerMaster",
        AccountConfig::getPkpOwnerMasterCall::SELECTOR,
    ),
    (
        "getPathOwnerMaster",
        AccountConfig::getPathOwnerMasterCall::SELECTOR,
    ),
    (
        "isAccountManaged",
        AccountConfig::isAccountManagedCall::SELECTOR,
    ),
];

/// Complete 43-selector `ViewsFacet` list (6 new metadata + 37 legacy) for tests.
#[cfg(test)]
pub(crate) fn all_expected_views_selectors() -> Vec<FixedBytes<4>> {
    REQUIRED_META_VIEWS_SELECTORS
        .iter()
        .chain(LEGACY_VIEWS_SELECTORS.iter())
        .map(|(_, sel)| FixedBytes::from(*sel))
        .collect()
}

/// Pure selector validation over the facets returned by `IDiamondLoupe.facets()`.
///
/// Enforces:
/// 1. All 6 metadata selectors required by `lit-api-server` are installed.
/// 2. All 37 legacy `ViewsFacet` selectors are installed on the **exact same
///    facet address** so a partial diamond cut can never split semantics
///    between `*WithMeta` and legacy views.
pub(crate) fn validate_views_facet_selectors(
    facets: &[IDiamondLoupe::Facet],
) -> std::result::Result<(), String> {
    let mut selector_to_facet: HashMap<[u8; 4], Address> = HashMap::new();
    for facet in facets {
        if facet.facetAddress == Address::ZERO {
            continue;
        }
        for sel in &facet.functionSelectors {
            selector_to_facet.insert(sel.0, facet.facetAddress);
        }
    }

    let mut missing = Vec::new();
    let mut meta_facet: Option<Address> = None;
    for (name, sel) in REQUIRED_META_VIEWS_SELECTORS {
        match selector_to_facet.get(&sel).copied() {
            None => missing.push(name),
            Some(addr) => match meta_facet {
                None => meta_facet = Some(addr),
                Some(prev) if prev != addr => {
                    return Err(format!(
                        "metadata view selector `{name}` is on facet {addr:#x}, expected {prev:#x}; \
                         cut Replace 37 + Add 6 onto a single ViewsFacet atomically"
                    ));
                }
                Some(_) => {}
            },
        }
    }

    if !missing.is_empty() {
        return Err(format!(
            "AccountConfig diamond is missing required ViewsFacet selectors: {}",
            missing.join(", ")
        ));
    }

    let Some(expected_facet) = meta_facet else {
        return Err("AccountConfig diamond returned no ViewsFacet selectors".to_string());
    };

    for (name, sel) in LEGACY_VIEWS_SELECTORS {
        match selector_to_facet.get(&sel).copied() {
            Some(addr) if addr != expected_facet => {
                return Err(format!(
                    "legacy view selector `{name}` is on facet {addr:#x} while `*WithMeta` selectors \
                     are on {expected_facet:#x}; cut Replace 37 + Add 6 onto a single ViewsFacet atomically"
                ));
            }
            None => {
                return Err(format!(
                    "AccountConfig diamond is missing legacy ViewsFacet selector `{name}`"
                ));
            }
            Some(_) => {}
        }
    }

    Ok(())
}

/// Probe the configured chain and AccountConfig diamond for compatibility with
/// the atomic `*WithMeta` views and block-watermark validation.
pub async fn probe_views_facet_compatibility() -> ViewsFacetProbe {
    let Some(node_config) = GLOBAL_NODE_CONFIG.get() else {
        return ViewsFacetProbe::Unavailable("Node configuration not found".to_string());
    };
    if !is_block_number_compatible_chain(node_config.chain) {
        return ViewsFacetProbe::Incompatible(format!(
            "chain {:?} exposes L1 parent block.number inside EVM views, which is incompatible with \
             L2 block-watermark validation",
            node_config.chain
        ));
    }

    let client = match get_read_only_client() {
        Ok(c) => c,
        Err(e) => return ViewsFacetProbe::Unavailable(format!("{e}")),
    };
    let address_bytes = match hex_to_bytes(&node_config.contract_address) {
        Ok(b) if b.len() == 20 => b,
        Ok(b) => {
            return ViewsFacetProbe::Unavailable(format!(
                "invalid contract_address length: {} bytes",
                b.len()
            ));
        }
        Err(e) => return ViewsFacetProbe::Unavailable(format!("invalid contract_address: {e}")),
    };
    let address = Address::from_slice(&address_bytes);
    let loupe = IDiamondLoupe::new(address, client);

    match tokio::time::timeout(RPC_STEP_TIMEOUT, loupe.facets().call()).await {
        Ok(Ok(facets)) => match validate_views_facet_selectors(&facets) {
            Ok(()) => ViewsFacetProbe::Compatible,
            Err(reason) => ViewsFacetProbe::Incompatible(reason),
        },
        Ok(Err(e)) => {
            ViewsFacetProbe::Unavailable(format!("IDiamondLoupe.facets() call failed: {e}"))
        }
        Err(_) => ViewsFacetProbe::Unavailable(format!(
            "IDiamondLoupe.facets() timed out after {RPC_STEP_TIMEOUT:?}"
        )),
    }
}

/// Run the startup `ViewsFacet` preflight and spawn a lightweight background
/// monitor:
/// - Retries every 5s while `Unknown` (brief boot RPC outage) and every 30s
///   while `Incompatible` (waiting for diamondCut).
/// - Re-verifies every 5 minutes once `Compatible`, or immediately if any
///   runtime `*WithMeta` call reverts with `Function does not exist`, so a
///   subsequent diamond rollback flips `/health` to 503.
/// - Transient `Unavailable` RPC errors after compatibility is already
///   confirmed preserve `Compatible` so RPC blips do not flap `/health`.
pub async fn init_views_facet_readiness() -> ViewsFacetReadiness {
    let readiness = ViewsFacetReadiness::new_unknown();
    match probe_views_facet_compatibility().await {
        ViewsFacetProbe::Compatible => {
            readiness.set_compatible();
            metrics::gauge!(VIEWS_FACET_COMPATIBLE_GAUGE).set(1.0);
            tracing::info!(
                "views_facet: verified all 43 unified ViewsFacet selectors (including 6 metadata views)"
            );
        }
        ViewsFacetProbe::Incompatible(reason) => {
            readiness.set_incompatible();
            metrics::gauge!(VIEWS_FACET_COMPATIBLE_GAUGE).set(0.0);
            tracing::error!(
                "views_facet: INCOMPATIBLE AccountConfig diamond — /health will return 503 until \
                 ViewsFacet is upgraded: {reason}"
            );
        }
        ViewsFacetProbe::Unavailable(reason) => {
            metrics::gauge!(VIEWS_FACET_COMPATIBLE_GAUGE).set(0.0);
            tracing::warn!(
                "views_facet: startup compatibility probe unavailable ({reason}); \
                 /health will return 503 until confirmed compatible (retrying every {}s)",
                VIEWS_FACET_UNKNOWN_REPROBE_INTERVAL.as_secs()
            );
        }
    }

    let bg = readiness.clone();
    let notify = views_facet_reprobe_notify();
    tokio::spawn(async move {
        loop {
            let sleep_dur = match bg.state.load(Ordering::Acquire) {
                VIEWS_FACET_STATE_COMPATIBLE => VIEWS_FACET_COMPATIBLE_RECHECK_INTERVAL,
                VIEWS_FACET_STATE_INCOMPATIBLE => VIEWS_FACET_INCOMPATIBLE_REPROBE_INTERVAL,
                _ => VIEWS_FACET_UNKNOWN_REPROBE_INTERVAL,
            };
            tokio::select! {
                _ = tokio::time::sleep(sleep_dur) => {}
                _ = notify.notified() => {}
            }
            match probe_views_facet_compatibility().await {
                ViewsFacetProbe::Compatible => {
                    let was_compatible = bg.is_confirmed_compatible();
                    bg.set_compatible();
                    metrics::gauge!(VIEWS_FACET_COMPATIBLE_GAUGE).set(1.0);
                    if !was_compatible {
                        tracing::info!(
                            "views_facet: AccountConfig diamond is now compatible; readiness restored"
                        );
                    }
                }
                ViewsFacetProbe::Incompatible(reason) => {
                    bg.set_incompatible();
                    metrics::gauge!(VIEWS_FACET_COMPATIBLE_GAUGE).set(0.0);
                    tracing::error!(
                        "views_facet: AccountConfig diamond is incompatible — /health returns 503: {reason}"
                    );
                }
                ViewsFacetProbe::Unavailable(reason) => {
                    tracing::debug!("views_facet: background probe unavailable: {reason}");
                }
            }
        }
    });

    readiness
}

/// Create a new account. `initial_balance` is stored on the account's apiKey (AccountConfig.accountApiKey.balance).
#[instrument(name = "accounts::new_account", level = "debug", skip_all, err)]
pub async fn new_account(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    account_name: &str,
    account_description: &str,
    creator_wallet_address: Address,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let api_key_hash = api_key_hash(api_key);

    let function_call = contract.newAccount(
        api_key_hash,
        true,
        account_name.to_string(),
        account_description.to_string(),
        creator_wallet_address,
    );
    send_transaction(function_call, signer_pool, signer_lease, client).await
}

/// Reassign a managed account's admin wallet to a user-controlled address and flip it
/// to ChainSecured (unmanaged). One-way: the contract reverts if the account is already
/// unmanaged. Caller must be an api_payer.
#[instrument(
    name = "accounts::convert_to_chain_secured_account",
    level = "debug",
    skip_all,
    err
)]
pub async fn convert_to_chain_secured_account(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    new_admin_wallet_address: Address,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let api_key_hash = api_key_hash(api_key);
    let function_call =
        contract.convertToChainSecuredAccount(api_key_hash, new_admin_wallet_address);
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_account_with_receipt(
        api_key,
        tx.block_number,
        tx.account_hash,
    )
    .await;
    Ok(true)
}

/// Check whether an account exists and is mutable. Uses an api_payer address as the
/// simulated caller (msg.sender) because accountExistsAndIsMutable requires the
/// caller to be an api_payer (for managed accounts) or the creator.
#[instrument(name = "accounts::account_exists", level = "debug", skip_all, err)]
pub async fn account_exists(api_key: &str) -> Result<bool> {
    let contract = get_read_only_account_config_contract().await?;
    let account_api_key_hash = api_key_hash(api_key);
    let api_payers = get_api_payers().await?;
    let from = api_payers.first().copied().ok_or_else(|| {
        anyhow::anyhow!("No api_payers configured; cannot simulate account_exists")
    })?;
    let exists = contract
        .accountExistsAndIsMutable(account_api_key_hash)
        .from(from)
        .call()
        .await?;
    Ok(exists)
}

/// Poll until a freshly-created account becomes visible to the read RPC, absorbing
/// read-after-write lag across load-balanced RPC backends.
///
/// `newAccount` may be mined and its receipt observed on one backend while a
/// subsequent `eth_call` (e.g. the pre-send simulation for `registerWalletDerivation`)
/// lands on a backend that has not yet imported that block. On the lagging backend
/// `allApiKeyHashesToMaster[hash]` is still zero, so `accountExistsAndIsMutable`
/// returns false and the access check reverts with `NoAccountAccess`. Blocking on
/// this read until it returns true closes most of that window before the next write.
///
/// Best-effort and bounded: returns `true` once visible, `false` if it never became
/// visible within the bound. Transient read errors are treated as "not yet visible"
/// and retried rather than propagated.
#[instrument(name = "accounts::wait_for_account_visible", level = "debug", skip_all)]
pub async fn wait_for_account_visible(api_key: &str) -> bool {
    const MAX_ATTEMPTS: u32 = 8;
    const BASE_DELAY: std::time::Duration = std::time::Duration::from_millis(250);
    const MAX_DELAY: std::time::Duration = std::time::Duration::from_millis(2000);

    // Resolve the read-only contract and the simulated caller once. `api_payers` is
    // stable deploy config, not per-account state, so re-fetching it on every poll
    // iteration would only double the RPC reads on the hot path this is stabilizing.
    let account_api_key_hash = api_key_hash(api_key);
    let contract = match get_read_only_account_config_contract().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("wait_for_account_visible: read-only contract unavailable: {e:#}");
            return false;
        }
    };
    let from = match get_api_payers().await.ok().and_then(|p| p.first().copied()) {
        Some(from) => from,
        None => {
            tracing::warn!("wait_for_account_visible: no api_payers configured; cannot poll");
            return false;
        }
    };

    for attempt in 1..=MAX_ATTEMPTS {
        match contract
            .accountExistsAndIsMutable(account_api_key_hash)
            .from(from)
            .call()
            .await
        {
            Ok(true) => return true,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(
                    attempt,
                    "wait_for_account_visible: account visibility read failed: {e:#}"
                );
            }
        }
        if attempt < MAX_ATTEMPTS {
            let delay = std::cmp::min(BASE_DELAY * attempt, MAX_DELAY);
            tokio::time::sleep(delay).await;
        }
    }
    false
}

/// Poll until a freshly-set usage API key resolves to its billing wallet on the
/// read RPC, absorbing read-after-write lag across load-balanced RPC backends.
///
/// `setUsageApiKey` may be mined and its receipt observed on one backend while a
/// subsequent `eth_call` — the billing guard's `getBillingWalletAddress` on the
/// very next request (e.g. `POST /lit_action` authenticated with the new usage
/// key) — lands on a backend that has not yet imported that block. On the lagging
/// backend the `allApiKeyHashesToMaster` mapping is still zero, so the key
/// "does not resolve to any account" and the guard answers 401. This mirrors the
/// `wait_for_account_visible` window closed for `new_account` in #646, but on the
/// billing-resolution read the usage-key path actually uses.
///
/// Best-effort and bounded: returns `true` once the key resolves to a non-zero
/// wallet, `false` if it never became visible within the bound. Transient read
/// errors and the not-yet-visible zero-address are both treated as "keep polling".
///
/// Polls with the raw usage key so the on-chain hash matches exactly what the
/// billing guard computes via `get_billing_wallet_address` (`usage_api_key_to_hash`).
#[instrument(
    name = "accounts::wait_for_usage_key_visible",
    level = "debug",
    skip_all
)]
pub async fn wait_for_usage_key_visible(usage_api_key: &str) -> bool {
    const MAX_ATTEMPTS: u32 = 8;
    const BASE_DELAY: std::time::Duration = std::time::Duration::from_millis(250);
    const MAX_DELAY: std::time::Duration = std::time::Duration::from_millis(2000);

    // Resolve the read-only contract once; the key hash is stable across the poll.
    let usage_api_key_hash = usage_api_key_to_hash(usage_api_key);
    let contract = match get_read_only_account_config_contract().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("wait_for_usage_key_visible: read-only contract unavailable: {e:#}");
            return false;
        }
    };

    for attempt in 1..=MAX_ATTEMPTS {
        match contract
            .getBillingWalletAddress(usage_api_key_hash)
            .call()
            .await
        {
            Ok(wallet) if wallet != Address::ZERO => return true,
            Ok(_) => {}
            Err(e) => {
                // Expected transient: the read RPC reverts (e.g. AccountDoesNotExist)
                // until the just-mined setUsageApiKey block propagates. Log per-attempt
                // at debug; add_usage_api_key emits a single warn if it never resolves.
                tracing::debug!(
                    attempt,
                    "wait_for_usage_key_visible: billing wallet read failed: {e:#}"
                );
            }
        }
        if attempt < MAX_ATTEMPTS {
            let delay = std::cmp::min(BASE_DELAY * attempt, MAX_DELAY);
            tokio::time::sleep(delay).await;
        }
    }
    false
}

/// Poll until a freshly-created group becomes visible to the read RPC, absorbing
/// read-after-write lag across load-balanced RPC backends.
///
/// `addGroup` may be mined and its receipt observed on one backend while a
/// subsequent `eth_call` — the pre-send simulation for a follow-up `updateGroup`
/// (or `addActionToGroup`/`addPkpToGroup`) — lands on a backend that has not yet
/// imported that block. On the lagging backend the group storage is still empty,
/// so the write reverts `GroupDoesNotExist` (surfaced as a 500). Blocking on the
/// per-group `listGroupContents` read until it returns the group closes most of
/// that window — the group analog of `wait_for_account_visible` (#646).
///
/// Best-effort and bounded: returns `true` once `listGroupContents` reports the
/// matching `group_id`, `false` if it never became visible within the bound. A
/// not-yet-visible group (revert, or a returned id that doesn't match) is treated
/// as "keep polling".
#[instrument(name = "accounts::wait_for_group_visible", level = "debug", skip_all)]
pub async fn wait_for_group_visible(api_key: &str, group_id: U256) -> bool {
    const MAX_ATTEMPTS: u32 = 8;
    const BASE_DELAY: std::time::Duration = std::time::Duration::from_millis(250);
    const MAX_DELAY: std::time::Duration = std::time::Duration::from_millis(2000);

    // Resolve the read-only contract once; the account hash is stable across the poll.
    let account_api_key_hash = api_key_hash(api_key);
    let contract = match get_read_only_account_config_contract().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("wait_for_group_visible: read-only contract unavailable: {e:#}");
            return false;
        }
    };

    for attempt in 1..=MAX_ATTEMPTS {
        match contract
            .listGroupContents(account_api_key_hash, group_id)
            .call()
            .await
        {
            Ok(group) if group.metadata.id == group_id => return true,
            Ok(_) => {}
            Err(e) => {
                // Expected transient: the read RPC reverts GroupDoesNotExist until the
                // just-mined addGroup block propagates. Log per-attempt at debug;
                // add_group emits a single warn if the group never resolves.
                tracing::debug!(
                    attempt,
                    "wait_for_group_visible: group contents read failed: {e:#}"
                );
            }
        }
        if attempt < MAX_ATTEMPTS {
            let delay = std::cmp::min(BASE_DELAY * attempt, MAX_DELAY);
            tokio::time::sleep(delay).await;
        }
    }
    false
}

/// Add a group to an account with name, description, permitted action CID hashes, wallet hashes, and permission flags.
/// `permitted_actions` and `wallets` are keccak256 hashes (U256). Use `keccak256(action_ipfs_cid)` and `keccak256(pkp_public_key)` to produce them.
/// `all_wallets_permitted` and `all_actions_permitted` match AccountConfig.sol Group fields.
#[allow(clippy::too_many_arguments)]
#[instrument(name = "accounts::add_group", level = "debug", skip_all, err)]
pub async fn add_group(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    name: &str,
    description: &str,
    cid_hashes: Vec<U256>,
    pkp_ids: Vec<Address>,
) -> Result<U256> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let cid_hashes_eth: Vec<_> = cid_hashes.into_iter().collect();
    let pkp_ids_eth: Vec<_> = pkp_ids.into_iter().collect();

    // Simulate the call first to obtain the returned group ID.
    let sim_call = contract.addGroup(
        account_api_key_hash,
        name.to_string(),
        description.to_string(),
        cid_hashes_eth.clone(),
        pkp_ids_eth.clone(),
    );
    let group_id = match sim_call.call().await {
        Ok(id) => id,
        Err(e) => {
            let decoded = decode_contract_revert(&e);
            // Release the signer back to the pool before propagating.
            signer_pool.release(&signer_lease).await?;
            return Err(anyhow::anyhow!("Simulation failed: {decoded}"));
        }
    };

    let function_call = contract.addGroup(
        account_api_key_hash,
        name.to_string(),
        description.to_string(),
        cid_hashes_eth,
        pkp_ids_eth,
    );
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_account_with_receipt(
        api_key,
        tx.block_number,
        tx.account_hash,
    )
    .await;
    // Block until the new group resolves on the read RPC before returning, so a
    // client that immediately mutates it (e.g. update_group / add_action_to_group)
    // does not race read-after-write lag into a spurious GroupDoesNotExist revert
    // — the group analog of new_account's wait_for_account_visible (#646).
    if !wait_for_group_visible(api_key, group_id).await {
        tracing::warn!(
            group_id = %group_id,
            "add_group: group not yet visible to the read RPC after addGroup was mined; \
             an immediate follow-up mutation may briefly revert GroupDoesNotExist until it \
             propagates"
        );
    }
    Ok(group_id)
}

/// Create a new action entry with name, description, and IPFS CID hash in the account's actionMetadata mapping.
#[instrument(name = "accounts::add_action", level = "debug", skip_all, err)]
pub async fn add_action(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    action_hash: U256,
    req: AddActionRequest,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let function_call =
        contract.addAction(account_api_key_hash, req.name, req.description, action_hash);
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_account_with_receipt(
        api_key,
        tx.block_number,
        tx.account_hash,
    )
    .await;
    Ok(true)
}

/// Remove an action from the account by its hash (AccountConfig.removeAction).
pub async fn remove_action(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    action_hash: U256,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let function_call = contract.removeAction(account_api_key_hash, action_hash);
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_account_with_receipt(
        api_key,
        tx.block_number,
        tx.account_hash,
    )
    .await;
    Ok(true)
}

/// Add an action to a group by its IPFS CID. Metadata must be set separately via add_action / update_action_metadata.
pub async fn add_action_to_group(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    group_id: U256,
    action_ipfs_cid: &str,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let action_hash = ipfs_cid_to_u256(action_ipfs_cid)
        .map_err(|e| anyhow::anyhow!("Unable to parse action IPFS CID: {}", e))?;
    let function_call = contract.addActionToGroup(account_api_key_hash, group_id, action_hash);
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_account_with_receipt(
        api_key,
        tx.block_number,
        tx.account_hash,
    )
    .await;
    Ok(true)
}

/// Add a PKP to a group by its address (AccountConfig.addPkpToGroup).
pub async fn add_pkp_to_group(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    group_id: U256,
    pkp_id: Address,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let function_call = contract.addPkpToGroup(account_api_key_hash, group_id, pkp_id);
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_account_with_receipt(
        api_key,
        tx.block_number,
        tx.account_hash,
    )
    .await;
    Ok(true)
}

/// Update group metadata (AccountConfig.updateGroup).
pub async fn update_group(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    group_id: U256,
    name: &str,
    description: &str,
    cid_hashes: Vec<U256>,
    pkp_ids: Vec<Address>,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let function_call = contract.updateGroup(
        account_api_key_hash,
        group_id,
        name.to_string(),
        description.to_string(),
        cid_hashes.into_iter().collect(),
        pkp_ids.into_iter().collect(),
    );
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_account_with_receipt(
        api_key,
        tx.block_number,
        tx.account_hash,
    )
    .await;
    Ok(true)
}

/// Remove an action from a group by action hash (AccountConfig.removeActionFromGroup). `action_hash` is keccak256 of the action (e.g. IPFS CID).
pub async fn remove_action_from_group(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    group_id: U256,
    action_hash: U256,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let function_call = contract.removeActionFromGroup(account_api_key_hash, group_id, action_hash);
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_account_with_receipt(
        api_key,
        tx.block_number,
        tx.account_hash,
    )
    .await;
    Ok(true)
}

/// Remove an action from a group by IPFS CID string (hashed with keccak256). Convenience wrapper for remove_action_from_group.
pub async fn remove_action_from_group_by_cid(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    group_id: U256,
    action_ipfs_cid: &str,
) -> Result<bool> {
    let action_hash = ipfs_cid_to_u256(action_ipfs_cid)
        .map_err(|e| anyhow::anyhow!("Unable to parse action IPFS CID: {}", e))?;
    remove_action_from_group(signer_pool, api_key, group_id, action_hash).await
}

/// Update action metadata (name, description) for an action in a group (AccountConfig.updateActionMetadata). `action_hash` is keccak256 of the action.
pub async fn update_action_metadata(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    action_hash: U256,
    group_id: U256,
    name: &str,
    description: &str,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let function_call = contract.updateActionMetadata(
        account_api_key_hash,
        action_hash,
        group_id,
        name.to_string(),
        description.to_string(),
    );
    send_transaction(function_call, signer_pool, signer_lease, client).await
}

/// Update usage API key metadata (name, description) (AccountConfig.updateUsageApiKeyMetadata).
pub async fn update_usage_api_key_metadata(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    usage_api_key: &str,
    name: &str,
    description: &str,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let usage_api_key_hash = usage_api_key_to_hash(usage_api_key);
    let function_call = contract.updateUsageApiKeyMetadata(
        account_api_key_hash,
        usage_api_key_hash,
        name.to_string(),
        description.to_string(),
    );
    send_transaction(function_call, signer_pool, signer_lease, client).await
}

/// Remove a PKP from a group by its address (AccountConfig.removePkpFromGroup).
pub async fn remove_pkp_from_group(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    group_id: U256,
    pkp_id: Address,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let function_call = contract.removePkpFromGroup(account_api_key_hash, group_id, pkp_id);
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_account_with_receipt(
        api_key,
        tx.block_number,
        tx.account_hash,
    )
    .await;
    Ok(true)
}

/// Add a usage API key to an account (usageApiKey in AccountConfig.sol).
pub async fn add_usage_api_key(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    usage_api_key: &str,
    expiration: U256,
    balance: U256,
    req: AddUsageApiKeyRequest,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let usage_api_key_hash = api_key_hash(usage_api_key);
    tracing::info!(
        "Adding usage API key to account: account_api_key_hash={:#x}, usage_api_key_hash={:#x}, expiration: {}, balance: {}",
        account_api_key_hash,
        usage_api_key_hash,
        expiration,
        balance
    );

    let function_call = contract.setUsageApiKey(
        account_api_key_hash,
        usage_api_key_hash,
        expiration,
        balance,
        req.name.to_string(),
        req.description.to_string(),
        req.can_create_groups,
        req.can_delete_groups,
        req.can_create_pkps,
        req.manage_ipfs_ids_in_groups
            .into_iter()
            .map(U256::from)
            .collect(),
        req.add_pkp_to_groups.into_iter().map(U256::from).collect(),
        req.remove_pkp_from_groups
            .into_iter()
            .map(U256::from)
            .collect(),
        req.execute_in_groups.into_iter().map(U256::from).collect(),
    );
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_usage_key_at_block(usage_api_key, tx.block_number);
    // Block until the new usage key resolves on the read RPC before returning, so a
    // client that immediately authenticates with it (e.g. POST /lit_action) does not
    // race read-after-write lag into a spurious 401 "does not resolve to any account"
    // — the usage-key analog of new_account's wait_for_account_visible (#646).
    if !wait_for_usage_key_visible(usage_api_key).await {
        tracing::warn!(
            "add_usage_api_key: usage key not yet visible to the read RPC after setUsageApiKey \
             was mined; an immediate authenticated call may briefly 401 until it propagates"
        );
    }
    Ok(true)
}

/// Update all metadata and permissions on an existing usage API key (AccountConfig.setUsageApiKey).
/// Re-uses the existing key hash — does not create a new wallet or key.
pub async fn update_usage_api_key(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    usage_api_key: &str,
    expiration: U256,
    balance: U256,
    req: UpdateUsageApiKeyRequest,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let usage_api_key_hash = usage_api_key_to_hash(usage_api_key);
    let function_call = contract.setUsageApiKey(
        account_api_key_hash,
        usage_api_key_hash,
        expiration,
        balance,
        req.name,
        req.description,
        req.can_create_groups,
        req.can_delete_groups,
        req.can_create_pkps,
        req.manage_ipfs_ids_in_groups
            .into_iter()
            .map(U256::from)
            .collect(),
        req.add_pkp_to_groups.into_iter().map(U256::from).collect(),
        req.remove_pkp_from_groups
            .into_iter()
            .map(U256::from)
            .collect(),
        req.execute_in_groups.into_iter().map(U256::from).collect(),
    );
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client.clone())
        .await?;
    blockchain_cache::invalidate_for_usage_key_at_block(usage_api_key, tx.block_number);
    Ok(true)
}

/// Remove a usage API key from an account.
pub async fn remove_usage_api_key(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    usage_api_key: &str,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let usage_api_key_hash = usage_api_key_to_hash(usage_api_key);

    let function_call = contract.removeUsageApiKey(account_api_key_hash, usage_api_key_hash);
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_usage_key_at_block(usage_api_key, tx.block_number);
    Ok(true)
}

/// Remove a group from an account (AccountConfig.removeGroup).
pub async fn remove_group(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    group_id: U256,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let function_call = contract.removeGroup(account_api_key_hash, group_id);
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_account_with_receipt(
        api_key,
        tx.block_number,
        tx.account_hash,
    )
    .await;
    Ok(true)
}

/// Register the derivation path for a wallet address under an account (AccountConfig.wallet_derivation).
/// `wallet_address` is the hex address (with or without 0x). `derivation_path` is the path stored on-chain.
pub async fn register_wallet_derivation(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    wallet_address: Address,
    derivation_path: U256,
    name: &str,
    description: &str,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let function_call = contract.registerWalletDerivation(
        account_api_key_hash,
        wallet_address,
        derivation_path,
        name.to_string(),
        description.to_string(),
    );

    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_account_with_receipt(
        api_key,
        tx.block_number,
        tx.account_hash,
    )
    .await;
    Ok(true)
}

/// Permanently remove a registered wallet (PKP) from an account
/// (AccountConfig.removeWalletDerivation).
///
/// HARD DELETE: wipes the on-chain metadata including the derivation path. Because
/// keys are stateless derivations of that path, once it is gone the key can never be
/// re-derived and anything secured by the wallet becomes permanently unrecoverable.
/// Also removes the wallet from every group it belongs to. Master account only.
pub async fn remove_wallet_derivation(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    wallet_address: Address,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let function_call = contract.removeWalletDerivation(account_api_key_hash, wallet_address);
    let tx = send_transaction_with_block(function_call, signer_pool, signer_lease, client).await?;
    blockchain_cache::invalidate_for_account_with_receipt(
        api_key,
        tx.block_number,
        tx.account_hash,
    )
    .await;
    Ok(true)
}

/// Get the derivation path for a wallet address under an account (read-only).
/// `wallet_address` is the hex address (with or without 0x). Returns the U256 derivation path, or errors if not set.
#[instrument(
    name = "accounts::get_wallet_derivation",
    level = "debug",
    skip_all,
    err
)]
pub async fn get_wallet_derivation(api_key: &str, wallet_address: Address) -> Result<U256> {
    let account_api_key_hash = api_key_hash(api_key);

    let fetch = || async move {
        let contract = get_read_only_account_config_contract().await?;
        let res = bounded_view_call(
            "getWalletDerivationWithMeta",
            contract
                .getWalletDerivationWithMeta(account_api_key_hash, wallet_address)
                .call(),
        )
        .await?;
        Ok(MetaRead {
            value: res.derivation,
            master_hash: res.masterAccountHash,
            expiration: U256::ZERO,
            block_number: res.blockNumber.saturating_to::<u64>(),
        })
    };

    if let Some(cache) = blockchain_cache::get() {
        return cache
            .wallet_derivation(account_api_key_hash, wallet_address, fetch)
            .await;
    }

    Ok(fetch().await?.value)
}

/// Resolve any API key or admin-wallet alias hash to its owning master account
/// hash (`None` if unregistered). Used as a cold-start fallback when a usage
/// key invokes a local account mutation before its master mapping is cached.
/// Bounded by [`RPC_STEP_TIMEOUT`] so a blackholed read RPC cannot stall a
/// mutation response.
pub async fn resolve_to_master_by_hash(api_key_hash: U256) -> Result<Option<U256>> {
    let contract = get_read_only_account_config_contract().await?;
    let master = bounded_view_call(
        "resolveToMaster",
        contract.resolveToMaster(api_key_hash).call(),
    )
    .await?;
    if master.is_zero() {
        Ok(None)
    } else {
        Ok(Some(master))
    }
}

/// Resolve the account's protected `(admin, effective_billing)` wallets via a
/// single atomic `getProtectedWalletsWithMeta` view call, cached per calling
/// key and master account generation with block-watermark verification.
///
/// Hashes `api_key` with [`api_key_hash`] — identical to authorization
/// (`can_execute_action`, `can_use_wallet_in_action`) and derivation
/// (`get_wallet_derivation`).
#[instrument(
    name = "accounts::get_protected_wallets",
    level = "debug",
    skip_all,
    err
)]
pub async fn get_protected_wallets(api_key: &str) -> Result<(Address, Address)> {
    let key_hash = api_key_hash(api_key);
    let fetch = || async move {
        let contract = get_read_only_account_config_contract().await?;
        let res = match tokio::time::timeout(
            RPC_STEP_TIMEOUT,
            contract.getProtectedWalletsWithMeta(key_hash).call(),
        )
        .await
        {
            Ok(Ok(res)) => res,
            Ok(Err(e)) => {
                notify_if_missing_selector(&e);
                anyhow::bail!("{}", decode_contract_revert(&e));
            }
            Err(_) => {
                anyhow::bail!("getProtectedWalletsWithMeta timed out after {RPC_STEP_TIMEOUT:?}");
            }
        };
        if res.adminWallet == Address::ZERO || res.billingWallet == Address::ZERO {
            anyhow::bail!("account has no protected wallet address");
        }
        Ok(MetaRead {
            value: (res.adminWallet, res.billingWallet),
            master_hash: res.masterAccountHash,
            expiration: U256::ZERO,
            block_number: res.blockNumber.saturating_to::<u64>(),
        })
    };

    if let Some(cache) = blockchain_cache::get() {
        return cache.protected_wallets(key_hash, fetch).await;
    }

    Ok(fetch().await?.value)
}

/// List groups for an account (paginated). Returns metadata (id, name, description) per group.
pub async fn list_groups(
    api_key: &str,
    page_number: U256,
    page_size: U256,
) -> Result<Vec<Metadata>> {
    let contract = get_read_only_account_config_contract().await?;
    let account_api_key_hash = api_key_hash(api_key);
    let page = contract
        .listGroups(account_api_key_hash, page_number, page_size)
        .call()
        .await?;
    Ok(page)
}

/// List PKPs (wallet derivation metadata) for an account (paginated).
pub async fn list_wallets(
    api_key: &str,
    page_number: U256,
    page_size: U256,
) -> Result<Vec<PkpData>> {
    let contract = get_read_only_account_config_contract().await?;
    let account_api_key_hash = api_key_hash(api_key);

    let page = contract
        .listPkps(account_api_key_hash, page_number, page_size)
        .call()
        .await?;
    Ok(page)
}

/// List PKPs in a group (paginated). Returns metadata for each PKP in the group.
pub async fn list_wallets_in_group(
    api_key: &str,
    group_id: U256,
    page_number: U256,
    page_size: U256,
) -> Result<Vec<PkpData>> {
    let contract = get_read_only_account_config_contract().await?;
    let account_api_key_hash = api_key_hash(api_key);

    let page = contract
        .listWalletsInGroup(account_api_key_hash, group_id, page_number, page_size)
        .call()
        .await?;
    Ok(page)
}

/// List all actions on the account (paginated). Returns metadata (id, name, description) per action.
pub async fn list_actions(
    api_key: &str,
    page_number: U256,
    page_size: U256,
) -> Result<Vec<Metadata>> {
    let contract = get_read_only_account_config_contract().await?;
    let account_api_key_hash = api_key_hash(api_key);
    let page = contract
        .listActions(account_api_key_hash, page_number, page_size)
        .call()
        .await?;
    Ok(page)
}

/// List actions in a group (paginated). Returns metadata (id, name, description) per action.
pub async fn list_actions_in_group(
    api_key: &str,
    group_id: U256,
    page_number: U256,
    page_size: U256,
) -> Result<Vec<Metadata>> {
    let contract = get_read_only_account_config_contract().await?;
    let account_api_key_hash = api_key_hash(api_key);
    let page = contract
        .listActionsInGroup(account_api_key_hash, group_id, page_number, page_size)
        .call()
        .await?;
    Ok(page)
}

/// List usage API keys for an account (paginated). Returns metadata (id, name, description) per usage API key.
pub async fn list_api_keys(
    api_key: &str,
    page_number: U256,
    page_size: U256,
) -> Result<Vec<UsageApiKeyReturn>> {
    list_api_keys_by_hash(api_key_hash(api_key), page_number, page_size).await
}

/// List the usage API keys under an account, identified by its on-chain
/// `apiKeyHash` directly (rather than a raw API key string). Used by the
/// on-chain account-event listener, which only has access to hashes.
pub async fn list_api_keys_by_hash(
    account_api_key_hash: U256,
    page_number: U256,
    page_size: U256,
) -> Result<Vec<UsageApiKeyReturn>> {
    let contract = get_read_only_account_config_contract().await?;
    let page = contract
        .listApiKeys(account_api_key_hash, page_number, page_size)
        .call()
        .await?;
    Ok(page)
}

pub async fn debit_api_key(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    amount: U256,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;
    let account_api_key_hash = api_key_hash(api_key);
    let function_call = contract.debitApiKey(account_api_key_hash, amount);
    send_transaction(function_call, signer_pool, signer_lease, client).await
}

pub async fn credit_api_key(
    signer_pool: Arc<SignerPool>,
    api_key: &str,
    amount: U256,
) -> Result<bool> {
    let (contract, signer_lease, client) =
        get_signable_account_config_contract(signer_pool.clone()).await?;

    let account_api_key_hash = api_key_hash(api_key);
    let function_call = contract.creditApiKey(account_api_key_hash, amount);
    send_transaction(function_call, signer_pool, signer_lease, client).await
}

pub async fn get_api_payers() -> Result<Vec<Address>> {
    let contract = get_read_only_account_config_contract().await?;
    let api_payers = contract.api_payers().call().await?;
    Ok(api_payers.into_iter().collect())
}

pub async fn get_requested_api_payer_count() -> Result<usize> {
    let contract = get_read_only_account_config_contract().await?;
    let requested_signer_count = contract.requestedApiPayerCount().call().await?;
    Ok(requested_signer_count.to::<usize>())
}

pub async fn get_api_payer_count() -> Result<usize> {
    let contract = get_read_only_account_config_contract().await?;
    let signer_count = contract.apiPayerCount().call().await?;
    Ok(signer_count.to::<usize>())
}

pub async fn get_rebalance_amount() -> Result<U256> {
    let contract = get_read_only_account_config_contract().await?;
    let rebalance_amount = contract.rebalanceAmount().call().await?;
    Ok(rebalance_amount)
}

#[instrument(name = "accounts::can_execute_action", level = "debug", skip_all, err)]
pub async fn can_execute_action(api_key: &str, cid_hash: U256) -> Result<bool> {
    let account_api_key_hash = api_key_hash(api_key);
    let fetch = || async move {
        let contract = get_read_only_account_config_contract().await?;
        let res = bounded_view_call(
            "canExecuteActionWithMeta",
            contract
                .canExecuteActionWithMeta(account_api_key_hash, cid_hash)
                .call(),
        )
        .await?;
        Ok(MetaRead {
            value: res.allowed,
            master_hash: res.masterAccountHash,
            expiration: res.expiration,
            block_number: res.blockNumber.saturating_to::<u64>(),
        })
    };

    if let Some(cache) = blockchain_cache::get() {
        return cache
            .execute_action(account_api_key_hash, cid_hash, fetch)
            .await;
    }

    Ok(fetch().await?.value)
}

#[instrument(
    name = "accounts::can_use_wallet_in_action",
    level = "debug",
    skip_all,
    err
)]
pub async fn can_use_wallet_in_action(
    api_key: &str,
    cid_hash: U256,
    wallet_address: Address,
) -> Result<bool> {
    let account_api_key_hash = api_key_hash(api_key);
    let fetch = || async move {
        let contract = get_read_only_account_config_contract().await?;
        let res = bounded_view_call(
            "canUseWalletInActionWithMeta",
            contract
                .canUseWalletInActionWithMeta(account_api_key_hash, cid_hash, wallet_address)
                .call(),
        )
        .await?;
        Ok(MetaRead {
            value: res.allowed,
            master_hash: res.masterAccountHash,
            expiration: res.expiration,
            block_number: res.blockNumber.saturating_to::<u64>(),
        })
    };

    if let Some(cache) = blockchain_cache::get() {
        return cache
            .use_wallet(account_api_key_hash, cid_hash, wallet_address, fetch)
            .await;
    }

    Ok(fetch().await?.value)
}

pub async fn can_execute_action_and_use_wallet(
    api_key: &str,
    cid_hash: U256,
    wallet_address: Address,
) -> Result<(bool, bool)> {
    let account_api_key_hash = api_key_hash(api_key);
    let fetch = || async move {
        let contract = get_read_only_account_config_contract().await?;
        let res = bounded_view_call(
            "canExecuteActionAndUseWalletWithMeta",
            contract
                .canExecuteActionAndUseWalletWithMeta(
                    account_api_key_hash,
                    cid_hash,
                    wallet_address,
                )
                .call(),
        )
        .await?;
        Ok(MetaRead {
            value: (res.canExecute, res.canUseWallet),
            master_hash: res.masterAccountHash,
            expiration: res.expiration,
            block_number: res.blockNumber.saturating_to::<u64>(),
        })
    };

    if let Some(cache) = blockchain_cache::get() {
        return cache
            .execute_and_wallet(account_api_key_hash, cid_hash, wallet_address, fetch)
            .await;
    }

    Ok(fetch().await?.value)
}

/// Resolve any account identity to the admin wallet address of its parent account.
///
/// `key_or_hash` accepts either a raw API key (master or usage, hashed via
/// keccak256 to derive the on-chain account hash) or a precomputed 0x-prefixed
/// 32-byte hex hash. The hash form is used by ChainSecured callers, whose
/// on-chain identity is `keccak256(walletAddress)` — there is no raw key to
/// send. Both master and usage keys resolve to the same account wallet,
/// ensuring charges hit the correct Stripe customer.
#[instrument(
    name = "accounts::get_account_wallet_address",
    level = "debug",
    skip_all,
    err
)]
pub async fn get_account_wallet_address(key_or_hash: &str) -> Result<String> {
    let contract = get_read_only_account_config_contract().await?;
    let key_hash = usage_api_key_to_hash(key_or_hash);
    // Decode contract reverts (e.g. `AccountDoesNotExist`) into a human-readable
    // string. Without this the raw alloy error is just the 4-byte selector, which
    // callers like `billing::wallet_resolution_err` substring-match on to map to
    // the right HTTP status (a missing account is a 400, not a 500).
    let wallet_address = contract
        .getAccountWalletAddress(key_hash)
        .call()
        .await
        .map_err(|e| anyhow::anyhow!("{}", decode_contract_revert(&e)))?;
    if wallet_address == Address::ZERO {
        anyhow::bail!("account has no wallet address");
    }
    Ok(format!("{:?}", wallet_address))
}

/// The key/hash does not resolve to any on-chain account.
///
/// Typed (rather than a bare string) so billing guards and endpoints can map
/// it to `401 Unauthorized` instead of `402`/`500`. The Display text is kept
/// identical to the legacy message for any remaining string-matching callers.
#[derive(Debug, Clone, Copy)]
pub struct UnknownApiKey;

impl std::fmt::Display for UnknownApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "account has no wallet address")
    }
}

impl std::error::Error for UnknownApiKey {}

/// Resolve any account identity to the billing wallet address of its parent account.
///
/// Same input shape as [`get_account_wallet_address`]. Differs in that the
/// returned wallet is the one used to identify the Stripe customer for billing,
/// which is set at account creation and is preserved across conversion to
/// ChainSecured — so converting a managed account does not strand its existing
/// Stripe credits behind a new admin wallet (CPL-313). The contract's
/// `getBillingWalletAddress` falls back to the admin wallet for legacy accounts
/// that pre-date the billing-wallet field, keeping behaviour unchanged for them.
#[instrument(
    name = "accounts::get_billing_wallet_address",
    level = "debug",
    skip_all,
    err
)]
pub async fn get_billing_wallet_address(key_or_hash: &str) -> Result<String> {
    let contract = get_read_only_account_config_contract().await?;
    let key_hash = usage_api_key_to_hash(key_or_hash);
    // Decode contract reverts (e.g. `AccountDoesNotExist`) into a human-readable
    // string so `billing::wallet_resolution_err` can map a missing account to a
    // 400 instead of a confusing 500. A raw alloy revert is just the 4-byte
    // selector, which the substring match never catches.
    let wallet_address = contract
        .getBillingWalletAddress(key_hash)
        .call()
        .await
        .map_err(|e| anyhow::anyhow!("{}", decode_contract_revert(&e)))?;
    if wallet_address == Address::ZERO {
        return Err(UnknownApiKey.into());
    }
    Ok(format!("{:?}", wallet_address))
}

pub async fn get_node_configuration_values() -> Result<Vec<KeyValueReturn>> {
    let contract = get_read_only_account_config_contract().await?;
    let values = contract.nodeConfigurationValues().call().await?;
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_number_compatibility_rejects_arbitrum_and_orbit_chains() {
        assert!(is_block_number_compatible_chain(Chain::Base));
        assert!(is_block_number_compatible_chain(Chain::BaseSepolia));
        assert!(is_block_number_compatible_chain(Chain::Anvil));
        assert!(is_block_number_compatible_chain(Chain::Ethereum));
        assert!(!is_block_number_compatible_chain(Chain::Yellowstone));
        assert!(!is_block_number_compatible_chain(Chain::ArbitrumOne));
        assert!(!is_block_number_compatible_chain(Chain::ArbitrumSepolia));
    }

    #[test]
    fn validate_views_facet_selectors_accepts_all_43_on_unified_facet() {
        let facet_addr = Address::repeat_byte(0xAA);
        let selectors = all_expected_views_selectors();
        assert_eq!(selectors.len(), 43);
        let facets = vec![IDiamondLoupe::Facet {
            facetAddress: facet_addr,
            functionSelectors: selectors,
        }];
        assert_eq!(validate_views_facet_selectors(&facets), Ok(()));
    }

    #[test]
    fn validate_views_facet_selectors_rejects_missing_meta_selector() {
        let facet_addr = Address::repeat_byte(0xAA);
        let mut selectors = all_expected_views_selectors();
        selectors.remove(0); // drop resolveToMaster
        let facets = vec![IDiamondLoupe::Facet {
            facetAddress: facet_addr,
            functionSelectors: selectors,
        }];
        let err = validate_views_facet_selectors(&facets).unwrap_err();
        assert!(err.contains("resolveToMaster"), "unexpected error: {err}");
    }

    #[test]
    fn validate_views_facet_selectors_rejects_any_split_legacy_selector() {
        let legacy_addr = Address::repeat_byte(0x11);
        let new_addr = Address::repeat_byte(0x22);
        let all = all_expected_views_selectors();
        // Move just `getBillingWalletAddress` onto a different facet.
        let split_sel = FixedBytes::from(AccountConfig::getBillingWalletAddressCall::SELECTOR);
        let main_sels: Vec<_> = all.into_iter().filter(|&s| s != split_sel).collect();
        let facets = vec![
            IDiamondLoupe::Facet {
                facetAddress: new_addr,
                functionSelectors: main_sels,
            },
            IDiamondLoupe::Facet {
                facetAddress: legacy_addr,
                functionSelectors: vec![split_sel],
            },
        ];
        let err = validate_views_facet_selectors(&facets).unwrap_err();
        assert!(
            err.contains("getBillingWalletAddress") && err.contains("cut Replace 37 + Add 6"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn views_facet_readiness_requires_positive_confirmation() {
        // Unknown must NOT approve readiness.
        let r = ViewsFacetReadiness::new_unknown();
        assert!(!r.is_ready_for_health());
        assert!(!r.is_confirmed_compatible());

        r.set_incompatible();
        assert!(!r.is_ready_for_health());
        assert!(!r.is_confirmed_compatible());

        r.set_compatible();
        assert!(r.is_ready_for_health());
        assert!(r.is_confirmed_compatible());

        // Subsequent rollback flips readiness back to false.
        r.set_incompatible();
        assert!(!r.is_ready_for_health());
    }
}
