// Client-side Post-Quantum Hybrid Encryption (X-Wing = X25519 + ML-KEM-768)
// + AES-256-GCM envelope helpers.
//
// Runs 100% offline in Node.js (20+) or any modern browser — no Lit SDK needed.
// Wire formats, HKDF parameters, and canonical JSON AAD match `action/pqVault.js`
// byte-for-byte.

import { ml_kem768_x25519 } from "@noble/post-quantum/hybrid.js";
import { getAddress, verifyMessage } from "ethers";

export const PROTOCOL_VERSION = 1;
export const KEM_ALG = "X-Wing";
export const DATA_ALG = "X-Wing+AES-256-GCM";
export const WRAP_SOURCE = "dstack-k256-pkp/v1";

/**
 * Encrypt plaintext client-side to a vault's X-Wing public key.
 * Plaintext never leaves the client; the returned JSON object is safe to store
 * publicly (IPFS, on-chain, Arweave, S3, public Postgres).
 */
export async function pqEncrypt(publicKeyB64, plaintext, { keyId = null, context = null } = {}) {
  const pubBytes = base64ToBytes(publicKeyB64);
  if (pubBytes.length !== ml_kem768_x25519.lengths.publicKey) {
    throw new Error(
      `Expected ${ml_kem768_x25519.lengths.publicKey}-byte X-Wing public key, got ${pubBytes.length}`
    );
  }
  const plaintextBytes =
    typeof plaintext === "string" ? new TextEncoder().encode(plaintext) : new Uint8Array(plaintext);

  const { cipherText: kemCt, sharedSecret } = ml_kem768_x25519.encapsulate(pubBytes);
  try {
    const dek = await deriveDataKey(sharedSecret, kemCt, keyId || "");
    const iv = crypto.getRandomValues(new Uint8Array(12));
    const aad = buildCiphertextAad(keyId, context);
    const ct = new Uint8Array(
      await crypto.subtle.encrypt({ name: "AES-GCM", iv, additionalData: aad }, dek, plaintextBytes)
    );
    return {
      v: PROTOCOL_VERSION,
      alg: DATA_ALG,
      keyId: keyId || null,
      context: context ?? null,
      kemCt: bytesToBase64(kemCt),
      iv: bytesToBase64(iv),
      ct: bytesToBase64(ct),
    };
  } finally {
    sharedSecret.fill(0);
    // Wipe the private copy. An ArrayBuffer input still belongs to the caller.
    if (plaintextBytes.buffer !== plaintext) plaintextBytes.fill(0);
  }
}

/**
 * Decrypt an X-Wing + AES-256-GCM envelope locally using a 32-byte X-Wing secret key
 * (used by the client to open the TEE's ephemeral encrypted decrypt response).
 */
export async function pqDecryptLocal(secretKeyBytes, envelope) {
  const bytes = await pqDecryptBytes(secretKeyBytes, envelope);
  return { bytes, text: new TextDecoder().decode(bytes) };
}

// Opening binary keys must not create an immutable text copy of the secret.
export async function pqDecryptBytes(secretKeyBytes, envelope) {
  if (!envelope || envelope.v !== PROTOCOL_VERSION || envelope.alg !== DATA_ALG) {
    throw new Error("Unsupported PQ ciphertext envelope");
  }
  const kemCt = base64ToBytes(envelope.kemCt);
  const iv = base64ToBytes(envelope.iv);
  const ct = base64ToBytes(envelope.ct);
  const sharedSecret = ml_kem768_x25519.decapsulate(kemCt, secretKeyBytes);
  try {
    const dek = await deriveDataKey(sharedSecret, kemCt, envelope.keyId || "");
    const aad = buildCiphertextAad(envelope.keyId || null, envelope.context ?? null);
    return new Uint8Array(
      await crypto.subtle.decrypt({ name: "AES-GCM", iv, additionalData: aad }, dek, ct)
    );
  } finally {
    sharedSecret.fill(0);
  }
}

/**
 * Generate a single-use ephemeral X-Wing keypair so the TEE can re-encrypt
 * decrypted plaintext back to this client without sending plaintext over TLS.
 */
export function generateEphemeralKeypair() {
  const seed = crypto.getRandomValues(new Uint8Array(ml_kem768_x25519.lengths.seed));
  const { publicKey, secretKey } = ml_kem768_x25519.keygen(seed);
  seed.fill(0);
  return {
    publicKeyB64: bytesToBase64(publicKey),
    secretKey,
  };
}

/**
 * Generate a fresh 32-byte independent non-EC secret (hex) for Option 2 ("split") mode.
 * Never feed this value into an elliptic curve keypair.
 */
export function generateExternalSecret() {
  return "0x" + bytesToHex(crypto.getRandomValues(new Uint8Array(32)));
}

/**
 * Generate a fresh 32-byte independent non-EC secret (hex) for root-independent
 * `/pq/v1/keys/<id>/fetch` authentication. Only its SHA-256 hash is sent at keygen.
 */
export function generateFetchSecret() {
  return "0x" + bytesToHex(crypto.getRandomValues(new Uint8Array(32)));
}

/**
 * Compute the 64-char lowercase hex SHA-256 of a 32-byte hex fetch secret.
 */
export async function hashFetchSecret(hexSecret) {
  const bytes = parseHexBytes(hexSecret, 32, "fetchSecret");
  try {
    return await sha256Hex(bytes);
  } finally {
    bytes.fill(0);
  }
}

/**
 * Generate a random 32-byte hex challenge for fresh key-binding verification.
 */
export function generateChallenge() {
  return bytesToHex(crypto.getRandomValues(new Uint8Array(32)));
}

/**
 * Verify the Lit Action's signature on the key binding from `keygen` or `rewrap`.
 * The Action signs the PKP address in the payload. Check it against the expected
 * vault PKP and compare the public bundle fields with the signed values.
 *
 * Returns the verified signed payload so callers encrypt strictly to
 * `verified.publicKey` and `verified.keyId`.
 */
export function verifyKeyBinding(bundleOrBinding, {
  expectedActionAddress,
  expectedPkpId,
  expectedChallenge = null,
} = {}) {
  if (!expectedActionAddress) {
    throw new Error("expectedActionAddress is required for verifyKeyBinding");
  }
  if (!expectedPkpId) {
    throw new Error("expectedPkpId is required for verifyKeyBinding");
  }

  const isBundle = Boolean(bundleOrBinding && bundleOrBinding.keyBinding);
  const keyBinding = isBundle ? bundleOrBinding.keyBinding : bundleOrBinding;
  if (!keyBinding || !keyBinding.payload || !keyBinding.signature) {
    throw new Error("Missing keyBinding fields");
  }

  // Use the exact signed values even if the caller refreshes its bundle in place.
  const message = canonical(keyBinding.payload);
  const payload = JSON.parse(message);
  if (payload.domain !== "lit-pq/key-binding/v1" || payload.v !== PROTOCOL_VERSION) {
    throw new Error("Unexpected keyBinding domain or version");
  }
  if (expectedChallenge !== null) {
    const challenge = bytesToHex(parseHexBytes(expectedChallenge, 32, "challenge"));
    if (payload.challenge !== challenge) throw new Error("keyBinding challenge mismatch (possible replay)");
  }

  const normAction = normalizeAddress(expectedActionAddress, "expectedActionAddress");
  const normPkp = normalizeAddress(expectedPkpId, "expectedPkpId");

  const recovered = verifyMessage(message, keyBinding.signature);
  if (recovered.toLowerCase() !== normAction) {
    throw new Error(`keyBinding signer mismatch: expected ${normAction}, got ${recovered}`);
  }
  if (normalizeAddress(payload.pkpId, "payload.pkpId") !== normPkp) {
    throw new Error(`keyBinding pkpId mismatch: expected ${normPkp}, got ${payload.pkpId}`);
  }
  if (typeof payload.publicKey !== "string") {
    throw new Error("keyBinding missing publicKey");
  }
  const pubBytes = base64ToBytes(payload.publicKey);
  if (pubBytes.length !== ml_kem768_x25519.lengths.publicKey) {
    throw new Error(`keyBinding publicKey has invalid byte length (${pubBytes.length})`);
  }

  if (isBundle) {
    const b = bundleOrBinding;
    const checks = [
      ["publicKey", b.publicKey, payload.publicKey],
      ["keyId", b.keyId, payload.keyId],
      ["alg", b.alg, payload.alg],
      ["mode", b.mode, payload.mode],
      ["wrapSource", b.wrapSource, payload.wrapSource],
      [
        "pkpId",
        b.pkpId ? normalizeAddress(b.pkpId, "bundle.pkpId") : null,
        normalizeAddress(payload.pkpId, "payload.pkpId"),
      ],
      [
        "authorizedDecryptor",
        b.authorizedDecryptor ? normalizeAddress(b.authorizedDecryptor, "bundle.authorizedDecryptor") : null,
        payload.authorizedDecryptor ?? null,
      ],
    ];
    for (const [field, actual, signed] of checks) {
      if (actual !== undefined && actual !== signed) {
        throw new Error(`Public bundle field '${field}' does not match signed keyBinding`);
      }
    }
    if (b.lockAllowlist !== undefined && Boolean(b.lockAllowlist) !== Boolean(payload.lockAllowlist)) {
      throw new Error("Public bundle field 'lockAllowlist' does not match signed keyBinding");
    }
    if (
      b.lockOwnerDelete !== undefined &&
      Boolean(b.lockOwnerDelete) !== Boolean(payload.lockOwnerDelete)
    ) {
      throw new Error("Public bundle field 'lockOwnerDelete' does not match signed keyBinding");
    }
  }

  return payload;
}

/**
 * Sign a short-lived decrypt authorization bound to this exact normalized ciphertext
 * and ephemeral response public key (when `authorizedDecryptor` is set on the key).
 */
export async function signDecryptAuth(
  wallet,
  { keyId, ciphertext, responsePublicKey = null, returnMode = "pq", ttlSeconds = 120 }
) {
  const expiresAt = Math.floor(Date.now() / 1000) + ttlSeconds;
  const normalizedCt = {
    v: ciphertext.v,
    alg: ciphertext.alg,
    keyId: ciphertext.keyId ?? null,
    context: ciphertext.context ?? null,
    kemCt: ciphertext.kemCt,
    iv: ciphertext.iv,
    ct: ciphertext.ct,
  };
  const ciphertextHash = await sha256Hex(utf8(canonical(normalizedCt)));
  const responsePublicKeyHash = responsePublicKey ? await sha256Hex(utf8(responsePublicKey)) : null;
  const payload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq/decrypt-auth/v1",
    keyId,
    ciphertextHash,
    returnMode,
    responsePublicKeyHash,
    expiresAt,
  };
  const signature = await wallet.signMessage(canonical(payload));
  return { expiresAt, signature };
}

/**
 * Sign a short-lived rewrap authorization (when migrating a key that has
 * `authorizedDecryptor` bound in its wrappedSeed AAD).
 */
export async function signRewrapAuth(
  wallet,
  { keyId, oldPkpId, newPkpId, newMode, newAuthorizedDecryptor = null, ttlSeconds = 120 }
) {
  const expiresAt = Math.floor(Date.now() / 1000) + ttlSeconds;
  const payload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq/rewrap-auth/v1",
    keyId,
    oldPkpId: normalizeAddress(oldPkpId, "oldPkpId"),
    newPkpId: normalizeAddress(newPkpId, "newPkpId"),
    newMode,
    newAuthorizedDecryptor: newAuthorizedDecryptor
      ? normalizeAddress(newAuthorizedDecryptor, "newAuthorizedDecryptor")
      : null,
    expiresAt,
  };
  const signature = await wallet.signMessage(canonical(payload));
  return { expiresAt, signature };
}

/**
 * Sign a short-lived delete authorization (when permanently erasing a key that
 * has `authorizedDecryptor` bound in its wrappedSeed AAD).
 */
export async function signDeleteAuth(wallet, { keyId, ttlSeconds = 120 }) {
  const expiresAt = Math.floor(Date.now() / 1000) + ttlSeconds;
  const payload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq/delete-auth/v1",
    keyId,
    expiresAt,
  };
  const signature = await wallet.signMessage(canonical(payload));
  return { expiresAt, signature };
}

/**
 * Sign a short-lived action-allowlist rotation authorization (successor path
 * for locked keys that have `authorizedDecryptor` bound in their AAD).
 */
export async function signRotateActionsAuth(
  wallet,
  { keyId, allowedActionAddresses, ttlSeconds = 120 }
) {
  const expiresAt = Math.floor(Date.now() / 1000) + ttlSeconds;
  const normalized = [];
  for (const raw of allowedActionAddresses) {
    const addr = normalizeAddress(raw, "allowedActionAddresses[]");
    if (!normalized.includes(addr)) normalized.push(addr);
  }
  const payload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq/rotate-actions-auth/v1",
    keyId,
    allowedActionAddresses: normalized,
    expiresAt,
  };
  const signature = await wallet.signMessage(canonical(payload));
  return { expiresAt, signature };
}

/**
 * Mint a short-lived, single-use, tenant- & audience-bound operation grant from
 * `lit-payments` (`POST /pq/v1/grants`).
 *
 * - `op: "put" | "update" | "delete" | "rotate_actions"` requires account owner
 *   credentials (master API key or ChainSecured `X-Wallet-Auth`).
 * - `op: "fetch"` accepts either an account usage key or owner credentials.
 */
export async function mintOpGrant(
  storeUrl,
  apiKey,
  { op, actionAddress, keyId = null, pkpId = null, allowLock = false }
) {
  const base = storeUrl.replace(/\/+$/, "");
  const bodyObj = {
    op,
    action_address: normalizeAddress(actionAddress, "actionAddress"),
    allow_lock: Boolean(allowLock),
  };
  if (keyId != null) bodyObj.key_id = keyId;
  if (pkpId != null) bodyObj.pkp_id = normalizeAddress(pkpId, "pkpId");

  const res = await fetch(`${base}/pq/v1/grants`, {
    method: "POST",
    headers: {
      "X-Api-Key": apiKey,
      "Content-Type": "application/json",
    },
    body: JSON.stringify(bodyObj),
  });
  const body = await res.json();
  if (!res.ok || !body?.ok || !body.grant) {
    throw new Error(`mint grant (${op}) failed (${res.status}): ${JSON.stringify(body)}`);
  }
  return body;
}

// ---------------------------------------------------------------------------
// Internal helpers (identical to action/pqVault.js)
// ---------------------------------------------------------------------------

async function deriveDataKey(sharedSecret, kemCt, keyId) {
  const baseKey = await crypto.subtle.importKey("raw", sharedSecret, "HKDF", false, ["deriveKey"]);
  const info = utf8(`lit-pq/data/v1|${KEM_ALG}|AES-256-GCM|${keyId}`);
  return crypto.subtle.deriveKey(
    { name: "HKDF", hash: "SHA-256", salt: kemCt, info },
    baseKey,
    { name: "AES-GCM", length: 256 },
    false,
    ["encrypt", "decrypt"]
  );
}

function buildCiphertextAad(keyId, context) {
  return utf8(
    canonical({
      v: PROTOCOL_VERSION,
      domain: "lit-pq/ciphertext/v1",
      alg: DATA_ALG,
      keyId: keyId || null,
      context: context ?? null,
    })
  );
}

export function normalizeAddress(value, label = "address") {
  if (typeof value !== "string" || !/^0x[0-9a-fA-F]{40}$/.test(value.trim())) {
    throw new Error(`${label} must be a valid 0x-prefixed EVM address`);
  }
  return getAddress(value.trim()).toLowerCase();
}

export function canonical(value) {
  if (value === null || typeof value === "boolean" || typeof value === "string") {
    return JSON.stringify(value);
  }
  if (typeof value === "number" && Number.isSafeInteger(value) && !Object.is(value, -0)) {
    return String(value);
  }
  if (Array.isArray(value)) {
    // Visit holes as undefined so JSON transport cannot silently turn them into null.
    return "[" + Array.from(value, canonical).join(",") + "]";
  }
  if (value && typeof value === "object" && Object.getPrototypeOf(value) === Object.prototype) {
    const entries = Object.entries(value).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
    return "{" + entries.map(([k, v]) => JSON.stringify(k) + ":" + canonical(v)).join(",") + "}";
  }
  throw new Error("value is not canonical JSON");
}

export async function sha256Hex(bytes) {
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
  return bytesToHex(digest);
}

function utf8(str) {
  return new TextEncoder().encode(str);
}

export function parseHexBytes(value, expectedLen, label = "hex") {
  if (typeof value !== "string") throw new Error(`${label} must be hex string`);
  const clean = value.replace(/^0x/i, "");
  if (clean.length !== expectedLen * 2 || !/^[0-9a-fA-F]+$/.test(clean)) {
    throw new Error(`${label} must be ${expectedLen} bytes (${expectedLen * 2} hex chars)`);
  }
  const out = new Uint8Array(expectedLen);
  for (let i = 0; i < expectedLen; i++) {
    out[i] = parseInt(clean.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

export function bytesToHex(bytes) {
  let hex = "";
  for (let i = 0; i < bytes.length; i++) hex += bytes[i].toString(16).padStart(2, "0");
  return hex;
}

export function base64ToBytes(b64) {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

export function bytesToBase64(bytes) {
  let bin = "";
  for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
  return btoa(bin);
}
