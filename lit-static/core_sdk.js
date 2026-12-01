/**
 * Lit Node Simple API - JavaScript Core SDK
 *
 * Wrapper for the v1 API endpoints defined in lit-api-server.
 * Types match core/v1/models (request.rs, response.rs) and core/v1/endpoints.rs.
 * Routes are mounted at /core/v1/ (see src/main.rs).
 *
 * Modes:
 *  - 'api'       (default): every call goes through lit-api-server over HTTP.
 *  - 'sovereign'          : reads call the AccountConfig contract directly via
 *                           RPC (no server round-trip). Writes are submitted
 *                           as wallet-signed contract transactions once
 *                           `connectSigner(signer)` has been called; without a
 *                           signer, write methods throw.
 *
 * In sovereign mode the constructor requires `contractAddress` plus either
 * `rpcUrl` or a signer that carries its own provider (any ethers v6 signer
 * with `signer.provider` set). The dashboard typically calls
 * `getNodeChainConfig()` first and passes the values in.
 */

import { ACCOUNT_CONFIG_VIEW_ABI } from './account_config_view_abi.js';
import {
  ACCOUNT_CONFIG_FULL_ABI,
  ACCOUNT_CONFIG_ABI_VERSION,
  mergeDeployments,
  isAbiDriftDevOverrideEnabled,
} from './account_config_full_abi.js';
import { runContractWrite, TX_STATES } from './tx_lifecycle.js';
import { verifyAttestation, createPinnedFetch, TLS_PIN_MISMATCH, ATTESTED_ORIGINS, LEGACY_ORIGINS, LIT_API_URL } from './attestation.js';

export {
  verifyAttestation,
  AttestationError,
  ATTESTED_ORIGINS,
  LEGACY_ORIGINS,
  LIT_API_URL,
  LIT_STAGING_API_URL,
} from './attestation.js';

/** How long a successful attestation is used before a request refreshes it in the background. */
export const DEFAULT_ATTESTATION_TTL_MS = 10 * 60 * 1000;
/** Age past which a request waits for a new attestation instead of using the old one. */
export const DEFAULT_ATTESTATION_MAX_AGE_MS = 60 * 60 * 1000;
// Requests attempted when a connection presents a key the client has not verified.
const PIN_MISMATCH_ATTEMPTS = 4;
const warnedLegacyOrigins = new Set();

// Required prefix (top 96 bits, bytes12 "lit-wallet:1") of every new wallet
// derivation path. `registerWalletDerivation` rejects a never-registered path
// without it (#140). Must match `AppStorage.WALLET_PATH_TAG`.
export const WALLET_PATH_TAG_HEX = '6c69742d77616c6c65743a31';
const INVALID_WALLET_PATH_TAG = 'invalid wallet derivation path tag';

/** True when `derivationPath` (0x-hex or bigint) carries the wallet path tag. */
export function isTaggedWalletPath(derivationPath) {
  return BigInt(derivationPath).toString(16).padStart(64, '0').startsWith(WALLET_PATH_TAG_HEX);
}

/**
 * Mint a wallet and register it on-chain, re-minting once if the minted path
 * predates the wallet path tag. During a rollout a not-yet-upgraded node can
 * still hand out an untagged path; if the contract has been upgraded by the
 * time the client registers it, registration reverts with the tag error. The
 * wallet was never registered, so minting a fresh (tagged) one is safe.
 *
 * @param {() => Promise<{wallet_address: string, derivation_path: string}>} mint
 * @param {(minted: Object) => Promise<Object>} register
 */
export async function mintAndRegisterWallet(mint, register) {
  const minted = await mint();
  try {
    return { minted, ...(await register(minted)) };
  } catch (err) {
    const msg = `${err?.decoded ?? ''} ${err?.message ?? ''}`;
    const tagRejected = msg.includes(INVALID_WALLET_PATH_TAG) || err?.reverted === true;
    if (isTaggedWalletPath(minted.derivation_path) || !tagRejected) throw err;
    const reminted = await mint();
    if (!isTaggedWalletPath(reminted.derivation_path)) throw err;
    return { minted: reminted, ...(await register(reminted)) };
  }
}

// --- Request types (match core/v1/models/request.rs) ---

/**
 * @typedef {Object} NewAccountOptions
 * @property {string} accountName - Name for the account
 * @property {string} accountDescription - Description for the account
 * @property {string} [email] - Optional email address for Stripe billing
 */

/**
 * @typedef {Object} LitActionOptions
 * @property {string} apiKey - Hex-encoded API key (from getApiKey)
 * @property {string} code - Lit action JavaScript code
 * @property {Object} [jsParams] - Optional JSON params passed to the lit action
 */

/**
 * @typedef {Object} AddGroupOptions
 * @property {string} apiKey - Account API key
 * @property {string} groupName - Name of the group (Group.metadata.name in AccountConfig.sol)
 * @property {string} [groupDescription=''] - Description of the group (Group.metadata.description in AccountConfig.sol)
 * @property {string[]} [pkpIdsPermitted=[]] - PKP IDs permitted to use the group (AccountConfig.sol Group.pkpId)
 * @property {string[]} [cidHashesPermitted=[]] - Keccak256 hashes of permitted action IPFS CIDs (AccountConfig.sol Group.cidHash)
 */

/**
 * @typedef {Object} AddActionOptions
 * @property {string} apiKey - Account API key
 * @property {string} actionIpfsCid - IPFS CID for the action (keccak256-hashed on server)
 * @property {string} name - Name for the action (stored in contract actionMetadata)
 * @property {string} description - Description for the action
 */

/**
 * @typedef {Object} AddActionToGroupOptions
 * @property {string} apiKey - Account API key
 * @property {string} groupId - Group ID (decimal or hex string)
 * @property {string} actionIpfsCid - IPFS CID for the action (keccak256-hashed on server)
 */

/**
 * @typedef {Object} AddPkpToGroupOptions
 * @property {string} apiKey - Account API key
 * @property {string} groupId - Group ID (decimal or hex string)
 * @property {string} pkpId - PKP ID
 */

/**
 * @typedef {Object} RemovePkpFromGroupOptions
 * @property {string} apiKey - Account API key
 * @property {string} groupId - Group ID (decimal or hex string)
 * @property {string} pkpId - PKP ID (must match value used when adding)
 */

/**
 * @typedef {Object} AddUsageApiKeyOptions
 * @property {string} apiKey - Account API key
 * @property {string} name - Name
 * @property {string} description - Description
 * @property {boolean} [canCreateGroups=false] - Permission to create groups
 * @property {boolean} [canDeleteGroups=false] - Permission to delete groups
 * @property {boolean} [canCreatePkps=false] - Permission to create PKPs
 * @property {number[]} [manageIpfsIdsInGroups=[]] - Group IDs to grant manage-IPFS-IDs permission (explicit IDs only; 0 grants no management access)
 * @property {number[]} [addPkpToGroups=[]] - Group IDs to grant add-PKP permission (explicit IDs only; 0 grants no management access)
 * @property {number[]} [removePkpFromGroups=[]] - Group IDs to grant remove-PKP permission (explicit IDs only; 0 grants no management access)
 * @property {number[]} [executeInGroups=[]] - Group IDs to grant execute permission (0 = all groups)
 */

/**
 * @typedef {Object} UpdateUsageApiKeyOptions
 * @property {string} apiKey - Account API key
 * @property {string} usageApiKey - The existing usage API key to update, or its 0x-prefixed keccak256 hash (`api_key_hash` from listApiKeys)
 * @property {string} name - Name
 * @property {string} description - Description
 * @property {boolean} [canCreateGroups=false]
 * @property {boolean} [canDeleteGroups=false]
 * @property {boolean} [canCreatePkps=false]
 * @property {number[]} [manageIpfsIdsInGroups=[]]
 * @property {number[]} [addPkpToGroups=[]]
 * @property {number[]} [removePkpFromGroups=[]]
 * @property {number[]} [executeInGroups=[]]
 */

/**
 * @typedef {Object} RemoveUsageApiKeyOptions
 * @property {string} apiKey - Account API key
 * @property {string} usageApiKey - Usage API key to remove, or its 0x-prefixed keccak256 hash (`api_key_hash` from listApiKeys)
 */

/**
 * @typedef {Object} UpdateGroupOptions
 * @property {string} apiKey - Account API key
 * @property {string} groupId - Group ID (decimal or hex string)
 * @property {string} name - Group name
 * @property {string} description - Group description
 * @property {string[]} [pkpIdsPermitted=[]] - PKP IDs permitted to use the group
 * @property {string[]} [cidHashesPermitted=[]] - Keccak256 hashes of permitted action IPFS CIDs
 */

/**
 * @typedef {Object} DeleteActionOptions
 * @property {string} apiKey - Account API key
 * @property {string} hashedCid - Already-hashed CID for the action (0x-prefixed keccak256 hex string)
 */

/**
 * @typedef {Object} RemoveActionFromGroupOptions
 * @property {string} apiKey - Account API key
 * @property {string} groupId - Group ID (decimal or hex string)
 * @property {string} hashedCid - Already-hashed CID for the action (0x-prefixed keccak256 hex string)
 */

/**
 * @typedef {Object} UpdateActionMetadataOptions
 * @property {string} apiKey - Account API key
 * @property {string} hashedCid - Already-hashed CID for the action (0x-prefixed keccak256 hex string)
 * @property {string} name - Action name
 * @property {string} description - Action description
 */

/**
 * @typedef {Object} UpdateUsageApiKeyMetadataOptions
 * @property {string} apiKey - Account API key
 * @property {string} usageApiKey - Usage API key to update, or its 0x-prefixed keccak256 hash (`api_key_hash` from listApiKeys)
 * @property {string} name - Name
 * @property {string} description - Description
 */

/**
 * @typedef {Object} ListPageOptions
 * @property {string} apiKey - Account API key
 * @property {string} [pageNumber='0'] - Page number (0-based)
 * @property {string} [pageSize='10'] - Page size
 */

/**
 * @typedef {Object} ListPageWithGroupOptions
 * @property {string} apiKey - Account API key
 * @property {string} groupId - Group ID (decimal or hex string)
 * @property {string} [pageNumber='0'] - Page number (0-based)
 * @property {string} [pageSize='10'] - Page size
 */

/**
 * @typedef {Object} ListMetadataItem - One item from list_groups or list_actions
 * @property {string} id - ID (decimal string from contract)
 * @property {string} name - Name
 * @property {string} description - Description
 */

/**
 * @typedef {Object} WalletItem - One item from list_wallets or list_wallets_in_group (response.rs WalletItem)
 * @property {string} id - ID (hash as stored on chain)
 * @property {string} name - Name
 * @property {string} description - Description
 * @property {string} wallet_address - Wallet address (hex)
 */

/**
 * @typedef {Object} ApiKeyItem - One item from list_api_keys (response.rs ApiKeyItem)
 * @property {string} id - Auto-increment metadata ID (0x-prefixed hex)
 * @property {string} api_key_hash - keccak256 hash of the usage API key string (0x-prefixed hex, 66 chars)
 * @property {string} name - Name
 * @property {string} description - Description
 * @property {string} expiration - Expiration (unix timestamp string)
 * @property {number|string} balance - Balance (API: number; sovereign: exact uint256 decimal string)
 * @property {boolean} can_create_groups - Permission to create groups
 * @property {boolean} can_delete_groups - Permission to delete groups
 * @property {boolean} can_create_pkps - Permission to create PKPs
 * @property {number[]} can_manage_ipfs_ids_in_groups - Group IDs allowed to manage IPFS action CIDs (explicit IDs only; 0 grants no management access)
 * @property {number[]} can_add_pkp_to_groups - Group IDs allowed to add PKPs (explicit IDs only; 0 grants no management access)
 * @property {number[]} can_remove_pkp_from_groups - Group IDs allowed to remove PKPs (explicit IDs only; 0 grants no management access)
 * @property {number[]} can_execute_in_groups - Group IDs allowed to execute actions (0 = all groups)
 */

/**
 * @typedef {Object} NodeChainConfigResponse - Node chain config (response.rs NodeChainConfigResponse)
 * @property {string} chain_name - Chain name
 * @property {number} chain_id - Chain ID
 * @property {boolean} is_evm - Whether the chain is EVM
 * @property {boolean} testnet - Whether the chain is a testnet
 * @property {string} token - Native token symbol
 * @property {string} [rpc_url] - RPC URL (filled in from the known-chain map when omitted by the API)
 * @property {string} contract_address - AccountConfig contract address
 */

// --- Response types (match core/v1/models/response.rs) ---

/**
 * @typedef {Object} NewAccountResponse
 * @property {string} api_key - Generated API key for the new account
 * @property {string} wallet_address - Wallet address for the new account
 */

/**
 * @typedef {Object} CreateWalletResponse
 * @property {string} wallet_address - Created wallet address
 */

/**
 * @typedef {Object} LitActionResponse - Lit action execution result (single response from /lit_action)
 * @property {*} response - Action response payload
 * @property {string} logs - Action logs
 * @property {boolean} has_error - Whether the action reported an error
 */

/**
 * @typedef {Object} AccountOpResponse - Response for account config operations (add_group, add_pkp_to_group, etc.)
 * @property {boolean} success
 */

/**
 * @typedef {Object} AddUsageApiKeyResponse - Response for add_usage_api_key (response.rs AddUsageApiKeyResponse)
 * @property {boolean} success
 * @property {string} usage_api_key - The newly created usage API key (returned only once)
 */

/**
 * Extract error message from API error response body. Handles { error }, { message }, or tuple-style [string].
 * @param {string} text - Raw response text
 * @returns {string|null} Extracted message or null
 */
function getErrorMessageFromBody(text) {
  if (!text || !text.trim()) return null;
  try {
    const body = JSON.parse(text);
    if (!body) return null;
    if (typeof body.error === 'string' && body.error.length > 0) return body.error;
    if (typeof body.message === 'string' && body.message.length > 0) return body.message;
    if (Array.isArray(body) && body.length === 1 && typeof body[0] === 'string') return body[0];
    if (typeof body === 'string') return body;
    return null;
  } catch (_) {
    return null;
  }
}

/**
 * Parse a fetch Response: on success return JSON body; on error throw with server message in body when present.
 * API error responses include a message in the body (e.g. { error: string } or { message: string }).
 * @param {Response} res - fetch Response
 * @param {string} context - Label for the request (e.g. "get_api_key")
 * @returns {Promise<any>} Parsed JSON body on success
 * @throws {Error} With server error message when res.ok is false (body message included when present)
 */
/**
 * Build headers with API key for endpoints that require authentication.
 * Sends X-Api-Key header (server also accepts Authorization: Bearer <key>).
 * @param {string} apiKey - Account or usage API key
 * @param {Object} [extra={}] - Additional headers (e.g. { 'Content-Type': 'application/json' })
 * @returns {Object} Headers object for fetch
 */
function headersWithApiKey(apiKey, extra = {}) {
  return {
    'X-Api-Key': apiKey,
    ...extra,
  };
}

async function parseResponse(res, context) {
  const text = await res.text();
  if (!res.ok) {
    const bodyMessage = getErrorMessageFromBody(text);
    const message = bodyMessage
      ? `${context}: ${bodyMessage}`
      : `${context}: ${res.status} ${res.statusText}`;
    const err = new Error(message);
    // Surface the HTTP status so callers can react to auth failures (401/400)
    // distinctly from network/5xx without parsing the message string.
    err.status = res.status;
    throw err;
  }
  try {
    return text ? JSON.parse(text) : null;
  } catch (_) {
    throw new Error(`${context}: invalid JSON response`);
  }
}

// The dashboard and monitor support anvil for local dev and Base for everything else.
const KNOWN_RPC_URLS = {
  31337: 'http://127.0.0.1:8545',
  8453: 'https://mainnet.base.org',
  84532: 'https://sepolia.base.org',
};

/**
 * Look up the public RPC URL for a known chain ID.
 * @param {number|string} chainId - EVM chain ID
 * @returns {string|null} RPC URL, or null if the chain is unknown
 */
export function rpcUrlForChainId(chainId) {
  if (chainId == null || chainId === '') return null;
  return KNOWN_RPC_URLS[Number(chainId)] ?? null;
}

// --- ChainSecured EIP-712 envelope (CPL-286) ---
//
// All four ChainSecured signing flows share a single typed-data shape:
// `{ address, issuedAt }` under a `(name, version, chainId)` domain. The
// `primaryType` distinguishes the flow and is what the wallet UI labels
// for the user — replacing the SIWE-lite plaintext envelope where a
// phishing dApp could hide the `Purpose:` line in a long string.
//
// Server-side schema lives in `lit-api-server/src/core/eip712.rs`. Field
// names, types, and ORDER must match exactly: the EIP-712 type hash is
// derived from declared order, so any reordering produces a different
// digest and the server's `validate_type_schema` rejects it.
const CHAINSECURED_DOMAIN_NAME = 'Lit ChainSecured';
const CHAINSECURED_DOMAIN_VERSION = '1';

export const PRIMARY_TYPE_CREATE_WALLET = 'CreateWallet';
export const PRIMARY_TYPE_CONVERT_ACCOUNT = 'ConvertAccount';
export const PRIMARY_TYPE_ADD_USAGE_API_KEY = 'AddUsageApiKey';
export const PRIMARY_TYPE_BILLING_AUTH = 'BillingAuth';
/**
 * Long-lived billing session (server: lit-billing-core/src/billing_session.rs).
 * The wallet signs once to delegate to a throwaway session key; each request
 * then carries a fresh `personal_sign` from that key. Valid for
 * BILLING_SESSION_MAX_AGE_SECONDS from `issuedAt`, so a multisig has days to
 * collect signatures.
 */
export const PRIMARY_TYPE_BILLING_SESSION = 'BillingSession';
export const BILLING_SESSION_MAX_AGE_SECONDS = 14 * 24 * 60 * 60;

/**
 * Build the canonical EIP-712 typed data the server expects for a
 * ChainSecured flow. Returns the full TypedData JSON (with EIP712Domain in
 * `types`) ready to POST to the server. The same object is used to derive
 * the wallet `signTypedData` arguments — keeping a single source of truth
 * means the bytes the user sees in the wallet popup are bit-identical to
 * what the server hashes.
 */
export function buildChainSecuredTypedData({ primaryType, address, chainId, issuedAt }) {
  return {
    types: {
      EIP712Domain: [
        { name: 'name', type: 'string' },
        { name: 'version', type: 'string' },
        { name: 'chainId', type: 'uint256' },
      ],
      [primaryType]: [
        { name: 'address', type: 'address' },
        { name: 'issuedAt', type: 'uint256' },
      ],
    },
    primaryType,
    domain: {
      name: CHAINSECURED_DOMAIN_NAME,
      version: CHAINSECURED_DOMAIN_VERSION,
      chainId: String(chainId),
    },
    message: {
      address,
      issuedAt: String(issuedAt),
    },
  };
}

/**
 * Canonical `BillingSession` typed data. Field order is part of the EIP-712
 * type hash and must match the server's schema exactly.
 */
export function buildBillingSessionTypedData({ address, sessionKey, chainId, issuedAt }) {
  return {
    types: {
      EIP712Domain: [
        { name: 'name', type: 'string' },
        { name: 'version', type: 'string' },
        { name: 'chainId', type: 'uint256' },
      ],
      [PRIMARY_TYPE_BILLING_SESSION]: [
        { name: 'address', type: 'address' },
        { name: 'sessionKey', type: 'address' },
        { name: 'issuedAt', type: 'uint256' },
      ],
    },
    primaryType: PRIMARY_TYPE_BILLING_SESSION,
    domain: {
      name: CHAINSECURED_DOMAIN_NAME,
      version: CHAINSECURED_DOMAIN_VERSION,
      chainId: String(chainId),
    },
    message: {
      address,
      sessionKey,
      issuedAt: String(issuedAt),
    },
  };
}

/**
 * The text a session key signs for one billing request. Must match
 * `session_proof_message` in lit-billing-core/src/billing_session.rs.
 * `sessionKey` must be EIP-55 checksummed.
 */
export function billingSessionProofMessage(sessionKey, timestamp) {
  return `Lit ChainSecured billing request\nSession key: ${sessionKey}\nTimestamp: ${timestamp}`;
}

/**
 * Sign canonical typed data with `signer` (any ethers v6 Signer). ethers
 * strips `EIP712Domain` from the `types` arg automatically, so we pass the
 * payload-only types and let it handle the rest.
 *
 * @returns {Promise<{typed_data: object, signature: string}>}
 */
export async function signChainSecuredTypedData(signer, typedData) {
  const { primaryType, domain, message } = typedData;
  const payloadTypes = { [primaryType]: typedData.types[primaryType] };
  const signature = await signer.signTypedData(domain, payloadTypes, message);
  return { typed_data: typedData, signature };
}

const ETHERS_CDN_URL = 'https://cdn.jsdelivr.net/npm/ethers@6.13.0/dist/ethers.min.js';

let _ethersPromise = null;
/**
 * Lazily load ethers v6 from CDN (once per page). Returns the ethers module.
 * Works in the dashboard and monitor without adding a build step. In environments
 * where ethers is already a global (e.g. when bundled alongside the SDK), it
 * resolves to that instance.
 */
async function loadEthers() {
  if (typeof globalThis !== 'undefined' && globalThis.ethers) return globalThis.ethers;
  if (!_ethersPromise) {
    _ethersPromise = import(/* @vite-ignore */ ETHERS_CDN_URL).then((mod) => {
      const e = mod.ethers ?? mod.default ?? mod;
      if (typeof globalThis !== 'undefined') globalThis.ethers = e;
      return e;
    });
  }
  return _ethersPromise;
}

/**
 * The on-chain hash of a usage API key argument, which may be the key itself
 * or its keccak256 hash. listApiKeys returns only the hash (`api_key_hash`), so
 * the hash is all the dashboard has for a key it loaded from chain, such as a
 * key a previous admin issued. A 0x-prefixed 32-byte hex string is already the
 * hash; anything else is a key and gets hashed. That is the shape test of the
 * server's usage_api_key_to_hash (lit-api-server/src/utils/parse_with_hash.rs),
 * except that the server trims surrounding whitespace first and this does not:
 * the argument is used exactly as given, as raw keys always were. Issued keys
 * never have that shape: addUsageApiKey mints 'lk_' + hex and the server
 * issues 44-character base64 keys.
 */
function usageApiKeyHash(ethers, usageApiKey) {
  if (typeof usageApiKey === 'string' && /^0x[0-9a-fA-F]{64}$/.test(usageApiKey)) {
    return usageApiKey;
  }
  return ethers.keccak256(ethers.toUtf8Bytes(usageApiKey));
}

export class LitNodeSimpleApiClient {
  /**
   * @param {Object} options
   * @param {string} [options.baseUrl=LIT_API_URL] - Base URL of the API. Defaults to the production Lit API, which is attested before use; pass `http://localhost:8000` for a local server
   * @param {'api'|'sovereign'} [options.mode='api'] - Read-path mode. See module docblock.
   * @param {string} [options.rpcUrl] - RPC URL fallback for sovereign reads when no signer-with-provider is attached. Required for sovereign mode unless `signer` (or a later `connectSigner()` call) supplies a provider.
   * @param {string} [options.contractAddress] - AccountConfig contract address. Required when mode === 'sovereign'.
   * @param {number} [options.chainId] - Expected chain ID. Used for drift pinning + wallet chain guard. Optional; auto-detected from RPC when omitted.
   * @param {Object} [options.deployments] - Optional override map `{ "<chainId>:<address>": { runtimeBytecodeKeccak } }` for drift pinning.
   * @param {import('ethers').Signer} [options.signer] - Pre-connected signer for sovereign writes. May be set later via connectSigner(). When the signer carries its own provider (e.g. ethers.BrowserProvider), reads use it instead of `rpcUrl` (CPL-283).
   * @param {boolean|Object} [options.attestation] - TEE attestation of the API origin before any request is sent to it.
   *   Omitted: verified when `baseUrl` is one of `ATTESTED_ORIGINS`, not otherwise.
   *   `false`: never verified. `true` or an object: always verified; the object takes the
   *   `verifyAttestation` options (`appId`, `kmsContract`, `rpcUrls`, `tlsBinding`, ...) plus
   *   `ttlMs` (default `DEFAULT_ATTESTATION_TTL_MS`), `maxAgeMs` (default
   *   `DEFAULT_ATTESTATION_MAX_AGE_MS`) and `onVerified(result)`. Only the first
   *   request waits for verification; later ones refresh it in the background.
   *   A failed verification rejects the request with an `AttestationError`; nothing is sent.
   */
  constructor({ baseUrl = LIT_API_URL, mode = 'api', rpcUrl, contractAddress, chainId, deployments, signer, adminHashOverride, attestation } = {}) {
    if (typeof baseUrl !== 'string') {
      throw new Error(
        `LitNodeSimpleApiClient: baseUrl must be a string, got ${typeof baseUrl} (${JSON.stringify(baseUrl)})`,
      );
    }
    const base = baseUrl.replace(/\/$/, '');
    // In a browser a relative or scheme-relative base ("//host") still names a
    // real origin, and it must be attested like any other. Resolve it once,
    // against the same base the platform's `fetch` uses (the document's, which
    // a <base> element can point at another origin), and send requests to that
    // absolute URL, so the origin attested is the origin that gets the request.
    let origin = null;
    let apiBase = `${base}/core/v1`;
    try {
      let resolved;
      try {
        resolved = new URL(apiBase);
      } catch {
        resolved = new URL(apiBase, globalThis.document?.baseURI ?? globalThis.location?.href);
        apiBase = resolved.href;
      }
      if (resolved.protocol === 'https:' || resolved.protocol === 'http:') origin = resolved.origin;
    } catch {
      // Not a URL this runtime can resolve; requests to it will fail anyway.
    }
    this.baseUrl = apiBase;
    this.origin = origin;
    if (attestation !== undefined && typeof attestation !== 'boolean' && (attestation === null || typeof attestation !== 'object')) {
      throw new Error('LitNodeSimpleApiClient: attestation must be a boolean or an options object');
    }
    const attest = attestation === undefined ? Boolean(origin && ATTESTED_ORIGINS[origin]) : attestation !== false;
    const { ttlMs = DEFAULT_ATTESTATION_TTL_MS, maxAgeMs = DEFAULT_ATTESTATION_MAX_AGE_MS, onVerified, ...attestationOptions } =
      attestation && typeof attestation === 'object' ? attestation : {};
    this._attestation = attest ? { options: attestationOptions, ttlMs, maxAgeMs, onVerified, result: null, pending: null } : null;
    if (origin && LEGACY_ORIGINS[origin] && !warnedLegacyOrigins.has(origin)) {
      warnedLegacyOrigins.add(origin);
      console.warn(
        `[lit] ${origin} is being retired. Switch baseUrl to ${LEGACY_ORIGINS[origin]}, which this SDK verifies by TEE attestation. See https://developer.litprotocol.com/management/api_direct`,
      );
    }
    this.mode = mode;
    this.rpcUrl = rpcUrl ?? null;
    this.contractAddress = contractAddress ?? null;
    this.chainId = chainId ?? null;
    this.deployments = mergeDeployments(deployments);
    this.signer = signer ?? null;
    // ChainSecured-mode read provider. Populated from `signer.provider` when
    // a wallet signer is attached (CPL-283), so reads route through the
    // wallet's RPC instead of `this.rpcUrl`. Falls back to a JsonRpcProvider
    // built from `this.rpcUrl` when no wallet is connected yet.
    this.provider = signer?.provider ?? null;
    // When set (e.g. ChainSecured login: keccak256(abi.encodePacked(address))),
    // `_adminHash(apiKey)` returns this and ignores the apiKey argument.
    // Leave null for API-mode and legacy sovereign API-key sessions, which
    // still derive the identity hash from the api key string itself.
    this.adminHashOverride = adminHashOverride ?? null;
    this._viewContractPromise = null;
    this._writeContract = null;
    this._driftCheckPromise = null;

    if (mode === 'sovereign' && !contractAddress) {
      throw new Error('LitNodeSimpleApiClient: sovereign mode requires contractAddress');
    }
    if (mode === 'sovereign' && !rpcUrl && !this.provider) {
      throw new Error(
        'LitNodeSimpleApiClient: sovereign mode requires rpcUrl, or a signer whose provider can be used for reads',
      );
    }
  }

  /**
   * The last successful attestation of the API origin, or null when none has
   * run yet or attestation is off.
   * @returns {import('./attestation.js').AttestationResult|null}
   */
  get attestation() {
    return this._attestation?.result ?? null;
  }

  /**
   * Verify the API origin now, replacing any cached result. Requests do this
   * themselves when needed; call it to verify eagerly or to read the result.
   * @param {Object} [options] - `verifyAttestation` options for this call.
   * @returns {Promise<import('./attestation.js').AttestationResult>}
   */
  async verifyAttestation(options = {}) {
    if (!this.origin) throw new Error('LitNodeSimpleApiClient: baseUrl has no origin to attest');
    const state = this._attestation;
    // Only a verification under the client's own policy may stand in for it. A
    // one-off check with other options (say, TLS binding off for a diagnostic)
    // returns its result and leaves the client's attestation alone.
    const ownPolicy = Object.keys(options).length === 0;
    // After a connection was refused for its key, verify the VM holding it.
    const aim = state && ownPolicy && state.aimTlsKeySha256 ? { aimTlsKeySha256: state.aimTlsKeySha256 } : {};
    if (state && ownPolicy) state.aimTlsKeySha256 = null;
    try {
      const result = await verifyAttestation(this.origin, { ...(state?.options ?? {}), ...aim, ...options });
      if (state && ownPolicy) {
        state.result = result;
        if (result.tlsKeySha256) (state.keys ??= new Map()).set(result.tlsKeySha256, result.verifiedAt);
        state.onVerified?.(result);
      }
      return result;
    } catch (error) {
      // The origin no longer verifies under the client's policy: stop using
      // what was learned before.
      if (state && ownPolicy && !this._stillAttested(error)) {
        state.result = null;
        state.keys?.clear();
      }
      throw error;
    }
  }

  /**
   * Whether a failed verification leaves the attestation the client holds in
   * use. Only when the endpoint was too busy to answer: that says nothing
   * about the VM, so what was verified stands until it is `maxAgeMs` old. Any
   * other failure drops it.
   */
  _stillAttested(error) {
    const state = this._attestation;
    return error?.code === 'endpoint_busy' && !!state?.result && Date.now() - state.result.verifiedAt < state.maxAgeMs;
  }

  /**
   * Resolves with a usable attestation of the API origin (null when
   * attestation is off). The caller sends its request on the result returned
   * here, never on whatever the client holds a moment later: a refresh that
   * fails in between must not downgrade a request already under way. Only a client
   * with none (its first request, or after a failed or long-overdue refresh)
   * waits here; concurrent callers share one verification.
   *
   * Past `ttlMs` the attestation is refreshed in the background and requests
   * keep going on the existing one, so verification adds nothing to the
   * request path. If that refresh fails the attestation is dropped, and the
   * next request verifies first and fails if it cannot. The exception is a
   * refresh that could not run because the endpoint was busy: the attestation
   * stays in use, and each later request starts another refresh, until
   * `maxAgeMs`.
   */
  async _ensureAttested() {
    const state = this._attestation;
    if (!state) return null;
    const current = state.result;
    const age = current ? Date.now() - current.verifiedAt : Infinity;
    if (age < state.ttlMs) return current;
    if (!state.pending) {
      state.pending = this.verifyAttestation()
        .catch((error) => {
          if (!this._stillAttested(error)) state.result = null;
          throw error;
        })
        .finally(() => {
          state.pending = null;
        });
      // A background refresh has no caller to report to; the failure surfaces
      // on the next request, which finds no attestation and verifies again.
      state.pending.catch(() => {});
    }
    if (age < state.maxAgeMs) return current;
    return state.pending;
  }

  /**
   * The transport for an attestation from `_ensureAttested`. When TLS binding
   * was verified (Node.js), every connection is pinned to an attested key, so
   * a request can only reach a VM that was verified. Otherwise the platform
   * `fetch`.
   *
   * While a deployment cuts over, two VMs serve the hostname, each with its
   * own key, and a connection reaches either. So the pin is every key this
   * client verified within `maxAgeMs`, not only the latest.
   */
  async _transport(result) {
    const state = this._attestation;
    if (!state) return (url, init) => globalThis.fetch(url, init);
    if (!result) throw new Error('LitNodeSimpleApiClient: no attestation for this request');
    const key = result.tlsKeySha256;
    // A redirect would carry the API key to an origin nobody verified.
    if (!key) return (url, init) => globalThis.fetch(url, { ...init, redirect: 'error' });
    const keys = new Set([key]);
    for (const [other, verifiedAt] of state.keys ?? []) {
      if (Date.now() - verifiedAt < state.maxAgeMs) keys.add(other);
      else state.keys.delete(other);
    }
    const id = [...keys].sort().join(',');
    if (state.pinned?.key !== id) {
      state.pinned = { key: id, fetch: await createPinnedFetch([...keys], { tls: state.options.tls }) };
    }
    return state.pinned.fetch;
  }

  /** Every HTTP API call goes through here so nothing reaches an unverified origin. */
  async _fetch(url, init) {
    for (let attempt = 1; ; attempt++) {
      const attested = await this._ensureAttested();
      try {
        return await (await this._transport(attested))(url, init);
      } catch (error) {
        // The VM renewed its certificate with a new key, or another instance
        // serves the hostname too. Nothing was sent. Verify the VM that holds
        // the presented key and retry: its key joins the pin if it verifies.
        if (error?.code !== TLS_PIN_MISMATCH || attempt >= PIN_MISMATCH_ATTEMPTS) throw error;
        if (this._attestation.result === attested) {
          this._attestation.result = null;
          this._attestation.aimTlsKeySha256 = error.tlsKeySha256 ?? null;
        }
      }
    }
  }

  /**
   * Attach a signer to this client for sovereign-mode writes. Must be called
   * (or passed via constructor) before any write method in sovereign mode.
   * @param {import('ethers').Signer} signer - ethers v6 Signer
   */
  connectSigner(signer) {
    const nextProvider = signer?.provider ?? null;
    const providerChanged = nextProvider !== this.provider;
    this.signer = signer;
    this._writeContract = null;
    // Adopt the wallet's provider for reads (CPL-283), or fall back to the
    // `rpcUrl` JsonRpcProvider when the new signer has none / signer is null.
    // Reset cached read artifacts on any provider change so the next read
    // rebinds rather than keeping the previous wallet's provider.
    if (providerChanged) {
      this.provider = nextProvider;
      this._viewContractPromise = null;
      this._driftCheckPromise = null;
    }
  }

  /**
   * Throws unless sovereign mode is set up with a usable signer.
   */
  _assertSovereignWriteReady() {
    if (this.mode !== 'sovereign') {
      throw new Error('_assertSovereignWriteReady called outside sovereign mode');
    }
    if (!this.signer) {
      throw new Error(
        'LitNodeSimpleApiClient: sovereign write requires a connected signer. Call connectSigner(signer) first.',
      );
    }
  }

  /**
   * Verify on-chain bytecode matches the pinned hash for (chainId, address).
   * Hard-blocks sovereign writes on mismatch. Runs once per client instance;
   * cached promise is reused for subsequent calls.
   *
   * Fail-closed: if no entry exists for (chainId, address), hard-block sovereign
   * writes unless LIT_ACCOUNT_CONFIG_ALLOW_UNPINNED_DEPLOYMENTS is set (dev-only).
   * Operators MUST populate ACCOUNT_CONFIG_DEPLOYMENTS or pass `deployments`.
   */
  async _verifyAbiIntegrity() {
    if (this.mode !== 'sovereign') return;
    if (!this._driftCheckPromise) {
      this._driftCheckPromise = (async () => {
        const ethers = await loadEthers();
        const provider = this.provider ?? new ethers.JsonRpcProvider(this.rpcUrl);
        const [code, network] = await Promise.all([
          provider.getCode(this.contractAddress),
          provider.getNetwork(),
        ]);
        const chainId = Number(network.chainId);
        if (this.chainId == null) this.chainId = chainId;
        if (!code || code === '0x') {
          throw new Error(
            `ABI drift check: no contract code at ${this.contractAddress} on chain ${chainId}. Aborting sovereign writes.`,
          );
        }
        const liveHash = ethers.keccak256(code).toLowerCase();
        const key = `${chainId}:${this.contractAddress.toLowerCase()}`;
        const pinned = this.deployments[key];
        if (!pinned) {
          if (!isAbiDriftDevOverrideEnabled()) {
            throw new Error(
              `ABI drift check: no pinned entry for ${key}. Add one to ACCOUNT_CONFIG_DEPLOYMENTS or pass 'deployments' option. To run against an unpinned deployment (dev only), set window.LIT_ACCOUNT_CONFIG_ALLOW_UNPINNED_DEPLOYMENTS = true. (ABI version: ${ACCOUNT_CONFIG_ABI_VERSION})`,
            );
          }
          console.warn(
            `[LitNodeSimpleApiClient] ABI drift check SKIPPED (dev override): no pinned entry for ${key}. (ABI version: ${ACCOUNT_CONFIG_ABI_VERSION})`,
          );
          return;
        }
        if (pinned.runtimeBytecodeKeccak === null) {
          // Explicit dev-only opt-out.
          return;
        }
        if (pinned.runtimeBytecodeKeccak.toLowerCase() !== liveHash) {
          throw new Error(
            `ABI drift detected for ${key}: live bytecode hash ${liveHash} != pinned ${pinned.runtimeBytecodeKeccak.toLowerCase()}. Dashboard must be redeployed with a matching ABI bundle. (ABI version: ${ACCOUNT_CONFIG_ABI_VERSION})`,
          );
        }
      })().catch((err) => {
        // Surface the error on every retry (don't cache the failure forever).
        this._driftCheckPromise = null;
        throw err;
      });
    }
    return this._driftCheckPromise;
  }

  /**
   * Lazily build (and cache) a writeable ethers.Contract bound to the full
   * ABI + connected signer. Runs the ABI drift check on first construction.
   * @returns {Promise<Object>} ethers.Contract
   */
  async _getWriteContract() {
    this._assertSovereignWriteReady();
    if (!this._writeContract) {
      await this._verifyAbiIntegrity();
      const ethers = await loadEthers();
      this._writeContract = new ethers.Contract(this.contractAddress, ACCOUNT_CONFIG_FULL_ABI, this.signer);
    }
    return this._writeContract;
  }

  /**
   * Lazily build (and cache) a read-only ethers.Contract instance bound to the
   * AccountConfig address. Uses the view-only ABI subset.
   * @returns {Promise<Object>} ethers.Contract
   */
  async _getViewContract() {
    if (this.mode !== 'sovereign') {
      throw new Error('_getViewContract called outside sovereign mode');
    }
    if (!this._viewContractPromise) {
      this._viewContractPromise = (async () => {
        const ethers = await loadEthers();
        const provider = this.provider ?? new ethers.JsonRpcProvider(this.rpcUrl);
        return new ethers.Contract(this.contractAddress, ACCOUNT_CONFIG_VIEW_ABI, provider);
      })();
    }
    return this._viewContractPromise;
  }

  /**
   * Keccak256 hash of an API key string, as uint256 — matches server-side
   * `api_key_hash` in lit-api-server/src/utils/parse_with_hash.rs.
   * @param {string} apiKey
   * @returns {Promise<string>} 0x-prefixed 32-byte hex, passable as uint256.
   */
  async _apiKeyHash(apiKey) {
    const ethers = await loadEthers();
    return ethers.keccak256(ethers.toUtf8Bytes(apiKey));
  }

  /**
   * Resolve the 32-byte `apiKeyHash` used as the account identity on-chain.
   * ChainSecured sessions set `adminHashOverride = keccak256(abi.encodePacked(address))`
   * at login; API-key sessions (API mode or legacy sovereign) leave it null
   * and this falls through to `_apiKeyHash(apiKey)`.
   *
   * IMPORTANT: only call this at identity sites (the "whose account is it"
   * hash). Content hashes for actionIpfsCid and pkp addresses must keep
   * calling `_apiKeyHash(value)` directly so the override does not corrupt
   * them.
   *
   * @param {string} apiKey - apiKey string; may be empty for ChainSecured sessions.
   * @returns {Promise<string>} 0x-prefixed 32-byte hex.
   */
  async _adminHash(apiKey) {
    if (this.adminHashOverride) return this.adminHashOverride;
    return this._apiKeyHash(apiKey);
  }

  /**
   * POST /core/v1/new_account
   * Creates a new account; server generates API key and wallet. Returns api_key and wallet_address.
   * @param {NewAccountOptions} options
   * @returns {Promise<NewAccountResponse>}
   */
  async newAccount({ accountName, accountDescription, email }) {
    const body = {
      account_name: accountName,
      account_description: accountDescription ?? '',
    };
    if (email) body.email = email;
    const res = await this._fetch(`${this.baseUrl}/new_account`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'new_account');
  }

  /**
   * Contract: WritesFacet.newChainSecuredAccount(string, string).
   * Creates a ChainSecured (unmanaged, wallet-signed) account. The connected
   * signer address IS the admin; on-chain, apiKeyHash = keccak256(abi.encodePacked(msg.sender)).
   *
   * Sovereign mode only. Requires a connected signer + the chain drift check
   * to pass. Reverts on collision (existing account for this wallet).
   *
   * @param {Object} options
   * @param {string} options.accountName
   * @param {string} options.accountDescription
   * @param {Object} [options.sovereignLifecycle] - injected by the dashboard Proxy
   * @returns {Promise<{wallet_address: string, api_key_hash: string, transaction_hash: string}>}
   */
  async newChainSecuredAccount({ accountName, accountDescription, sovereignLifecycle } = {}) {
    if (this.mode !== 'sovereign') {
      throw new Error('newChainSecuredAccount requires sovereign mode');
    }
    const contract = await this._getWriteContract();
    const ethers = await loadEthers();
    const signerAddress = await this.signer.getAddress();
    const apiKeyHash = ethers.solidityPackedKeccak256(['address'], [signerAddress]);
    try {
      const { txHash } = await runContractWrite({
        contract, method: 'newChainSecuredAccount',
        args: [accountName ?? '', accountDescription ?? ''],
        ...(sovereignLifecycle ?? {}),
      });
      return { wallet_address: signerAddress, api_key_hash: apiKeyHash, transaction_hash: txHash };
    } catch (err) {
      const msg = err?.decoded || err?.message || '';
      if (msg.includes('AccountAlreadyExists')) {
        const friendly = new Error(
          'An account already exists for this wallet address. Connect a different wallet or log in with your existing account.',
        );
        friendly.cause = err;
        friendly.accountAlreadyExists = true;
        throw friendly;
      }
      throw err;
    }
  }

  /**
   * On-chain `WritesFacet.transferChainSecuredAccountOwnership` — reassign the
   * admin wallet of a ChainSecured account to a different address. The current
   * admin signs the transaction directly with their wallet (no api_payer
   * involvement). After this call resolves the connected signer is no longer
   * authorized for the account.
   *
   * Sovereign mode only.
   *
   * @param {Object} options
   * @param {string} options.newAdminWalletAddress - 0x-prefixed Ethereum address.
   * @param {Object} [options.sovereignLifecycle]  - injected by the dashboard Proxy.
   * @returns {Promise<{previous_admin: string, new_admin: string, transaction_hash: string}>}
   */
  async transferChainSecuredAccountOwnership({ newAdminWalletAddress, sovereignLifecycle } = {}) {
    if (this.mode !== 'sovereign') {
      throw new Error('transferChainSecuredAccountOwnership requires sovereign mode');
    }
    const ethers = await loadEthers();
    if (!newAdminWalletAddress || !ethers.isAddress(newAdminWalletAddress)) {
      throw new Error('transferChainSecuredAccountOwnership: newAdminWalletAddress must be a valid Ethereum address');
    }
    const checksummed = ethers.getAddress(newAdminWalletAddress);
    const contract = await this._getWriteContract();
    const previousAdmin = await this.signer.getAddress();
    // Identity hash for the *current* admin — the contract resolves this to
    // the master apiKeyHash via allApiKeyHashesToMaster, so this works whether
    // the account was originally created via newChainSecuredAccount or arrived
    // here through a prior conversion/transfer.
    const apiKeyHash = await this._adminHash('');
    const { txHash } = await runContractWrite({
      contract, method: 'transferChainSecuredAccountOwnership',
      args: [apiKeyHash, checksummed],
      ...(sovereignLifecycle ?? {}),
    });
    return { previous_admin: previousAdmin, new_admin: checksummed, transaction_hash: txHash };
  }

  /**
   * POST /core/v1/convert_to_chain_secured_account
   * Hand the account's admin role over to a user-controlled wallet and flip
   * `managed` from true to false. The user proves wallet ownership with an
   * EIP-712 typed-data signature (`primaryType: "ConvertAccount"`, same
   * canonical envelope as create_wallet_with_signature). The api_payer
   * signs the on-chain `convertToChainSecuredAccount` call.
   *
   * API mode only. Irreversible: the contract reverts if the account is
   * already ChainSecured.
   *
   * @param {Object} options
   * @param {string} options.apiKey       - existing API key (admin authority).
   * @param {Object} options.signer       - ethers Signer for the new admin wallet.
   * @param {number} [options.chainId]    - expected chain id; defaults to this.chainId.
   * @returns {Promise<{wallet_address: string, api_key_hash: string}>}
   */
  async convertToChainSecuredAccount({ apiKey, signer, chainId } = {}) {
    if (this.mode !== 'api') {
      throw new Error('convertToChainSecuredAccount requires api mode');
    }
    if (!apiKey) throw new Error('convertToChainSecuredAccount requires apiKey');
    if (!signer) throw new Error('convertToChainSecuredAccount requires a connected signer');
    const newAdminAddress = await signer.getAddress();
    const targetChainId = chainId ?? this.chainId;
    if (targetChainId == null) {
      throw new Error('convertToChainSecuredAccount: chainId is unknown — call getNodeChainConfig first');
    }
    const issuedAt = Math.floor(Date.now() / 1000);
    // EIP-712 typed data — the wallet UI surfaces `primaryType: ConvertAccount`
    // and the (address, issuedAt) fields by name, so a phishing dApp can't
    // disguise the request as a generic message and replay it against the
    // secret-emitting endpoints (CPL-286). primaryType is part of the type
    // hash, so the server rejects cross-flow replay at the digest level.
    const typedData = buildChainSecuredTypedData({
      primaryType: PRIMARY_TYPE_CONVERT_ACCOUNT,
      address: newAdminAddress,
      chainId: targetChainId,
      issuedAt,
    });
    const { typed_data, signature } = await signChainSecuredTypedData(signer, typedData);
    const res = await this._fetch(`${this.baseUrl}/convert_to_chain_secured_account`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify({
        new_admin_wallet_address: newAdminAddress,
        typed_data,
        signature,
      }),
    });
    await parseResponse(res, 'convert_to_chain_secured_account');
    // Reuse the canonical hash helper so this stays in sync with the
    // server-side `api_key_hash` if the convention ever changes.
    const apiKeyHash = await this._apiKeyHash(apiKey);
    return { wallet_address: newAdminAddress, api_key_hash: apiKeyHash };
  }

  /**
   * GET /core/v1/account_exists
   * Checks whether an account exists and is mutable for the given API key (contract: accountExistsAndIsMutable).
   * API key via X-Api-Key or Authorization: Bearer header.
   * @param {string} apiKey - Account API key (base64-encoded)
   * @returns {Promise<boolean>}
   */
  async accountExists(apiKey) {
    if (this.mode === 'sovereign') {
      const contract = await this._getViewContract();
      const hash = await this._adminHash(apiKey);
      // accountExistsAndIsMutable is msg.sender-gated. For unmanaged
      // (ChainSecured) accounts only the wallet that owns the account passes;
      // for managed accounts an api_payer passes. Use the connected signer
      // when available (covers ChainSecured), fall back to api_payer.
      let from;
      if (this.signer) {
        from = await this.signer.getAddress();
      } else {
        const payers = await contract.api_payers();
        if (!payers || payers.length === 0) {
          throw new Error('account_exists (sovereign): no api_payers configured on contract');
        }
        from = payers[0];
      }
      return await contract.accountExistsAndIsMutable.staticCall(hash, { from });
    }
    const res = await this._fetch(`${this.baseUrl}/account_exists`, {
      headers: headersWithApiKey(apiKey),
    });
    return parseResponse(res, 'account_exists');
  }

  /**
   * Sovereign-only variant of `accountExists` that takes a pre-computed
   * apiKeyHash (0x-prefixed uint256 hex). Used by the ChainSecured login
   * flow where the dashboard computes `keccak256(abi.encodePacked(address))`
   * before it has (or needs) an apiKey string.
   *
   * `accountExistsAndIsMutable` is gated by msg.sender. For unmanaged
   * (ChainSecured) accounts the contract requires `msg.sender ==
   * account.adminWalletAddress` — i.e., the user's own wallet. Spoofing
   * api_payer here would falsely return false for ChainSecured accounts.
   * If a signer is connected we use its address; otherwise we fall back to
   * api_payer for the managed-account case.
   *
   * @param {string} apiKeyHashHex - 0x-prefixed 32-byte hex
   * @returns {Promise<boolean>}
   */
  async accountExistsByHash(apiKeyHashHex) {
    if (this.mode !== 'sovereign') {
      throw new Error('accountExistsByHash requires sovereign mode');
    }
    const contract = await this._getViewContract();
    let from;
    if (this.signer) {
      from = await this.signer.getAddress();
    } else {
      const payers = await contract.api_payers();
      if (!payers || payers.length === 0) {
        throw new Error('accountExistsByHash: no api_payers configured on contract');
      }
      from = payers[0];
    }
    return await contract.accountExistsAndIsMutable.staticCall(apiKeyHashHex, { from });
  }

  /** Was this wallet made admin of an existing account by transfer or conversion? */
  async _usesChainSecuredAdminAlias(walletAddress) {
    const contract = await this._getViewContract();
    const ethers = await loadEthers();
    const walletHash = ethers.solidityPackedKeccak256(['address'], [walletAddress]);
    // AccountConfig has no public alias resolver. In its fixed diamond storage
    // layout allApiKeyHashesToMaster is the third field of AccountConfigStorage.
    const mappingSlot = BigInt(ethers.id('com.litprotocol.accountconfig.storage')) + 2n;
    const slot = ethers.solidityPackedKeccak256(['bytes32', 'uint256'], [walletHash, mappingSlot]);
    const master = BigInt(await contract.runner.getStorage(this.contractAddress, slot));
    if (master === 0n) throw new Error('Account identity unavailable');
    return master !== BigInt(walletHash);
  }

  /**
   * Public wrapper around `_verifyAbiIntegrity` that uses a read-only provider
   * (no wallet required) and returns a non-throwing result. Safe to call
   * post-wallet-connect to drive the drift banner.
   *
   * @returns {Promise<{ok: true} | {ok: false, reason: string}>}
   */
  async checkAbiDrift() {
    if (this.mode !== 'sovereign') {
      return { ok: true };
    }
    try {
      await this._verifyAbiIntegrity();
      return { ok: true };
    } catch (err) {
      return { ok: false, reason: err?.message || String(err) };
    }
  }

  /**
   * Creates a wallet for the given account.
   *
   * API mode (default): GET /core/v1/create_wallet — server mints + registers
   * the PKP on-chain (api_payer pays gas, account is billed $0.01).
   *
   * ChainSecured mode: two wallet popups.
   *   1. Sign EIP-712 typed data (`primaryType: CreateWallet`) proving wallet
   *      ownership; server verifies and mints the PKP via DStack MPC (no
   *      on-chain write).
   *   2. Wallet calls `registerWalletDerivation(adminHash, pkpAddress,
   *      derivationPath, name, description)` to register the PKP on-chain.
   *
   * Backward-compat: legacy `createWallet(apiKey)` (bare string) still works.
   *
   * @param {string|Object} options - apiKey string (legacy) or options bag.
   * @param {string} [options.apiKey]
   * @param {string} [options.name='Wallet']
   * @param {string} [options.description='Wallet']
   * @param {Object} [options.sovereignLifecycle] - injected by the dashboard Proxy
   * @returns {Promise<CreateWalletResponse>}
   */
  async createWallet(options = {}) {
    if (typeof options === 'string') {
      options = { apiKey: options };
    }
    const { apiKey, name = 'Wallet', description = 'Wallet', sovereignLifecycle } = options;

    if (this.mode === 'sovereign') {
      if (!this.signer) {
        throw new Error('createWallet (sovereign): wallet signer not connected');
      }
      // _verifyAbiIntegrity populates this.chainId from the RPC if it wasn't
      // passed at construction. Run it before building the EIP-712 typed
      // data so domain.chainId is a real number — the registerWalletDerivation
      // step does the same verify, so this is free.
      await this._verifyAbiIntegrity();
      if (this.chainId == null) {
        throw new Error('createWallet (sovereign): chainId could not be resolved from RPC');
      }
      const signerAddress = await this.signer.getAddress();
      // The retry mint must carry a different issuedAt than the first one: an
      // identical (address, issuedAt) yields an identical EIP-712 digest, which
      // the server's replay cache rejects.
      let lastIssuedAt = 0;
      const mint = async () => {
        const issuedAt = Math.max(Math.floor(Date.now() / 1000), lastIssuedAt + 1);
        lastIssuedAt = issuedAt;
        // EIP-712 typed data — wallet UI surfaces `primaryType: CreateWallet`
        // and labelled fields. primaryType is part of the type hash, so a
        // signature minted here cannot be replayed against the secret-emitting
        // /add_usage_api_key_with_signature endpoint (CPL-286). A fresh
        // signature per mint: the server consumes each one.
        const typedData = buildChainSecuredTypedData({
          primaryType: PRIMARY_TYPE_CREATE_WALLET,
          address: signerAddress,
          chainId: this.chainId,
          issuedAt,
        });
        const { typed_data, signature } = await signChainSecuredTypedData(this.signer, typedData);
        const res = await this._fetch(`${this.baseUrl}/create_wallet_with_signature`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ typed_data, signature }),
        });
        return parseResponse(res, 'create_wallet_with_signature');
      };

      const contract = await this._getWriteContract();
      const adminHash = await this._adminHash(apiKey);
      const { minted, txHash } = await mintAndRegisterWallet(mint, ({ wallet_address, derivation_path }) =>
        runContractWrite({
          contract, method: 'registerWalletDerivation',
          args: [adminHash, wallet_address, derivation_path, name, description],
          ...(sovereignLifecycle ?? {}),
        }),
      );
      return { wallet_address: minted.wallet_address, transaction_hash: txHash };
    }

    const res = await this._fetch(`${this.baseUrl}/create_wallet`, {
      headers: headersWithApiKey(apiKey),
    });
    return parseResponse(res, 'create_wallet');
  }

  /**
   * POST /core/v1/get_lit_action_ipfs_id
   * Returns the IPFS CID (hash) for the given lit action code.
   * @param {string} code - Lit action JavaScript code
   * @returns {Promise<string>} IPFS CID (e.g. derived hash of code)
   */
  async getLitActionIpfsId(code) {
    const res = await this._fetch(`${this.baseUrl}/get_lit_action_ipfs_id`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(code),
    });
    return parseResponse(res, 'get_lit_action_ipfs_id');
  }

  /**
   * POST /core/v1/lit_action
   * Executes a lit action with the given code and optional params.
   * @param {LitActionOptions} options
   * @returns {Promise<LitActionResponse>} { response, logs, has_error }
   */
  async litAction({ apiKey, code, jsParams }) {
    const body = {
      code,
      js_params: jsParams ?? null,
    };
    const res = await this._fetch(`${this.baseUrl}/lit_action`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'lit_action');
  }

  /**
   * POST /core/v1/add_group
   * Add a group to an account with permitted action hashes and PKP hashes.
   * @param {AddGroupOptions} options
   * @returns {Promise<AddGroupResponse>} Response with `success` and `group_id`.
   */
  async addGroup({ apiKey, groupName, groupDescription = '', pkpIdsPermitted = [], cidHashesPermitted = [], sovereignLifecycle } = {}) {
    if (this.mode === 'sovereign') {
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      const name = groupName ?? '';
      const description = groupDescription ?? '';
      // runContractWrite's call-before-send simulation returns the new group_id
      // (addGroup's return value) as `simulatedResult`, so we can surface it
      // without a separate staticCall.
      const { txHash, simulatedResult } = await runContractWrite({
        contract, method: 'addGroup',
        args: [hash, name, description, cidHashesPermitted, pkpIdsPermitted],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, group_id: simulatedResult != null ? simulatedResult.toString() : null, transaction_hash: txHash };
    }
    const body = {
      group_name: groupName ?? '',
      group_description: groupDescription ?? '',
      pkp_ids_permitted: pkpIdsPermitted,
      cid_hashes_permitted: cidHashesPermitted,
    };
    const res = await this._fetch(`${this.baseUrl}/add_group`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'add_group');
  }

  /**
   * POST /core/v1/add_action
   * Create a new action entry with name and description in the account's actionMetadata.
   * @param {AddActionOptions} options
   * @returns {Promise<AccountOpResponse>}
   */
  async addAction({ apiKey, actionIpfsCid, name, description, sovereignLifecycle } = {}) {
    if (this.mode === 'sovereign') {
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      const actionHash = await this._apiKeyHash(actionIpfsCid);
      const { txHash } = await runContractWrite({
        contract, method: 'addAction',
        args: [hash, name ?? '', description ?? '', actionHash],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, action_hash: actionHash, transaction_hash: txHash };
    }
    const body = { action_ipfs_cid: actionIpfsCid, name: name ?? '', description: description ?? '' };
    const res = await this._fetch(`${this.baseUrl}/add_action`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'add_action');
  }

  /**
   * POST /core/v1/add_action_to_group
   * Add an action (IPFS CID) to a group. Use addAction separately to set name/description metadata.
   * @param {AddActionToGroupOptions} options
   * @returns {Promise<AccountOpResponse>}
   */
  async addActionToGroup({ apiKey, groupId, actionIpfsCid, sovereignLifecycle } = {}) {
    if (this.mode === 'sovereign') {
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      const actionHash = await this._apiKeyHash(actionIpfsCid);
      const { txHash } = await runContractWrite({
        contract, method: 'addActionToGroup',
        args: [hash, BigInt(groupId), actionHash],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, transaction_hash: txHash };
    }
    const body = {
      group_id: Number(groupId),
      action_ipfs_cid: actionIpfsCid,
    };
    const res = await this._fetch(`${this.baseUrl}/add_action_to_group`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'add_action_to_group');
  }

  /**
   * POST /core/v1/add_pkp_to_group
   * Add a PKP to a group.
   * @param {AddPkpToGroupOptions} options
   * @returns {Promise<AccountOpResponse>}
   */
  async addPkpToGroup({ apiKey, groupId, pkpId, sovereignLifecycle } = {}) {
    if (this.mode === 'sovereign') {
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      const { txHash } = await runContractWrite({
        contract, method: 'addPkpToGroup',
        args: [hash, BigInt(groupId), pkpId],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, transaction_hash: txHash };
    }
    const body = {
      group_id: Number(groupId),
      pkp_id: pkpId,
    };
    const res = await this._fetch(`${this.baseUrl}/add_pkp_to_group`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'add_pkp_to_group');
  }

  /**
   * POST /core/v1/remove_pkp_from_group
   * Remove a PKP from a group.
   * @param {RemovePkpFromGroupOptions} options
   * @returns {Promise<AccountOpResponse>}
   */
  async removePkpFromGroup({ apiKey, groupId, pkpId, sovereignLifecycle } = {}) {
    if (this.mode === 'sovereign') {
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      const { txHash } = await runContractWrite({
        contract, method: 'removePkpFromGroup',
        args: [hash, BigInt(groupId), pkpId],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, transaction_hash: txHash };
    }
    const body = {
      group_id: Number(groupId),
      pkp_id: pkpId,
    };
    const res = await this._fetch(`${this.baseUrl}/remove_pkp_from_group`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'remove_pkp_from_group');
  }

  /**
   * POST /core/v1/delete_wallet
   * Permanently and irreversibly delete a wallet (PKP).
   *
   * HARD DELETE: this wipes the on-chain derivation path for the wallet. Because keys
   * are stateless derivations of that path and are never stored anywhere else, once it
   * is deleted the private key can NEVER be re-derived. Anything encrypted or otherwise
   * secured by this wallet becomes permanently unrecoverable. There is no undo.
   *
   * Requires the master (account) API key — a usage API key is rejected on-chain
   * (`NotMasterAccount`) and the call will revert.
   *
   * @param {{ apiKey?: string, walletAddress: string, sovereignLifecycle?: object }} options
   * @returns {Promise<AccountOpResponse>}
   */
  async deleteWallet({ apiKey, walletAddress, sovereignLifecycle } = {}) {
    if (this.mode === 'sovereign') {
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      const { txHash } = await runContractWrite({
        contract, method: 'removeWalletDerivation',
        args: [hash, walletAddress],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, transaction_hash: txHash };
    }
    const body = {
      wallet_address: walletAddress,
    };
    const res = await this._fetch(`${this.baseUrl}/delete_wallet`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'delete_wallet');
  }

  /**
   * POST /core/v1/add_usage_api_key
   * Add a usage API key to an account. Server creates and returns the new key.
   * @param {AddUsageApiKeyOptions} options
   * @returns {Promise<AddUsageApiKeyResponse>}
   */
  async addUsageApiKey({
    apiKey,
    name,
    description,
    canCreateGroups = false,
    canDeleteGroups = false,
    canCreatePkps = false,
    manageIpfsIdsInGroups = [],
    addPkpToGroups = [],
    removePkpFromGroups = [],
    executeInGroups = [],
    expiration,
    balance,
    sovereignLifecycle,
  } = {}) {
    if (this.mode === 'sovereign') {
      const ethers = await loadEthers();
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      // Sovereign mode has no server-side Stripe billing: balance starts at 0
      // and can't be topped up without API mode. Caller may pass expiration
      // (uint256 seconds timestamp; 0 = never) and balance explicitly.
      const expirationVal = expiration != null ? BigInt(expiration) : 0n;
      const balanceVal = balance != null ? BigInt(balance) : 0n;
      // Client-generated secret: server-mode generates this server-side and
      // returns it. Sovereign must mint it locally so the user can save the
      // cleartext key before it leaves this browser.
      const randBytes = new Uint8Array(32);
      crypto.getRandomValues(randBytes);
      const newUsageKey = 'lk_' + Array.from(randBytes, (b) => b.toString(16).padStart(2, '0')).join('');
      const usageHash = ethers.keccak256(ethers.toUtf8Bytes(newUsageKey));
      let txHash;
      try {
        ({ txHash } = await runContractWrite({
          contract, method: 'setUsageApiKey',
          args: [
            hash,
            usageHash,
            expirationVal,
            balanceVal,
            name ?? '',
            description ?? '',
            canCreateGroups,
            canDeleteGroups,
            canCreatePkps,
            manageIpfsIdsInGroups.map((n) => BigInt(n)),
            addPkpToGroups.map((n) => BigInt(n)),
            removePkpFromGroups.map((n) => BigInt(n)),
            executeInGroups.map((n) => BigInt(n)),
          ],
          ...(sovereignLifecycle ?? {}),
        }));
      } catch (err) {
        // The cleartext usage key was minted in THIS browser; only its
        // keccak256 hash is ever written on-chain, and the server never sees
        // it. If the tx was broadcast (`txHash`) but we couldn't confirm its
        // receipt — RPC timeout, dropped connection, reorg — the on-chain write
        // may still land, yet the cleartext would be lost forever. Attach it to
        // the error so the caller can surface it with an "unconfirmed" warning
        // rather than discarding it. We deliberately do NOT do this for an
        // explicit on-chain revert (`err.reverted`): there the key was never
        // registered and is useless, so it should not be shown as valid.
        if (err && err.txHash && !err.reverted) {
          err.usage_api_key = newUsageKey;
          err.hash = usageHash;
          err.transaction_hash = err.txHash;
          err.unconfirmed = true;
        }
        throw err;
      }
      return { success: true, usage_api_key: newUsageKey, hash: usageHash, transaction_hash: txHash };
    }
    const body = {
      name,
      description,
      can_create_groups: canCreateGroups,
      can_delete_groups: canDeleteGroups,
      can_create_pkps: canCreatePkps,
      manage_ipfs_ids_in_groups: manageIpfsIdsInGroups,
      add_pkp_to_groups: addPkpToGroups,
      remove_pkp_from_groups: removePkpFromGroups,
      execute_in_groups: executeInGroups,
    };
    const res = await this._fetch(`${this.baseUrl}/add_usage_api_key`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'add_usage_api_key');
  }

  /**
   * POST /core/v1/update_usage_api_key
   * Update metadata and permissions on an existing usage API key.
   * @param {UpdateUsageApiKeyOptions} options
   * @returns {Promise<AccountOpResponse>}
   */
  async updateUsageApiKey({
    apiKey,
    usageApiKey,
    name,
    description,
    canCreateGroups = false,
    canDeleteGroups = false,
    canCreatePkps = false,
    manageIpfsIdsInGroups = [],
    addPkpToGroups = [],
    removePkpFromGroups = [],
    executeInGroups = [],
    expiration,
    balance,
    sovereignLifecycle,
  } = {}) {
    if (this.mode === 'sovereign') {
      const ethers = await loadEthers();
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      const usageHash = usageApiKeyHash(ethers, usageApiKey);
      // setUsageApiKey is an upsert; existing expiration/balance are
      // overwritten. Sovereign callers should fetch current values via
      // listApiKeys and pass them back if preservation is desired.
      const expirationVal = expiration != null ? BigInt(expiration) : 0n;
      const balanceVal = balance != null ? BigInt(balance) : 0n;
      const { txHash } = await runContractWrite({
        contract, method: 'setUsageApiKey',
        args: [
          hash,
          usageHash,
          expirationVal,
          balanceVal,
          name ?? '',
          description ?? '',
          canCreateGroups,
          canDeleteGroups,
          canCreatePkps,
          manageIpfsIdsInGroups.map((n) => BigInt(n)),
          addPkpToGroups.map((n) => BigInt(n)),
          removePkpFromGroups.map((n) => BigInt(n)),
          executeInGroups.map((n) => BigInt(n)),
        ],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, transaction_hash: txHash };
    }
    const body = {
      usage_api_key: usageApiKey,
      name,
      description,
      can_create_groups: canCreateGroups,
      can_delete_groups: canDeleteGroups,
      can_create_pkps: canCreatePkps,
      manage_ipfs_ids_in_groups: manageIpfsIdsInGroups,
      add_pkp_to_groups: addPkpToGroups,
      remove_pkp_from_groups: removePkpFromGroups,
      execute_in_groups: executeInGroups,
    };
    const res = await this._fetch(`${this.baseUrl}/update_usage_api_key`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'update_usage_api_key');
  }

  /**
   * POST /core/v1/remove_usage_api_key
   * Remove a usage API key from an account.
   * @param {RemoveUsageApiKeyOptions} options
   * @returns {Promise<AccountOpResponse>}
   */
  async removeUsageApiKey({ apiKey, usageApiKey, sovereignLifecycle } = {}) {
    if (this.mode === 'sovereign') {
      const ethers = await loadEthers();
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      const usageHash = usageApiKeyHash(ethers, usageApiKey);
      const { txHash } = await runContractWrite({
        contract, method: 'removeUsageApiKey',
        args: [hash, usageHash],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, transaction_hash: txHash };
    }
    const body = {
      usage_api_key: usageApiKey,
    };
    const res = await this._fetch(`${this.baseUrl}/remove_usage_api_key`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'remove_usage_api_key');
  }

  async removeGroup({ apiKey, groupId, sovereignLifecycle } = {}) {
    if (this.mode === 'sovereign') {
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      const { txHash } = await runContractWrite({
        contract, method: 'removeGroup',
        args: [hash, BigInt(groupId)],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, transaction_hash: txHash };
    }
    const body = { group_id: String(groupId) };
    const res = await this._fetch(`${this.baseUrl}/remove_group`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'remove_group');
  }

  /**
   * POST /core/v1/update_group
   * Update group metadata and permission flags (AccountConfig.updateGroup).
   * @param {UpdateGroupOptions} options
   * @returns {Promise<AccountOpResponse>}
   */
  async updateGroup({ apiKey, groupId, name, description, pkpIdsPermitted = [], cidHashesPermitted = [], sovereignLifecycle } = {}) {
    if (this.mode === 'sovereign') {
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      const { txHash } = await runContractWrite({
        contract, method: 'updateGroup',
        args: [hash, BigInt(groupId), name ?? '', description ?? '', cidHashesPermitted, pkpIdsPermitted],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, transaction_hash: txHash };
    }
    const body = {
      group_id: Number(groupId),
      name: name ?? '',
      description: description ?? '',
      pkp_ids_permitted: pkpIdsPermitted,
      cid_hashes_permitted: cidHashesPermitted,
    };
    const res = await this._fetch(`${this.baseUrl}/update_group`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'update_group');
  }

  /**
   * POST /core/v1/delete_action
   * Delete an action and its metadata from the account.
   * @param {DeleteActionOptions} options
   * @returns {Promise<AccountOpResponse>}
   */
  async deleteAction({ apiKey, hashedCid, sovereignLifecycle } = {}) {
    if (this.mode === 'sovereign') {
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      const { txHash } = await runContractWrite({
        contract, method: 'removeAction',
        args: [hash, hashedCid],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, transaction_hash: txHash };
    }
    const body = { hashed_cid: hashedCid };
    const res = await this._fetch(`${this.baseUrl}/delete_action`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'delete_action');
  }

  /**
   * POST /core/v1/remove_action_from_group
   * Remove an action from a group by already-hashed CID.
   * @param {RemoveActionFromGroupOptions} options
   * @returns {Promise<AccountOpResponse>}
   */
  async removeActionFromGroup({ apiKey, groupId, hashedCid, sovereignLifecycle } = {}) {
    if (this.mode === 'sovereign') {
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      const { txHash } = await runContractWrite({
        contract, method: 'removeActionFromGroup',
        args: [hash, BigInt(groupId), hashedCid],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, transaction_hash: txHash };
    }
    const body = {
      group_id: Number(groupId),
      hashed_cid: hashedCid,
    };
    const res = await this._fetch(`${this.baseUrl}/remove_action_from_group`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'remove_action_from_group');
  }

  /**
   * POST /core/v1/update_action_metadata
   * Update action metadata (name, description) for an action.
   * @param {UpdateActionMetadataOptions} options
   * @returns {Promise<AccountOpResponse>}
   */
  async updateActionMetadata({ apiKey, hashedCid, name, description, groupId = 0, sovereignLifecycle } = {}) {
    if (this.mode === 'sovereign') {
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      // groupId === 0 means "account-level action metadata" per contract convention.
      const { txHash } = await runContractWrite({
        contract, method: 'updateActionMetadata',
        args: [hash, hashedCid, BigInt(groupId), name ?? '', description ?? ''],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, transaction_hash: txHash };
    }
    const body = {
      hashed_cid: hashedCid,
      name: name ?? '',
      description: description ?? '',
    };
    const res = await this._fetch(`${this.baseUrl}/update_action_metadata`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'update_action_metadata');
  }

  /**
   * POST /core/v1/update_usage_api_key_metadata
   * Update usage API key metadata (name, description).
   * @param {UpdateUsageApiKeyMetadataOptions} options
   * @returns {Promise<AccountOpResponse>}
   */
  async updateUsageApiKeyMetadata({ apiKey, usageApiKey, name, description, sovereignLifecycle } = {}) {
    if (this.mode === 'sovereign') {
      const ethers = await loadEthers();
      const contract = await this._getWriteContract();
      const hash = await this._adminHash(apiKey);
      const usageHash = usageApiKeyHash(ethers, usageApiKey);
      const { txHash } = await runContractWrite({
        contract, method: 'updateUsageApiKeyMetadata',
        args: [hash, usageHash, name ?? '', description ?? ''],
        ...(sovereignLifecycle ?? {}),
      });
      return { success: true, transaction_hash: txHash };
    }
    const body = {
      usage_api_key: usageApiKey,
      name: name ?? '',
      description: description ?? '',
    };
    const res = await this._fetch(`${this.baseUrl}/update_usage_api_key_metadata`, {
      method: 'POST',
      headers: headersWithApiKey(apiKey, { 'Content-Type': 'application/json' }),
      body: JSON.stringify(body),
    });
    return parseResponse(res, 'update_usage_api_key_metadata');
  }

  /**
   * GET /core/v1/list_api_keys
   * List usage API keys for an account (paginated). Returns ApiKeyItem per key.
   * @param {ListPageOptions} options
   * @returns {Promise<ApiKeyItem[]>}
   */
  async listApiKeys({ apiKey, pageNumber = '0', pageSize = '10' }) {
    if (this.mode === 'sovereign') {
      const contract = await this._getViewContract();
      const hash = await this._adminHash(apiKey);
      const rows = await contract.listApiKeys(hash, pageNumber, pageSize);
      return rows.map((r) => ({
        id: r.metadata.id.toString(),
        api_key_hash: '0x' + r.apiKeyHash.toString(16).padStart(64, '0'),
        name: r.metadata.name,
        description: r.metadata.description,
        expiration: r.expiration.toString(),
        // Edits send this uint256 back to setUsageApiKey; Number would round
        // values above MAX_SAFE_INTEGER and could even overflow uint256.
        balance: r.balance.toString(),
        can_create_groups: r.createGroups,
        can_delete_groups: r.deleteGroups,
        can_create_pkps: r.createPKPs,
        can_manage_ipfs_ids_in_groups: r.manageIPFSIdsInGroups.map((n) => Number(n)),
        can_add_pkp_to_groups: r.addPkpToGroups.map((n) => Number(n)),
        can_remove_pkp_from_groups: r.removePkpFromGroups.map((n) => Number(n)),
        can_execute_in_groups: r.executeInGroups.map((n) => Number(n)),
      }));
    }
    const params = new URLSearchParams({
      page_number: String(pageNumber),
      page_size: String(pageSize),
    });
    const res = await this._fetch(`${this.baseUrl}/list_api_keys?${params}`, {
      headers: headersWithApiKey(apiKey),
    });
    return parseResponse(res, 'list_api_keys');
  }

  /**
   * GET /core/v1/list_groups
   * List groups for an account (paginated). Returns metadata (id, name, description) per group.
   * @param {ListPageOptions} options
   * @returns {Promise<ListMetadataItem[]>}
   */
  async listGroups({ apiKey, pageNumber = '0', pageSize = '10' }) {
    if (this.mode === 'sovereign') {
      const contract = await this._getViewContract();
      const hash = await this._adminHash(apiKey);
      const rows = await contract.listGroups(hash, pageNumber, pageSize);
      return rows.map((r) => ({
        id: r.id.toString(),
        name: r.name,
        description: r.description,
      }));
    }
    const params = new URLSearchParams({
      page_number: String(pageNumber),
      page_size: String(pageSize),
    });
    const res = await this._fetch(`${this.baseUrl}/list_groups?${params}`, {
      headers: headersWithApiKey(apiKey),
    });
    return parseResponse(res, 'list_groups');
  }

  /**
   * GET /core/v1/list_wallets
   * List wallets (wallet derivation metadata) for an account (paginated).
   * @param {ListPageOptions} options
   * @returns {Promise<WalletItem[]>}
   */
  async listWallets({ apiKey, pageNumber = '0', pageSize = '10' }) {
    if (this.mode === 'sovereign') {
      const contract = await this._getViewContract();
      const hash = await this._adminHash(apiKey);
      const rows = await contract.listPkps(hash, pageNumber, pageSize);
      return rows.map((r) => ({
        id: r.id.toString(),
        name: r.name,
        description: r.description,
        wallet_address: r.pkpId,
      }));
    }
    const params = new URLSearchParams({
      page_number: String(pageNumber),
      page_size: String(pageSize),
    });
    const res = await this._fetch(`${this.baseUrl}/list_wallets?${params}`, {
      headers: headersWithApiKey(apiKey),
    });
    return parseResponse(res, 'list_wallets');
  }

  /**
   * Read the on-chain billing wallet address for the authenticated account.
   *
   * This is the wallet the Stripe customer is keyed on (`metadata.wallet_address`),
   * and therefore the address that must be passed to the pay-with-LITKEY page so
   * credits land on the correct customer. It is set at account creation and
   * PRESERVED across conversion to ChainSecured and admin-wallet rotation
   * (CPL-313/CPL-324), so it can differ from the currently connected admin /
   * ChainSecured wallet. Mirrors the server's
   * `accounts::get_billing_wallet_address`.
   *
   * Sovereign mode only — reads the AccountConfig view contract. API-mode
   * clients have no on-chain provider configured; for managed (never-converted)
   * accounts the billing wallet equals the Account Master Wallet, which callers
   * can read from `listWallets`.
   *
   * @param {{ apiKey?: string }} [options]
   * @returns {Promise<string>} 0x-prefixed billing wallet address.
   */
  async getBillingWalletAddress({ apiKey = '' } = {}) {
    if (this.mode !== 'sovereign') {
      throw new Error('getBillingWalletAddress requires sovereign mode');
    }
    const contract = await this._getViewContract();
    const hash = await this._adminHash(apiKey);
    return contract.getBillingWalletAddress(hash);
  }

  /**
   * GET /core/v1/list_wallets_in_group
   * List wallets in a group (paginated). Returns WalletItem for each wallet in the group.
   * @param {ListPageWithGroupOptions} options
   * @returns {Promise<WalletItem[]>}
   */
  async listWalletsInGroup({ apiKey, groupId, pageNumber = '0', pageSize = '10' }) {
    if (this.mode === 'sovereign') {
      const contract = await this._getViewContract();
      const hash = await this._adminHash(apiKey);
      const rows = await contract.listWalletsInGroup(hash, groupId, pageNumber, pageSize);
      return rows.map((r) => ({
        id: r.id.toString(),
        name: r.name,
        description: r.description,
        wallet_address: r.pkpId,
      }));
    }
    const params = new URLSearchParams({
      group_id: groupId,
      page_number: String(pageNumber),
      page_size: String(pageSize),
    });
    const res = await this._fetch(`${this.baseUrl}/list_wallets_in_group?${params}`, {
      headers: headersWithApiKey(apiKey),
    });
    return parseResponse(res, 'list_wallets_in_group');
  }

  /**
   * GET /core/v1/list_actions
   * List actions (paginated). When groupId is provided, lists actions in that group.
   * When omitted, lists all actions on the account.
   * @param {Object} options
   * @param {string} options.apiKey - Account API key
   * @param {string} [options.groupId] - Group ID. If omitted, lists all account-level actions.
   * @param {string} [options.pageNumber='0'] - Page number (0-based)
   * @param {string} [options.pageSize='10'] - Page size
   * @returns {Promise<ListMetadataItem[]>}
   */
  async listActions({ apiKey, groupId, pageNumber = '0', pageSize = '10' }) {
    if (this.mode === 'sovereign') {
      const contract = await this._getViewContract();
      const hash = await this._adminHash(apiKey);
      // Match server semantics: group IDs start at 1, so groupId==0 means
      // "account-level listing", not "group zero". listActionsInGroup with 0
      // can revert (GroupDoesNotExist) or return wrong data.
      const inGroup = groupId !== undefined && Number(groupId) > 0;
      const rows = inGroup
        ? await contract.listActionsInGroup(hash, groupId, pageNumber, pageSize)
        : await contract.listActions(hash, pageNumber, pageSize);
      return rows.map((r) => ({
        id: r.id.toString(),
        name: r.name,
        description: r.description,
      }));
    }
    const entries = {
      page_number: String(pageNumber),
      page_size: String(pageSize),
    };
    if (groupId !== undefined) {
      entries.group_id = groupId;
    }
    const params = new URLSearchParams(entries);
    const res = await this._fetch(`${this.baseUrl}/list_actions?${params}`, {
      headers: headersWithApiKey(apiKey),
    });
    return parseResponse(res, 'list_actions');
  }

  /**
   * GET /core/v1/get_node_chain_config
   * Returns the node's chain configuration (chain name, id, RPC URL, contract address, etc.).
   * The API server omits rpc_url from the JSON response, so it is filled in from the
   * known-chain map (anvil + Base).
   * @returns {Promise<NodeChainConfigResponse>}
   */
  async getNodeChainConfig() {
    const res = await this._fetch(`${this.baseUrl}/get_node_chain_config`);
    const cfg = await parseResponse(res, 'get_node_chain_config');
    if (!cfg.rpc_url && cfg.chain_id != null && cfg.is_evm) {
      const rpcUrl = rpcUrlForChainId(cfg.chain_id);
      if (rpcUrl) cfg.rpc_url = rpcUrl;
    }
    return cfg;
  }

  /**
   * GET /core/v1/get_supported_languages
   * Advertises the node's language capability surface. Each entry carries an
   * `execution_model` of `"deno"` (JavaScript). Unauthenticated — clients use it
   * to discover capability before uploading. See lit-api-server
   * `actions::languages`.
   * @returns {Promise<{ languages: Array<{ name: string, display_name: string, execution_model: string, runtimes: object[], methods: string[] }> }>}
   */
  async getSupportedLanguages() {
    const res = await this._fetch(`${this.baseUrl}/get_supported_languages`);
    return parseResponse(res, 'get_supported_languages');
  }

  /**
   * GET /core/v1/get_api_payers
   * Returns all API payer addresses registered on the node.
   * @returns {Promise<string[]>}
   */
  async getApiPayers() {
    if (this.mode === 'sovereign') {
      const contract = await this._getViewContract();
      return await contract.api_payers();
    }
    const res = await this._fetch(`${this.baseUrl}/get_api_payers`);
    return parseResponse(res, 'get_api_payers');
  }

  /**
   * GET /core/v1/get_admin_api_payer
   * Returns the admin API payer address for the node.
   * @returns {Promise<string>}
   */
  async getAdminApiPayer() {
    const res = await this._fetch(`${this.baseUrl}/get_admin_api_payer`);
    return parseResponse(res, 'get_admin_api_payer');
  }

  // ─── Billing ─────────────────────────────────────────────────────────────

  /**
   * GET /core/v1/billing/stripe_config
   * Returns the Stripe publishable key for Stripe.js initialisation.
   * @returns {Promise<{publishable_key: string}>}
   */
  async getStripeConfig() {
    const res = await this._fetch(`${this.baseUrl}/billing/stripe_config`);
    return parseResponse(res, 'billing/stripe_config');
  }

  /**
   * GET /core/v1/billing/balance
   * Returns the current credit balance for the authenticated user.
   * @param {string} apiKey - Raw API key. Ignored when `options.walletAuthHeader` is set.
   * @param {{walletAuthHeader?: string, signal?: AbortSignal, force?: boolean}} [options]
   *   walletAuthHeader: base64(JSON{typed_data, signature}) for EIP-712 ChainSecured auth (CPL-285, CPL-286).
   *   signal: AbortController signal to cancel the request mid-flight.
   *   force: bypass the node's balance cache so a credit added directly in Stripe
   *     surfaces immediately (no Lit Action required). Use sparingly — it forces a
   *     live Stripe read.
   * @returns {Promise<{balance_cents: number, balance_display: string}>}
   */
  async getBillingBalance(apiKey, options = {}) {
    const url = options.force
      ? `${this.baseUrl}/billing/balance?force=true`
      : `${this.baseUrl}/billing/balance`;
    const res = await this._fetch(url, {
      headers: billingHeaders(apiKey, options.walletAuthHeader),
      signal: options.signal,
    });
    return parseResponse(res, 'billing/balance');
  }

  /**
   * POST /core/v1/billing/create_payment_intent
   * Creates a Stripe PaymentIntent; returns client_secret and payment_intent_id.
   * @param {string} apiKey - Ignored when `options.walletAuthHeader` is set.
   * @param {number} amountCents - Amount in US cents (minimum 500)
   * @param {{walletAuthHeader?: string, signal?: AbortSignal}} [options]
   * @returns {Promise<{client_secret: string, payment_intent_id: string}>}
   */
  async createPaymentIntent(apiKey, amountCents, options = {}) {
    const res = await this._fetch(`${this.baseUrl}/billing/create_payment_intent`, {
      method: 'POST',
      headers: billingHeaders(apiKey, options.walletAuthHeader, { 'Content-Type': 'application/json' }),
      body: JSON.stringify({ amount_cents: amountCents }),
      signal: options.signal,
    });
    return parseResponse(res, 'billing/create_payment_intent');
  }

  /**
   * POST /core/v1/billing/confirm_payment
   * Verifies a succeeded PaymentIntent and credits the account.
   * @param {string} apiKey - Ignored when `options.walletAuthHeader` is set.
   * @param {string} paymentIntentId
   * @param {{walletAuthHeader?: string, signal?: AbortSignal}} [options]
   * @returns {Promise<void>}
   */
  async confirmPayment(apiKey, paymentIntentId, options = {}) {
    const res = await this._fetch(`${this.baseUrl}/billing/confirm_payment`, {
      method: 'POST',
      headers: billingHeaders(apiKey, options.walletAuthHeader, { 'Content-Type': 'application/json' }),
      body: JSON.stringify({ payment_intent_id: paymentIntentId }),
      signal: options.signal,
    });
    return parseResponse(res, 'billing/confirm_payment');
  }
}

/**
 * Build headers for billing endpoints. ChainSecured callers send an
 * X-Wallet-Auth header (base64(JSON{typed_data, signature})); API-mode
 * callers send X-Api-Key. The server's BillingAuth guard prefers the
 * wallet header when both are present (CPL-285, CPL-286).
 */
function billingHeaders(apiKey, walletAuthHeader, extra = {}) {
  if (walletAuthHeader) {
    return { 'X-Wallet-Auth': walletAuthHeader, ...extra };
  }
  return { 'X-Api-Key': apiKey, ...extra };
}

/**
 * Factory for a default client (e.g. for script usage).
 * Accepts either a string baseUrl or a full options object.
 * @param {string|Object} [options=LIT_API_URL]
 * @returns {LitNodeSimpleApiClient}
 */
export function createClient(options = LIT_API_URL) {
  const opts = typeof options === 'string' ? { baseUrl: options } : options;
  return new LitNodeSimpleApiClient(opts);
}

export default LitNodeSimpleApiClient;
