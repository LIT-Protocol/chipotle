import { analytics, endDashboardSession, trackDashboardOperation } from './analytics.js';
import { initPasswordLogin, resetPasswordIdentity } from './password-login.js';
import { enabled as passwordLoginEnabled } from './password-client.js';
import { forgetBillingSession } from './billing_session.js';
/**
 * Authentication — session state, API client, theme, stat cards.
 */

import { showStatus, hideStatus, formatError, logError, showActionProgress, closeActionProgress, escapeHtml, confirmDelete, openModal, closeModal } from './ui-utils.js';

const STORAGE_KEY_API = 'accountconfig_api_key';
const STORAGE_KEY_THEME = 'accountconfig_theme';
const STORAGE_KEY_USAGE_OVERRIDE = 'accountconfig_usage_key_override';
const STORAGE_KEY_OVERRIDE_ENABLED = 'accountconfig_usage_override_enabled';
const STORAGE_KEY_MODE = 'accountconfig_mode';
const STORAGE_KEY_CHAINSECURED_WALLET = 'accountconfig_chainsecured_wallet';
const STORAGE_KEY_CHAINSECURED_HASH = 'accountconfig_chainsecured_hash';
const STORAGE_KEY_CHAINSECURED_RPC = 'accountconfig_chainsecured_rpc_url';
const STORAGE_KEY_CHAINSECURED_RPC_PANEL = 'accountconfig_chainsecured_rpc_panel_visible';
const DEFAULT_CHAINSECURED_RPC_URL_REMOTE = 'https://base-rpc.publicnode.com';
const DEFAULT_CHAINSECURED_RPC_URL_LOCAL = 'http://127.0.0.1:8545';
export const LIST_PAGE_SIZE = '20';

/**
 * SDK methods that perform admin writes. In sovereign mode these get
 * auto-injected with a sovereignLifecycle (wallet connect + preview modal +
 * tx status banner) by the getClient() Proxy.
 *
 * Keep in sync with branched writes in core_sdk.js.
 */
const SOVEREIGN_WRITE_METHODS = new Set([
  'newChainSecuredAccount',
  'createWallet',
  'addGroup', 'removeGroup', 'updateGroup',
  'addAction', 'deleteAction', 'addActionToGroup', 'removeActionFromGroup', 'updateActionMetadata',
  'addPkpToGroup', 'removePkpFromGroup',
  'addUsageApiKey', 'updateUsageApiKey', 'removeUsageApiKey', 'updateUsageApiKeyMetadata',
  'transferChainSecuredAccountOwnership',
]);

// ----- Mode (api | sovereign) -----

/** @returns {'api'|'sovereign'} */
export function getMode() {
  return sessionStorage.getItem(STORAGE_KEY_MODE) === 'sovereign' ? 'sovereign' : 'api';
}

export function setMode(mode) {
  if (mode === 'sovereign') sessionStorage.setItem(STORAGE_KEY_MODE, 'sovereign');
  else sessionStorage.removeItem(STORAGE_KEY_MODE);
  // Invalidate cached client so the next getClient() rebuilds with the new mode.
  resetClient();
}

// ----- API key session -----

export function getApiKey() {
  return sessionStorage.getItem(STORAGE_KEY_API) || '';
}

export function setApiKey(v) {
  if (v) sessionStorage.setItem(STORAGE_KEY_API, v);
  else sessionStorage.removeItem(STORAGE_KEY_API);
  import('./billing.js').then((m) => {
    m.resetBillingAvailability();
    // Abort any in-flight billing requests under the prior identity (CPL-285).
    if (typeof m.clearBillingSession === 'function') m.clearBillingSession();
  }).catch(() => {});
  updateAuthUI();
}

// ----- ChainSecured session (wallet-backed) -----

export function getChainSecuredWallet() {
  return sessionStorage.getItem(STORAGE_KEY_CHAINSECURED_WALLET) || '';
}

export function getChainSecuredHash() {
  return sessionStorage.getItem(STORAGE_KEY_CHAINSECURED_HASH) || '';
}

/**
 * Persist a ChainSecured login: wallet address + precomputed apiKeyHash.
 * Pushes the hash onto the cached SDK client's `adminHashOverride` so the
 * 20 identity sites in core_sdk.js use the wallet-derived hash instead of
 * hashing an (empty) api key string.
 */
export async function setChainSecuredSession({ walletAddress, apiKeyHash, inheritedAccount }) {
  resetPasswordIdentity();
  if (walletAddress) sessionStorage.setItem(STORAGE_KEY_CHAINSECURED_WALLET, walletAddress);
  else sessionStorage.removeItem(STORAGE_KEY_CHAINSECURED_WALLET);
  if (apiKeyHash) sessionStorage.setItem(STORAGE_KEY_CHAINSECURED_HASH, apiKeyHash);
  else sessionStorage.removeItem(STORAGE_KEY_CHAINSECURED_HASH);
  if (_clientInstance) _clientInstance.adminHashOverride = apiKeyHash || null;
  updateAuthUI(inheritedAccount);
}

/** Clears ChainSecured session markers and the client cache. */
export function clearChainSecuredSession() {
  sessionStorage.removeItem(STORAGE_KEY_CHAINSECURED_WALLET);
  sessionStorage.removeItem(STORAGE_KEY_CHAINSECURED_HASH);
  // Abort any in-flight billing requests under the prior wallet (CPL-285).
  import('./billing.js').then((m) => {
    if (typeof m.clearBillingSession === 'function') m.clearBillingSession();
  }).catch(() => {});
  resetClient();
}

/** True if the user has any authenticated session — api key OR ChainSecured.
 *  ChainSecured requires BOTH wallet + admin hash; if only one is present the
 *  session is half-written (e.g. mid-login crash) and we clear it so the
 *  caller can re-auth instead of hashing an empty api key against the wrong
 *  on-chain identity. */
export function isAuthenticated() {
  if (getApiKey()) return true;
  if (getMode() !== 'sovereign') return false;
  const hasWallet = !!getChainSecuredWallet();
  const hasHash = !!sessionStorage.getItem(STORAGE_KEY_CHAINSECURED_HASH);
  if (hasWallet && hasHash) return true;
  if (hasWallet || hasHash) clearChainSecuredSession();
  return false;
}

/**
 * Full sign-out: clears api-key, ChainSecured session, and the client cache.
 * `forgetWalletSessions` also deletes the wallet's stored billing sessions
 * (billing_session.js). Pass it for a deliberate sign-out; the automatic
 * logout on a dropped wallet connection leaves them, so a WalletConnect relay
 * hiccup doesn't throw away a multisig session the owners already signed.
 */
export function logOut({ forgetWalletSessions = false } = {}) {
  const wallet = getChainSecuredWallet();
  if (forgetWalletSessions && wallet) {
    forgetBillingSession(wallet);
  }
  endDashboardSession();
  hideStatus('login-status');
  resetPasswordIdentity();
  sessionStorage.removeItem(STORAGE_KEY_API);
  sessionStorage.removeItem(STORAGE_KEY_CHAINSECURED_WALLET);
  sessionStorage.removeItem(STORAGE_KEY_CHAINSECURED_HASH);
  clearOverrideState();
  // Abort any in-flight billing requests under the prior identity (CPL-285).
  import('./billing.js').then((m) => {
    m.resetBillingAvailability();
    if (typeof m.clearBillingSession === 'function') m.clearBillingSession();
  }).catch(() => {});
  resetClient();
  updateAuthUI();
}

/**
 * Sign out before disconnecting the browser wallet. disconnect() synchronously
 * notifies the wallet watcher, whose automatic logout clears the wallet address.
 * Explicit sign-out must delete its billing sessions before that happens.
 */
export async function disconnectWallet() {
  logOut({ forgetWalletSessions: true });
  try {
    const { disconnect } = await import('../../wallet_connect.js');
    disconnect();
  } catch (e) {
    console.warn('[auth] wallet disconnect failed:', e);
  }
}

/** Invalidate the cached SDK client; next getClient() rebuilds fresh. */
export function resetClient() {
  _clientInstance = null;
  _clientBaseUrl = null;
  _clientMode = null;
}

/** Returns the usage API key override if set, otherwise the account API key. */
export function getEffectiveApiKey() {
  return sessionStorage.getItem(STORAGE_KEY_USAGE_OVERRIDE) || getApiKey();
}

export function setUsageKeyOverride(v) {
  if (v) sessionStorage.setItem(STORAGE_KEY_USAGE_OVERRIDE, v);
  else sessionStorage.removeItem(STORAGE_KEY_USAGE_OVERRIDE);
  updateUsageKeyOverrideUI();
}

export function isOverrideEnabled() {
  return sessionStorage.getItem(STORAGE_KEY_OVERRIDE_ENABLED) === 'true';
}

export function toggleOverrideEnabled() {
  const next = !isOverrideEnabled();
  if (next) {
    sessionStorage.setItem(STORAGE_KEY_OVERRIDE_ENABLED, 'true');
  } else {
    sessionStorage.removeItem(STORAGE_KEY_OVERRIDE_ENABLED);
    setUsageKeyOverride('');
  }
  updateUsageKeyOverrideUI();
}

export function hasUsageKeyOverride() {
  return !!sessionStorage.getItem(STORAGE_KEY_USAGE_OVERRIDE);
}

export function updateUsageKeyOverrideUI() {
  const card = document.getElementById('usage-key-override-card');
  const badge = document.getElementById('usage-key-override-badge');
  const input = document.getElementById('usage-key-override-input');
  const clearBtn = document.getElementById('usage-key-override-clear');
  const toggleBtn = document.getElementById('toggle-usage-override-btn');
  const enabled = isOverrideEnabled();
  const hasOverride = hasUsageKeyOverride();
  if (card) card.style.display = enabled ? '' : 'none';
  if (badge) {
    badge.style.display = hasOverride ? '' : 'none';
    if (hasOverride) badge.textContent = 'Using Key: ' + sessionStorage.getItem(STORAGE_KEY_USAGE_OVERRIDE).substring(0, 6) + '\u2026';
  }
  if (input) input.value = sessionStorage.getItem(STORAGE_KEY_USAGE_OVERRIDE) || '';
  if (clearBtn) clearBtn.style.display = hasOverride ? '' : 'none';
  if (toggleBtn) toggleBtn.textContent = enabled ? '\u2713 Usage Key Override' : 'Usage Key Override';
  import('./billing.js').then((m) => m.refreshBillingUI()).catch(() => {});
}

export function clearOverrideState() {
  sessionStorage.removeItem(STORAGE_KEY_OVERRIDE_ENABLED);
  setUsageKeyOverride('');
}

// ----- ChainSecured RPC URL override (CPL-276) -----

/** True when the dashboard is served from a localhost origin. Shared by
 *  `getBaseUrl()` and `getDefaultChainSecuredRpcUrl()`. */
function isLocalhostOrigin() {
  return typeof location !== 'undefined' && !!location.origin && location.origin.indexOf('localhost') !== -1;
}

/** Default RPC URL when no user override is set: local Anvil on localhost,
 *  public Base RPC everywhere else. */
export function getDefaultChainSecuredRpcUrl() {
  return isLocalhostOrigin() ? DEFAULT_CHAINSECURED_RPC_URL_LOCAL : DEFAULT_CHAINSECURED_RPC_URL_REMOTE;
}

/** Effective RPC URL for ChainSecured reads/writes — user override or default. */
export function getChainSecuredRpcUrl() {
  return sessionStorage.getItem(STORAGE_KEY_CHAINSECURED_RPC) || getDefaultChainSecuredRpcUrl();
}

export function hasChainSecuredRpcOverride() {
  return !!sessionStorage.getItem(STORAGE_KEY_CHAINSECURED_RPC);
}

/** Persist (or clear, on falsy) the user-supplied RPC URL.
 *  Forces a fresh SDK client so its JsonRpcProvider rebinds to the new RPC. */
export function setChainSecuredRpcUrl(v) {
  if (v) sessionStorage.setItem(STORAGE_KEY_CHAINSECURED_RPC, v);
  else sessionStorage.removeItem(STORAGE_KEY_CHAINSECURED_RPC);
  resetClient();
  updateChainSecuredRpcUrlUI();
  refreshAccountHandoverNotice();
}

export function isChainSecuredRpcPanelVisible() {
  return sessionStorage.getItem(STORAGE_KEY_CHAINSECURED_RPC_PANEL) === 'true';
}

export function toggleChainSecuredRpcPanel() {
  const next = !isChainSecuredRpcPanelVisible();
  if (next) sessionStorage.setItem(STORAGE_KEY_CHAINSECURED_RPC_PANEL, 'true');
  else sessionStorage.removeItem(STORAGE_KEY_CHAINSECURED_RPC_PANEL);
  updateChainSecuredRpcUrlUI();
}

export function updateChainSecuredRpcUrlUI() {
  const card = document.getElementById('chainsecured-rpc-card');
  const input = document.getElementById('chainsecured-rpc-input');
  const toggleBtn = document.getElementById('toggle-chainsecured-rpc-btn');
  const resetBtn = document.getElementById('chainsecured-rpc-reset');
  const defaultEl = document.getElementById('chainsecured-rpc-default');
  const visible = isChainSecuredRpcPanelVisible();
  const hasOverride = hasChainSecuredRpcOverride();
  const defaultUrl = getDefaultChainSecuredRpcUrl();
  if (card) card.style.display = visible ? '' : 'none';
  if (input) {
    input.value = getChainSecuredRpcUrl();
    input.placeholder = defaultUrl;
  }
  if (defaultEl) defaultEl.textContent = defaultUrl;
  if (resetBtn) resetBtn.style.display = hasOverride ? '' : 'none';
  if (toggleBtn) toggleBtn.textContent = hasOverride ? '✓ RPC URL' : 'RPC URL';
}

// ----- Base URL -----

export function getBaseUrl() {
  if (isLocalhostOrigin()) return 'http://localhost:8000';
  return '__LIT_API_BASE_URL__';
}

/**
 * Base URL for `lit-payments` — the auto top-up backend (Phase 1–7).
 *
 * In dev we keep lit-payments on port 8001 so it doesn't collide with the
 * existing lit-api-server expectation of port 8000. Production builds get
 * the placeholder substituted by the deploy script. Used only by the
 * auto-recharge UI; the legacy billing endpoints continue to hit the
 * api-server via `getBaseUrl()` + the cached `client` singleton.
 */
export function getLitPaymentsBaseUrl() {
  if (isLocalhostOrigin()) return 'http://localhost:8001';
  return '__LIT_PAYMENTS_BASE_URL__';
}

// ----- API client (cached singleton) -----

let _clientInstance = null;
let _clientBaseUrl = null;
let _clientMode = null;

// AbortController for the currently-open wallet pill menu's document listeners.
// Tracked at module scope so a topbar rebuild (renderModeBadge) can abort a
// prior render's listeners before its nodes are replaced. See wireWalletPillMenu.
let _walletMenuAbort = null;

// Fires after every successful client method call (Proxy below). Used by
// billing.js to refresh the credit balance display after any API activity
// (NODE-4971). Registered via setOnApiCallSuccess() from initBilling().
let _onApiCallSuccess = null;

export function setOnApiCallSuccess(cb) {
  _onApiCallSuccess = cb;
}

export async function getClient() {
  const baseUrl = getBaseUrl();
  const mode = getMode();
  if (_clientInstance && _clientBaseUrl === baseUrl && _clientMode === mode) {
    return _clientInstance;
  }
  try {
    const { createClient } = await import('../../core_sdk.js');
    const opts = { baseUrl, mode };
    if (mode === 'sovereign') {
      // Bootstrap contract address + chain id via the server config endpoint.
      // RPC URL is sourced from `getChainSecuredRpcUrl()` (default or user
      // override under Account → RPC URL, per CPL-276), not the API. This is
      // the fallback for reads that happen before a wallet signer is attached
      // — once `connectSigner(signer)` runs, the SDK switches to the wallet's
      // own provider for reads (CPL-283).
      const bootstrap = createClient({ baseUrl });
      const cfg = await bootstrap.getNodeChainConfig();
      if (!cfg || !cfg.contract_address) {
        throw new Error('Node chain config missing contract_address');
      }
      opts.rpcUrl = getChainSecuredRpcUrl();
      opts.contractAddress = cfg.contract_address;
      if (cfg.chain_id != null) opts.chainId = Number(cfg.chain_id);
    }
    // Re-apply any active ChainSecured adminHash override so freshly-built
    // clients resume with wallet-derived identity.
    if (mode === 'sovereign') {
      const chainSecuredHash = getChainSecuredHash();
      if (chainSecuredHash) opts.adminHashOverride = chainSecuredHash;
    }
    const client = createClient(opts);
    _clientInstance = new Proxy(client, {
      get(target, prop) {
        const val = target[prop];
        if (typeof val !== 'function') return val;
        // This internal storage read only decides whether to display a notice.
        if (prop === '_usesChainSecuredAdminAlias') return val.bind(target);
        return async function (...args) {
          const apiKey = (args[0] && typeof args[0] === 'object' && args[0].apiKey) || args[0];
          let authPreview;
          if (mode === 'sovereign' && target.adminHashOverride) {
            const wallet = getChainSecuredWallet();
            authPreview = wallet ? `wallet: ${wallet.slice(0, 6)}\u2026${wallet.slice(-4)}` : `hash: ${target.adminHashOverride.slice(0, 10)}\u2026`;
          } else {
            authPreview = typeof apiKey === 'string' ? `key: ${apiKey.substring(0, 6)}\u2026` : 'auth: (none)';
          }
          console.log(`[dashboard:${mode}] ${prop} \u2192 ${baseUrl} | ${authPreview}`);

          // Sovereign-mode writes: auto-inject lifecycle (wallet connect +
          // preview modal + tx status banner) unless caller already supplied
          // its own sovereignLifecycle.
          if (mode === 'sovereign' && SOVEREIGN_WRITE_METHODS.has(prop) &&
              args[0] && typeof args[0] === 'object' && !args[0].sovereignLifecycle) {
            await ensureSovereignSigner(target);
            const sovereignLifecycle = await buildSovereignLifecycle(target, prop);
            args = [{ ...args[0], sovereignLifecycle }];
          }
          const result = await trackDashboardOperation(prop, mode, () => val.apply(target, args));
          if (_onApiCallSuccess) {
            try { _onApiCallSuccess(prop); } catch (cbErr) { console.error('onApiCallSuccess', cbErr); }
          }
          return result;
        };
      },
    });
    _clientBaseUrl = baseUrl;
    _clientMode = mode;
    return _clientInstance;
  } catch (e) {
    logError('getClient', e);
    throw new Error('Unable to connect to API: ' + formatError(e));
  }
}

/**
 * Lazy wallet-connect for sovereign writes. Prompts the user to connect a
 * browser wallet (MetaMask et al.) on first sovereign write. Also enforces
 * the chain guard against the SDK's expected chainId.
 */
async function ensureSovereignSigner(client) {
  if (client.signer) return;
  const { connectWallet, switchChain } = await import('../../wallet_connect.js');
  let { signer, chainId } = await connectWallet({ chainId: client.chainId, rpcUrl: client.rpcUrl });
  if (client.chainId != null && chainId !== client.chainId) {
    try {
      ({ signer } = await switchChain(client.chainId));
    } catch (err) {
      throw new Error(
        `Your wallet is on chain ${chainId} but this dashboard expects chain ${client.chainId}. Switch network in your wallet and retry.`,
      );
    }
  }
  client.connectSigner(signer);
}

/**
 * Build the sovereignLifecycle hook set for a given SDK method invocation.
 * onPreview: blocks on the tx preview modal (must resolve true to proceed).
 * onState: surfaces tx status in a non-dismissible progress banner.
 */
async function buildSovereignLifecycle(client, sdkMethodName) {
  const [{ showTxPreview }, { TX_STATES }] = await Promise.all([
    import('./tx_preview_modal.js'),
    import('../../tx_lifecycle.js'),
  ]);
  const signerAddress = client.signer ? await client.signer.getAddress() : null;
  const meta = {
    signerAddress,
    chainId: client.chainId,
    contractAddress: client.contractAddress,
  };
  return {
    onPreview: (contractMethod, contractArgs) =>
      showTxPreview(contractMethod, contractArgs, meta),
    onState: (state, payload) => {
      // Preview modal owns the screen during PREPARING/PREVIEWING. Close any
      // pre-existing action-overlay that a dashboard handler opened before
      // calling the SDK (otherwise it stacks above and blocks the Confirm
      // button). It is re-opened on SIGNING below.
      if (state === TX_STATES.PREPARING || state === TX_STATES.PREVIEWING) {
        closeActionProgress();
      } else if (state === TX_STATES.SIGNING) {
        showActionProgress(sdkMethodName, 'Open your wallet to sign the transaction…');
      } else if (state === TX_STATES.PENDING) {
        showActionProgress(sdkMethodName, `Broadcast — ${payload?.txHash?.slice(0, 10)}… waiting for inclusion.`);
      } else if (state === TX_STATES.CONFIRMING) {
        showActionProgress(sdkMethodName, `Included — waiting for ${payload?.target} confirmations.`);
      } else if (state === TX_STATES.CONFIRMED || state === TX_STATES.FAILED || state === TX_STATES.REORGED) {
        closeActionProgress();
      }
    },
  };
}

// ----- Theme -----

const THEME_ICON_SUN = '<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41"/></svg>';
const THEME_ICON_MOON = '<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z"/></svg>';

export function getTheme() {
  return sessionStorage.getItem(STORAGE_KEY_THEME) || 'light';
}

export function setTheme(theme) {
  sessionStorage.setItem(STORAGE_KEY_THEME, theme);
  document.documentElement.setAttribute('data-theme', theme === 'dark' ? 'dark' : 'light');
  const btn = document.getElementById('theme-toggle');
  if (btn) {
    const iconEl = btn.querySelector('.theme-icon');
    if (iconEl) {
      iconEl.innerHTML = theme === 'dark' ? THEME_ICON_SUN : THEME_ICON_MOON;
    }
    btn.setAttribute('aria-label', theme === 'dark' ? 'Switch to light mode' : 'Switch to dark mode');
  }
}

// ----- Stat cards -----

export function updateStatCards() {
  const elUsageKeys = document.getElementById('stat-usage-keys');
  const elGroups = document.getElementById('stat-groups');
  const elWallets = document.getElementById('stat-wallets');
  const elActions = document.getElementById('stat-actions');
  const usageKeysVal = (typeof _stats.usageKeys === 'number') ? _stats.usageKeys : getUsageKeysStore().length;
  if (elUsageKeys) elUsageKeys.textContent = usageKeysVal;
  if (elGroups) elGroups.textContent = (typeof _stats.groups === 'number') ? _stats.groups : '—';
  if (elWallets) elWallets.textContent = (typeof _stats.wallets === 'number') ? _stats.wallets : '—';
  if (elActions) elActions.textContent = (typeof _stats.actions === 'number') ? _stats.actions : '—';

  // Sidebar item counts (issue #673): mirror the metric grid. Blank until a
  // store resolves so the sidebar doesn't show a stale "0" during load.
  const setCount = (id, val) => {
    const el = document.getElementById(id);
    if (el) el.textContent = (typeof val === 'number') ? String(val) : '';
  };
  setCount('sidebar-count-usage-keys', (typeof _stats.usageKeys === 'number') ? _stats.usageKeys : getUsageKeysStore().length);
  setCount('sidebar-count-groups', _stats.groups);
  setCount('sidebar-count-wallets', _stats.wallets);
  setCount('sidebar-count-actions', _stats.actions);

  // Account-mode label in the sidebar account block.
  const modeEl = document.getElementById('sidebar-account-mode');
  if (modeEl) {
    modeEl.textContent = (getMode() === 'sovereign') ? 'ChainSecured' : 'API mode';
  }

  // Empty hero ↔ stats grid swap. Only swap once all four stores have resolved
  // to numbers, otherwise we'd flash the hero during initial load.
  const allResolved = typeof _stats.groups === 'number'
    && typeof _stats.wallets === 'number'
    && typeof _stats.actions === 'number';
  const allZero = allResolved
    && usageKeysVal === 0
    && _stats.groups === 0
    && _stats.wallets === 0
    && _stats.actions === 0;
  const heroEl = document.getElementById('overview-empty-state');
  const statsEl = document.getElementById('stats-row');
  const nextStepEl = document.getElementById('stats-next-step');
  if (heroEl && statsEl) {
    heroEl.hidden = !allZero;
    statsEl.hidden = allZero;
  }
  // Next-step card rides with the metric grid: shown when there's data, hidden
  // for the all-zero empty state.
  if (nextStepEl) nextStepEl.hidden = allZero;
}

// ----- Module-scoped state (replaces window._*) -----

export function getListSession() {
  return JSON.stringify([getEffectiveApiKey(), getMode(), getChainSecuredHash(),
    getChainSecuredWallet(), getBaseUrl(), getChainSecuredRpcUrl()]);
}

let _groups = [];
let _wallets = [];
let _usageKeys = [];
let _actions = [];

const _stats = { usageKeys: undefined, groups: undefined, wallets: undefined, actions: undefined };

export function getGroupsStore() { return _groups; }
export function setGroupsStore(items) { _groups = items; }

export function getWalletsStore() { return _wallets; }
export function setWalletsStore(items) { _wallets = items; }

export function getUsageKeysStore() { return _usageKeys; }
export function setUsageKeysStore(items) { _usageKeys = items; }

export function getActionsStore() { return _actions; }
export function setActionsStore(items) { _actions = items; }

export function setStat(key, value) { _stats[key] = value; }

// ----- Auth UI -----

/** @type {Function|null} Callback set by the overview module to trigger preloading */
let _onAuthReady = null;

export function setOnAuthReady(fn) { _onAuthReady = fn; }

let handoverCheck = 0;
async function refreshAccountHandoverNotice(inheritedAccount) {
  const check = ++handoverCheck;
  const notice = document.getElementById('account-handover-notice');
  if (!notice) return;
  const wallet = getChainSecuredWallet();
  notice.hidden = true;
  if (getMode() !== 'sovereign' || !wallet || !getChainSecuredHash()) return;

  const heading = document.getElementById('account-handover-heading');
  try {
    // A confirmed creation or conversion already establishes the answer, even
    // while an RPC replica is catching up. Logins and reloads read the chain.
    if (inheritedAccount === undefined) {
      const client = await getClient();
      inheritedAccount = await client._usesChainSecuredAdminAlias(wallet);
    }
    if (check !== handoverCheck) return;
    heading.textContent = 'This wallet became admin of an existing account';
    notice.hidden = !inheritedAccount;
  } catch (error) {
    if (check !== handoverCheck) return;
    heading.textContent = 'If you received this account, review inherited access';
    notice.hidden = false;
    logError('account-handover', error);
  }
}

function updateAuthUI(inheritedAccount) {
  const authed = isAuthenticated();
  const isChainSecured = authed && getMode() === 'sovereign' && !!getChainSecuredWallet();
  // Keep the legacy `has-api-key` hook — it's what existing CSS gates the
  // dashboard shell on. `is-chainsecured` toggles ChainSecured-specific UI
  // (hides Action Runner + Billing, shows owner pill, etc.).
  document.body.classList.toggle('has-api-key', authed);
  document.body.classList.toggle('is-chainsecured', isChainSecured);
  syncLoginRoute();
  renderModeBadge();
  refreshAccountHandoverNotice(inheritedAccount);
  import('./billing.js').then((m) => m.refreshBillingUI()).catch(() => {});
  if (authed && _onAuthReady) {
    _onAuthReady();
  }
}

/**
 * Paint the topbar mode badge + (ChainSecured only) owner wallet pill.
 * Called on every `updateAuthUI` pass. ChainSecured pill paints from session
 * immediately; on-chain reconciliation via `getAccountWalletAddress` runs
 * async and overwrites if the chain disagrees.
 */
function renderModeBadge() {
  const host = document.querySelector('.topbar-title');
  if (!host) return;
  const mode = getMode();
  if (!isAuthenticated()) {
    host.innerHTML = '&nbsp;';
    return;
  }
  const isChainSecured = mode === 'sovereign' && !!getChainSecuredWallet();
  const modeLabel = isChainSecured ? 'ChainSecured mode' : 'API mode';
  const popoverContent = isChainSecured
    ? `<strong>ChainSecured mode</strong>
       <p>Your wallet is the account identity. Writes are signed on-chain as transactions you authorize in your wallet.</p>
       <p class="mode-popover-hidden">Action runs use a usage API key from your account. Funding still uses your account billing.</p>`
    : `<strong>API mode</strong>
       <p>Writes go through the Chipotle API using your account API key. Fastest path, no wallet popups.</p>`;
  let pillHtml = '';
  if (isChainSecured) {
    const wallet = getChainSecuredWallet();
    const trunc = `${wallet.slice(0, 6)}\u2026${wallet.slice(-4)}`;
    pillHtml = ` <span class="topbar-wallet-wrap">
        <button type="button" class="topbar-wallet-pill" id="topbar-wallet-pill" aria-haspopup="menu" aria-expanded="false" title="Wallet options" data-wallet="${escapeHtml(wallet)}">${escapeHtml(trunc)}<span class="topbar-wallet-chevron" aria-hidden="true">\u25be</span></button>
        <div class="topbar-wallet-menu" id="topbar-wallet-menu" role="menu" aria-label="Wallet options" hidden>
          <button type="button" class="topbar-wallet-menu-item" id="topbar-wallet-copy" role="menuitem">Copy address</button>
          <button type="button" class="topbar-wallet-menu-item topbar-wallet-menu-danger" id="topbar-wallet-disconnect" role="menuitem">Disconnect wallet</button>
        </div>
      </span>`;
  }
  host.innerHTML = `<span class="topbar-mode-badge-wrap">
      <button type="button" class="topbar-mode-badge" id="topbar-mode-badge" aria-haspopup="dialog" aria-expanded="false">${escapeHtml(modeLabel)}</button>
      <div class="topbar-mode-popover" id="topbar-mode-popover" role="dialog" aria-label="${escapeHtml(modeLabel)} details" hidden>${popoverContent}</div>
    </span>${pillHtml}`;
  const badgeBtn = document.getElementById('topbar-mode-badge');
  const popover = document.getElementById('topbar-mode-popover');
  if (badgeBtn && popover) {
    const close = () => {
      popover.hidden = true;
      badgeBtn.setAttribute('aria-expanded', 'false');
      document.removeEventListener('click', onDocClick, true);
      document.removeEventListener('keydown', onKeyDown, true);
    };
    const onDocClick = (ev) => {
      if (!badgeBtn.contains(ev.target) && !popover.contains(ev.target)) close();
    };
    const onKeyDown = (ev) => { if (ev.key === 'Escape') close(); };
    badgeBtn.addEventListener('click', (ev) => {
      ev.stopPropagation();
      const open = popover.hidden;
      popover.hidden = !open;
      badgeBtn.setAttribute('aria-expanded', String(open));
      if (open) {
        document.addEventListener('click', onDocClick, true);
        document.addEventListener('keydown', onKeyDown, true);
      }
    });
  }
  wireWalletPillMenu();
}

/**
 * Wire the ChainSecured wallet pill (topbar-left) as a popover menu:
 * "Copy address" + "Disconnect wallet". Mirrors the mode-badge popover's
 * open/close behavior (outside-click + Escape close). No-op when the pill is
 * absent (API mode / unauthenticated).
 *
 * The outside-click / Escape handlers are bound to an AbortController so they
 * are always torn down on close — including the toggle-closed path and the
 * case where `renderModeBadge()` rebuilds the topbar (replacing these nodes)
 * while the menu is still open. Without that, a stale capture listener would
 * linger holding a detached-node closure until the next document click.
 */
function wireWalletPillMenu() {
  const pill = document.getElementById('topbar-wallet-pill');
  const menu = document.getElementById('topbar-wallet-menu');
  const copyBtn = document.getElementById('topbar-wallet-copy');
  const disconnectBtn = document.getElementById('topbar-wallet-disconnect');
  // Abort any listeners left over from a prior render's open menu before the
  // old nodes (which this rebuild replaced) leak their closures.
  if (_walletMenuAbort) { _walletMenuAbort.abort(); _walletMenuAbort = null; }
  if (!pill || !menu) return;

  let ctrl = null;
  const close = () => {
    menu.hidden = true;
    pill.setAttribute('aria-expanded', 'false');
    if (ctrl) {
      ctrl.abort();
      if (_walletMenuAbort === ctrl) _walletMenuAbort = null;
      ctrl = null;
    }
  };
  const open = () => {
    menu.hidden = false;
    pill.setAttribute('aria-expanded', 'true');
    ctrl = new AbortController();
    _walletMenuAbort = ctrl;
    const { signal } = ctrl;
    document.addEventListener('click', (ev) => {
      if (!pill.contains(ev.target) && !menu.contains(ev.target)) close();
    }, { capture: true, signal });
    document.addEventListener('keydown', (ev) => {
      if (ev.key === 'Escape') close();
    }, { capture: true, signal });
  };

  pill.addEventListener('click', (ev) => {
    ev.stopPropagation();
    if (menu.hidden) open(); else close();
  });

  if (copyBtn) {
    copyBtn.addEventListener('click', async () => {
      const { copyToClipboard } = await import('./ui-utils.js');
      await copyToClipboard(pill.dataset.wallet, copyBtn);
      // Keep the menu open briefly so the button's "Copied!" feedback is
      // visible (copyToClipboard restores the label at 1500ms), then close.
      setTimeout(close, 1200);
    });
  }
  if (disconnectBtn) {
    disconnectBtn.addEventListener('click', () => {
      close();
      disconnectWallet();
    });
  }
}

/**
 * Start the wallet-change watcher once. Logs out if the user disconnects the
 * wallet or switches to a different account mid-session.
 */
let _walletWatchStarted = false;
async function ensureWalletWatch() {
  if (_walletWatchStarted) return;
  _walletWatchStarted = true;
  try {
    const { onWalletChange } = await import('../../wallet_connect.js');
    onWalletChange((snap) => {
      if (getMode() !== 'sovereign' || !getChainSecuredWallet()) return;
      const expected = getChainSecuredWallet().toLowerCase();
      if (!snap.connected) {
        logOut();
      } else if (snap.address && snap.address.toLowerCase() !== expected) {
        logOut();
      }
    });
  } catch (e) {
    console.warn('[auth] onWalletChange wiring failed:', e);
  }
}

// ----- Display helpers -----

export function maskApiKey(key) {
  if (!key || key.length < 12) return '••••••••';
  return key.slice(0, 6) + '••••••••' + key.slice(-4);
}

export function keyPreview(key) {
  if (!key || key.length < 9) return '••••••••';
  return key.slice(0, 4) + '…' + key.slice(-4);
}

// ----- Login routes -----

const AUTH_ROUTES = new Set(['#sign-in', '#create-account']);

/** Hash routes work on static hosting without server rewrites. Real anchors
 * expose both destinations to browsers and agents; hashchange handles history. */
function syncLoginRoute(focusHeading = false) {
  const title = document.getElementById('login-title');
  if (!title) return;
  // Verification links share the fragment; password-login owns their lifecycle.
  if (new URLSearchParams(location.hash.slice(1)).has('verify')) return;
  if (isAuthenticated()) {
    if (!location.hash || AUTH_ROUTES.has(location.hash)) history.replaceState(null, '', '#overview');
    document.title = 'Chipotle Dashboard';
    return;
  }
  if (!AUTH_ROUTES.has(location.hash)) history.replaceState(null, '', '#sign-in');
  const creating = location.hash === '#create-account';
  document.getElementById('login-panel-existing').hidden = creating;
  document.getElementById('login-panel-new').hidden = !creating;
  document.getElementById('login-create-link').hidden = creating;
  document.getElementById('login-sign-in-link').hidden = !creating;
  title.textContent = creating ? 'Create an account' : 'Sign in';
  document.getElementById('login-subtitle').textContent = creating
    ? 'Start building with Lit’s programmable keys.'
    : 'Manage your wallets, keys, and Lit Actions.';
  document.title = `${title.textContent} · Chipotle Dashboard`;
  if (focusHeading) {
    hideStatus('login-status');
    title.focus();
  }
}

// Programmatic transitions are synchronous, so success/error copy set just
// after navigation cannot be cleared later by an asynchronous hashchange.
export function navigateLogin(hash) {
  if (!AUTH_ROUTES.has(hash)) return;
  if (location.hash !== hash) history.pushState(null, '', hash);
  syncLoginRoute(true);
}

// ----- Login -----

export function initLogin() {
  const apiKeyInput = document.getElementById('login-api-key');
  // Null-deref guard (TODOS.md:3-9) — pages that don't host the login form
  // still import this module via app.js; skip wiring when the form is absent.
  if (!apiKeyInput) {
    // If a session already exists, surface the authed state on any page that
    // imports auth (e.g. monitor's shared topbar) and return.
    if (isAuthenticated()) updateAuthUI();
    return;
  }
  if (getApiKey()) apiKeyInput.value = '';

  ensureWalletWatch();

  const passwordEnabled = passwordLoginEnabled();
  const choices = [...document.querySelectorAll('[data-auth-mode]')];
  const passwordChoice = document.getElementById('login-auth-mode-password');
  if (passwordChoice) passwordChoice.hidden = !passwordEnabled;
  document.body.classList.toggle('password-login-enabled', passwordEnabled);
  const resumeWallet = getMode() === 'sovereign' && !!getChainSecuredWallet();
  let selected = passwordEnabled && !resumeWallet ? 'password' : getMode();
  function applyLoginAuthMode(mode, focusActive = false) {
    selected = mode;
    setMode(mode === 'sovereign' ? 'sovereign' : 'api');
    document.body.classList.toggle('login-mode-chainsecured', mode === 'sovereign');
    document.body.classList.toggle('login-mode-password', mode === 'password');
    for (const choice of choices) {
      const active = choice.dataset.authMode === mode;
      choice.classList.toggle('is-active', active);
      choice.setAttribute('aria-checked', String(active));
      choice.tabIndex = active ? 0 : -1;
      if (active && focusActive) choice.focus();
    }
    hideStatus('login-status');
  }
  for (const choice of choices) {
    choice.addEventListener('pointerenter', () => choice.classList.remove('tooltip-dismissed'));
    choice.addEventListener('focus', () => choice.classList.remove('tooltip-dismissed'));
    choice.addEventListener('click', () => applyLoginAuthMode(choice.dataset.authMode));
    choice.addEventListener('keydown', event => {
      if (event.key === 'Escape') {
        choice.classList.add('tooltip-dismissed');
        return;
      }
      if (!['ArrowLeft','ArrowRight','ArrowUp','ArrowDown'].includes(event.key)) return;
      event.preventDefault();
      const available = choices.filter(c => !c.hidden);
      const index = available.findIndex(c => c.dataset.authMode === selected);
      const step = ['ArrowLeft','ArrowUp'].includes(event.key) ? -1 : 1;
      applyLoginAuthMode(available[(index + step + available.length) % available.length].dataset.authMode, true);
    });
  }
  applyLoginAuthMode(selected);

  // Capture email tokens before normalizing any login route.
  initPasswordLogin();
  for (const id of ['login-tab-existing', 'login-tab-new']) {
    document.getElementById(id).addEventListener('click', event => {
      // Preserve native link behavior for new tabs and modified clicks.
      if (event.button || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
      event.preventDefault();
      navigateLogin(event.currentTarget.getAttribute('href'));
    });
  }
  window.addEventListener('hashchange', () => syncLoginRoute(true));
  syncLoginRoute();

  // ----- Card A (Existing): API-key login -----
  document.getElementById('sign-in-api-form').addEventListener('submit', async (event) => {
    event.preventDefault();
    if (document.getElementById('btn-login').disabled) return;
    const key = (apiKeyInput.value || '').trim();
    if (!key) {
      showStatus('login-status', 'Enter an API key.', 'error');
      return;
    }
    hideStatus('login-status');
    const btn = document.getElementById('btn-login');
    btn.disabled = true;
    try {
      setMode('api');
      const client = await getClient();
      const exists = await client.accountExists(key);
      if (exists) {
        resetPasswordIdentity();
        apiKeyInput.value = '';
        setApiKey(key);
        analytics.capture('login_completed', { method: 'api_key' });
        showStatus('login-status', 'Logged in. You can now use the dashboard.', 'success');
      } else {
        showStatus('login-status', 'Account not found or not mutable for this API key.', 'error');
      }
    } catch (e) {
      logError('login', e);
      showStatus('login-status', 'Error: ' + formatError(e), 'error');
    } finally {
      btn.disabled = false;
    }
  });

  // ----- Card B (Existing): ChainSecured wallet login -----
  const btnLoginWallet = document.getElementById('btn-login-wallet');
  if (btnLoginWallet) {
    document.getElementById('sign-in-wallet-form').addEventListener('submit', (event) => {
      event.preventDefault();
      if (!btnLoginWallet.disabled) loginWithWallet(btnLoginWallet);
    });
  }

  // If a session already exists, trigger the auth-ready flow on load
  if (isAuthenticated()) {
    updateAuthUI();
  }

  // ----- Card A (New): managed account creation -----
  document.getElementById('create-api-form').addEventListener('submit', async (event) => {
    event.preventDefault();
    if (document.getElementById('btn-create-account').disabled) return;
    const name = document.getElementById('new-account-name').value.trim();
    const desc = document.getElementById('new-account-desc').value.trim();
    const email = document.getElementById('new-account-email').value.trim();
    hideStatus('login-status');
    if (!email) {
      showStatus('login-status', 'Enter an email address.', 'error');
      return;
    }
    if (!name) {
      showStatus('login-status', 'Enter an account name.', 'error');
      return;
    }
    const btn = document.getElementById('btn-create-account');
    btn.disabled = true;
    try {
      showActionProgress(
        'Creating account',
        'Creating a new Lit Express account and returning an API key.'
      );
      setMode('api');
      const client = await getClient();
      const res = await client.newAccount({ accountName: name, accountDescription: desc, email: email || undefined });
      resetPasswordIdentity();
      setApiKey(res.api_key);
      analytics.capture('signup_completed', { method: 'api_key' });
      showNewAccountBanner(res.api_key);
      document.getElementById('new-account-name').value = '';
      document.getElementById('new-account-desc').value = '';
    } catch (e) {
      logError('create-account', e);
      showStatus('login-status', 'Error: ' + formatError(e), 'error');
    } finally {
      closeActionProgress();
      btn.disabled = false;
    }
  });

  // ----- Card B (New): ChainSecured account creation -----
  const btnCreateChainSecured = document.getElementById('btn-create-chainsecured');
  if (btnCreateChainSecured) {
    document.getElementById('create-wallet-form').addEventListener('submit', (event) => {
      event.preventDefault();
      if (!btnCreateChainSecured.disabled) createChainSecuredAccount(btnCreateChainSecured);
    });
  }
}

/**
 * Card B (Existing) click handler. Error ordering matters here — we prefetch
 * chain config BEFORE popping MetaMask so a failed API server doesn't waste a
 * wallet-connect. Same rule applies to newChainSecuredAccount.
 */
async function loginWithWallet(btn) {
  hideStatus('login-status');
  btn.disabled = true;
  const prevMode = getMode();
  try {
    setMode('sovereign');
    // Prefetch chain config via getClient() sovereign bootstrap — throws
    // BEFORE wallet popup on unreachable API server.
    const client = await getClient();
    const { connectWallet } = await import('../../wallet_connect.js');
    const ethers = await loadEthersLocal();
    const { signer, address } = await connectWallet({ chainId: client.chainId, rpcUrl: client.rpcUrl });
    // Attach the signer before the existence check: accountExistsAndIsMutable
    // is msg.sender-gated and only the wallet that owns an unmanaged
    // (ChainSecured) account passes. Without this, the SDK falls back to
    // api_payer and the contract returns false for valid ChainSecured accounts.
    client.connectSigner(signer);
    const apiKeyHash = ethers.solidityPackedKeccak256(['address'], [address]);
    const exists = await client.accountExistsByHash(apiKeyHash);
    if (!exists) {
      setMode(prevMode); // revert
      showStatus(
        'login-status',
        'No ChainSecured account found for this wallet. Sign up in the New User tab.',
        'error',
      );
      return;
    }
    await setChainSecuredSession({ walletAddress: address, apiKeyHash });
    analytics.capture('login_completed', { method: 'wallet' });
    showStatus('login-status', 'Connected. Wallet is the account admin.', 'success');
    runPostConnectDriftCheck(client).catch((e) => logError('drift-check', e));
  } catch (e) {
    setMode(prevMode);
    logError('login-wallet', e);
    showStatus('login-status', 'Error: ' + formatError(e), 'error');
  } finally {
    btn.disabled = false;
  }
}

/**
 * Card B (New) click handler. Creates a ChainSecured account via the
 * WritesFacet.newChainSecuredAccount path; the Proxy injects the
 * sovereignLifecycle (wallet connect + preview modal + tx banner).
 */
async function createChainSecuredAccount(btn) {
  const name = (document.getElementById('new-chainsecured-name')?.value || '').trim();
  const desc = (document.getElementById('new-chainsecured-desc')?.value || '').trim();
  hideStatus('login-status');
  if (!name) {
    showStatus('login-status', 'Enter an account name.', 'error');
    return;
  }
  btn.disabled = true;
  const prevMode = getMode();
  try {
    setMode('sovereign');
    const client = await getClient();
    // Proxy auto-runs ensureSovereignSigner → wallet-connect before the tx.
    const res = await client.newChainSecuredAccount({ accountName: name, accountDescription: desc });
    await setChainSecuredSession({ walletAddress: res.wallet_address, apiKeyHash: res.api_key_hash, inheritedAccount: false });
    analytics.capture('signup_completed', { method: 'wallet' });
    showChainSecuredBanner(res.wallet_address);
    const nameEl = document.getElementById('new-chainsecured-name');
    const descEl = document.getElementById('new-chainsecured-desc');
    if (nameEl) nameEl.value = '';
    if (descEl) descEl.value = '';
    runPostConnectDriftCheck(client).catch((e) => logError('drift-check', e));
  } catch (e) {
    setMode(prevMode);
    logError('create-chainsecured', e);
    showStatus('login-status', 'Error: ' + formatError(e), 'error');
  } finally {
    btn.disabled = false;
  }
}

/**
 * Account-dropdown handler. Converts the currently signed-in API account into a
 * ChainSecured account by reassigning its admin wallet. Flow:
 *   1. Connect wallet (sign-in EOA, enforce chain match) — forced *before* the
 *      confirmation modal so the user can't commit to the irreversible action
 *      without a working signer in hand (CPL-320).
 *   2. Confirm (irreversible).
 *   3. POST /core/v1/convert_to_chain_secured_account (api_payer signs the
 *      on-chain `convertToChainSecuredAccount` call).
 *   4. Switch dashboard mode to sovereign and reload.
 *
 * The on-chain apiKeyHash is preserved across conversion, so groups, actions,
 * PKPs, and usage keys remain attached to the same account.
 */
export async function convertToChainSecured() {
  const apiKey = getApiKey();
  if (!apiKey || getMode() !== 'api') {
    showStatus('dashboard-status', 'Convert is only available while signed in with an API key.', 'error');
    return;
  }

  let signer;
  let expectedChainId;
  let client;
  try {
    showActionProgress('Convert to ChainSecured', 'Connect a wallet to take over admin ownership.');
    client = await getClient();
    // API-mode clients don't bootstrap chain config; fetch it now so we can
    // enforce a wallet-chain match before signing AND pass `chainId` to the
    // SDK (which would otherwise throw "chainId is unknown").
    const cfg = await client.getNodeChainConfig();
    expectedChainId = cfg && cfg.chain_id != null ? Number(cfg.chain_id) : null;
    if (expectedChainId == null) {
      throw new Error('Server did not report a chain id; cannot convert.');
    }
    const { connectWallet, switchChain } = await import('../../wallet_connect.js');
    let chainId;
    // No `force` here: a live cached connection is fine to reuse. The two guards
    // that matter for this irreversible admin handoff are already in place — the
    // liveness probe inside connectWallet re-prompts if the cached connection is
    // dead/locked, and the confirm modal below shows the resolved admin address
    // so the user can abort if it's not the wallet they intend. Forcing a fresh
    // pick would also tear down a working wallet before a replacement is in hand.
    ({ signer, chainId } = await connectWallet({ chainId: expectedChainId, rpcUrl: getChainSecuredRpcUrl() }));
    if (chainId !== expectedChainId) {
      try {
        ({ signer } = await switchChain(expectedChainId));
      } catch {
        throw new Error(
          `Your wallet is on chain ${chainId} but this dashboard expects chain ${expectedChainId}. Switch network in your wallet and retry.`,
        );
      }
    }
  } catch (e) {
    closeActionProgress();
    logError('convert-to-chainsecured', e);
    showStatus('login-status', 'Convert canceled: ' + formatError(e), 'error');
    return;
  }
  closeActionProgress();

  // Surface the exact wallet that will become admin — the user just picked it,
  // but showing the resolved address in the irreversible-confirm step is the
  // last guard against handing ownership to the wrong account.
  let adminAddress = '';
  try {
    adminAddress = await signer.getAddress();
  } catch {}
  const adminLine = adminAddress ? `\n\nNew admin wallet: ${adminAddress}` : '';

  const ok = await confirmDelete(
    `Convert this account to ChainSecured?${adminLine}\n\nYour connected wallet becomes the on-chain admin and your API key's write authority is removed permanently. This cannot be undone.\n\nYou will be asked to sign a message with your wallet to prove ownership, and will be signed in as the wallet after conversion.`,
    { title: 'Confirm ownership change', confirmLabel: 'Convert' },
  );
  if (!ok) return;

  // The SDK call is one opaque await: wallet sign → server signs+broadcasts
  // the on-chain tx → server awaits inclusion → returns. By the time it
  // resolves the conversion is already on-chain, so the progress text
  // covers both phases (sign + submit) before the await rather than
  // claiming a phase that has already happened after.
  showActionProgress(
    'Convert to ChainSecured',
    'Sign in your wallet, then we submit the conversion on-chain (this may take ~10–30 seconds)…',
  );
  try {
    const res = await client.convertToChainSecuredAccount({ apiKey, signer, chainId: expectedChainId });
    showActionProgress('Convert to ChainSecured', 'Conversion confirmed. Switching to ChainSecured mode…');
    setMode('sovereign');
    setApiKey('');
    await setChainSecuredSession({ walletAddress: res.wallet_address, apiKeyHash: res.api_key_hash, inheritedAccount: true });
    closeActionProgress();
    showStatus('dashboard-status', 'Account converted. Reloading as ChainSecured…', 'success');
    setTimeout(() => location.reload(), 600);
  } catch (e) {
    closeActionProgress();
    logError('convert-to-chainsecured', e);
    showStatus('dashboard-status', 'Convert failed: ' + formatError(e), 'error');
  }
}

/**
 * Account-dropdown handler. Transfers ownership of the currently-signed-in
 * ChainSecured account to a new wallet. Flow:
 *   1. Prompt for the new admin address (must be a valid checksummed or
 *      lowercase 0x address).
 *   2. Confirm (irreversible — the current wallet loses access).
 *   3. Submit the on-chain `transferChainSecuredAccountOwnership` via the
 *      sovereign-write path: SDK Proxy wires up wallet-connect, preview
 *      modal, and tx-status banner automatically.
 *   4. Sign the user out — their wallet is no longer the admin.
 *
 * ChainSecured mode only; the dropdown button is hidden in API mode.
 */
export async function changeChainSecuredOwnership() {
  if (getMode() !== 'sovereign') {
    showStatus('dashboard-status', 'Change ownership is only available for ChainSecured accounts.', 'error');
    return;
  }
  const newAdmin = await promptForNewAdminAddress();
  if (!newAdmin) return;

  const ok = await confirmDelete(
    `Transfer ownership to ${newAdmin}?\n\nThe new wallet becomes the sole admin. Your current wallet loses admin access permanently and cannot undo the transfer. Existing usage keys keep their permissions, including any access to future wallets. The billing wallet stays the same.\n\nYou will be asked to sign the transaction with your current wallet, and signed out after it confirms.`,
    { title: 'Confirm ownership change', confirmLabel: 'Transfer' },
  );
  if (!ok) return;

  try {
    const client = await getClient();
    const res = await client.transferChainSecuredAccountOwnership({ newAdminWalletAddress: newAdmin });
    showStatus(
      'dashboard-status',
      `Ownership transferred to ${res.new_admin}. Signing out — log in with the new wallet to continue.`,
      'success',
    );
    setTimeout(() => {
      logOut({ forgetWalletSessions: true });
      location.reload();
    }, 1500);
  } catch (e) {
    logError('change-chainsecured-ownership', e);
    showStatus('dashboard-status', 'Ownership transfer failed: ' + formatError(e), 'error');
  }
}

/**
 * Open a modal asking for the new admin wallet address. Resolves with a
 * checksummed 0x address on Accept, or null on Cancel / invalid input.
 */
async function promptForNewAdminAddress() {
  const ethers = await loadEthersLocal();
  return new Promise((resolve) => {
    let resolved = false;
    const settle = (v) => {
      if (resolved) return;
      resolved = true;
      closeModal();
      resolve(v);
    };
    openModal(
      'Change account ownership',
      `<p class="modal-action-desc" style="margin-bottom:1rem;">Enter the Ethereum address of the wallet that should become the new admin for this ChainSecured account.</p>
       <div class="form-group">
         <label for="change-ownership-address-input">New admin wallet address</label>
         <input type="text" id="change-ownership-address-input" class="input" placeholder="0x…" autocomplete="off" spellcheck="false" autocapitalize="off" style="font-family:ui-monospace,'JetBrains Mono',monospace;" />
       </div>
       <div id="change-ownership-error" class="status error" style="display:none; margin-top:0.5rem;"></div>`,
      `<button type="button" class="btn btn-outline" id="change-ownership-cancel-btn">Cancel</button>
       <button type="button" class="btn btn-primary" id="change-ownership-accept-btn">Accept</button>`,
    );
    const input = document.getElementById('change-ownership-address-input');
    const err = document.getElementById('change-ownership-error');
    const accept = document.getElementById('change-ownership-accept-btn');
    const cancel = document.getElementById('change-ownership-cancel-btn');
    const tryAccept = () => {
      const raw = (input?.value || '').trim();
      if (!ethers.isAddress(raw)) {
        if (err) {
          err.textContent = 'Please enter a valid Ethereum address.';
          err.style.display = 'block';
        }
        input?.focus();
        return;
      }
      settle(ethers.getAddress(raw));
    };
    accept?.addEventListener('click', tryAccept);
    cancel?.addEventListener('click', () => settle(null));
    input?.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') { e.preventDefault(); tryAccept(); }
      if (e.key === 'Escape') { e.preventDefault(); settle(null); }
    });
    // If the user dismisses the modal via the X / overlay click, the existing
    // `initModalClose()` handler runs `closeModal()` directly without going
    // through `settle()` — observe that and resolve null.
    const overlay = document.getElementById('modal-overlay');
    const observer = new MutationObserver(() => {
      if (overlay && !overlay.classList.contains('is-open')) {
        observer.disconnect();
        settle(null);
      }
    });
    if (overlay) observer.observe(overlay, { attributes: true, attributeFilter: ['class'] });
    setTimeout(() => input?.focus(), 0);
  });
}

async function loadEthersLocal() {
  if (typeof globalThis !== 'undefined' && globalThis.ethers) return globalThis.ethers;
  const mod = await import(/* @vite-ignore */ 'https://cdn.jsdelivr.net/npm/ethers@6.13.0/dist/ethers.min.js');
  const e = mod.ethers ?? mod.default ?? mod;
  if (typeof globalThis !== 'undefined') globalThis.ethers = e;
  return e;
}

async function runPostConnectDriftCheck(client) {
  if (typeof client.checkAbiDrift !== 'function') return;
  const result = await client.checkAbiDrift();
  const banner = document.getElementById('abi-drift-banner');
  if (!banner) return;
  if (!result.ok) {
    banner.textContent = 'ABI drift detected — on-chain contract does not match this dashboard build. Writes are disabled. Reason: ' + result.reason;
    banner.style.display = '';
  } else {
    banner.style.display = 'none';
  }
}

function showNewAccountBanner(apiKey) {
  const banner = document.getElementById('new-account-banner');
  const dismissBtn = document.getElementById('new-account-dismiss-btn');
  if (!banner || !dismissBtn) return;
  // Rewrite the full body innerHTML rather than mutating in place — a prior
  // call to showChainSecuredBanner() in the same session leaves wallet-signing
  // copy in the body, and we'd otherwise display it above the API key row.
  const body = banner.querySelector('.new-account-banner-body');
  if (body) {
    body.innerHTML = `<strong>Account created.</strong> Save your API key now — it will not be shown again.
      <div class="new-account-key-row">
        <code id="new-account-key-text" class="new-account-key mono">${escapeHtml(apiKey)}</code>
        <button type="button" id="new-account-copy-btn" class="btn btn-sm btn-outline">Copy</button>
      </div>`;
  }
  banner.style.display = '';
  const freshCopy = document.getElementById('new-account-copy-btn');
  if (freshCopy) {
    freshCopy.onclick = async () => {
      const { copyToClipboard } = await import('./ui-utils.js');
      await copyToClipboard(apiKey, freshCopy);
    };
  }
  dismissBtn.onclick = () => { banner.style.display = 'none'; };
}

/**
 * ChainSecured post-creation success banner. Re-uses the `new-account-banner`
 * DOM when present; swaps the copy target from apiKey to wallet address and
 * removes the "save this key" phrasing (there is no key).
 */
function showChainSecuredBanner(walletAddress) {
  const banner = document.getElementById('new-account-banner');
  const keyEl = document.getElementById('new-account-key-text');
  const copyBtn = document.getElementById('new-account-copy-btn');
  const dismissBtn = document.getElementById('new-account-dismiss-btn');
  if (!banner || !keyEl || !copyBtn || !dismissBtn) return;
  const body = banner.querySelector('.new-account-banner-body');
  if (body) {
    body.innerHTML = `<strong>Account created.</strong> Connected wallet <code class="mono">${escapeHtml(walletAddress)}</code> is the admin. No API key to copy \u2014 your wallet signs all writes.
      <div class="new-account-key-row">
        <code id="new-account-key-text" class="new-account-key mono">${escapeHtml(walletAddress)}</code>
        <button type="button" id="new-account-copy-btn" class="btn btn-sm btn-outline">Copy</button>
      </div>`;
  }
  banner.style.display = '';
  const freshCopy = document.getElementById('new-account-copy-btn');
  if (freshCopy) {
    freshCopy.onclick = async () => {
      const { copyToClipboard } = await import('./ui-utils.js');
      await copyToClipboard(walletAddress, freshCopy);
    };
  }
  dismissBtn.onclick = () => { banner.style.display = 'none'; };
}
