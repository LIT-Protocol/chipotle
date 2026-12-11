// Client-side Post-Quantum Hybrid Encryption (X-Wing = X25519 + ML-KEM-768)
// + AES-256-GCM envelope helpers.
//
// Runs 100% offline in Node.js (20+) or any modern browser — no Lit SDK needed.
// Wire formats, HKDF parameters, and canonical JSON AAD match `action/pqVault.js`
// byte-for-byte.

import { ml_kem768_x25519 } from "@noble/post-quantum/hybrid.js";
import { verifyMessage } from "ethers";

export const PROTOCOL_VERSION = 1;
export const KEM_ALG = "X-Wing";
export const DATA_ALG = "X-Wing+AES-256-GCM";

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
  }
}

/**
 * Decrypt an X-Wing + AES-256-GCM envelope locally using a 32-byte X-Wing secret key
 * (used by the client to open the TEE's ephemeral encrypted decrypt response).
 */
export async function pqDecryptLocal(secretKeyBytes, envelope) {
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
    const plainBytes = new Uint8Array(
      await crypto.subtle.decrypt({ name: "AES-GCM", iv, additionalData: aad }, dek, ct)
    );
    return {
      bytes: plainBytes,
      text: new TextDecoder().decode(plainBytes),
    };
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
 * Generate a random 32-byte hex challenge for fresh key-binding verification.
 */
export function generateChallenge() {
  return bytesToHex(crypto.getRandomValues(new Uint8Array(32)));
}

/**
 * Verify that a `keyBinding` returned by `keygen` or `rewrap` was genuinely signed
 * by the expected Lit Action identity address (obtained directly from Lit).
 */
export function verifyKeyBinding(keyBinding, expectedActionAddress, expectedChallenge = null) {
  if (!keyBinding || !keyBinding.payload || !keyBinding.signature) {
    throw new Error("Missing keyBinding fields");
  }
  const { payload, signature } = keyBinding;
  if (payload.domain !== "lit-pq/key-binding/v1" || payload.v !== PROTOCOL_VERSION) {
    throw new Error("Unexpected keyBinding domain or version");
  }
  if (expectedChallenge !== null && payload.challenge !== expectedChallenge) {
    throw new Error("keyBinding challenge mismatch (possible replay)");
  }
  const recovered = verifyMessage(canonical(payload), signature);
  if (recovered.toLowerCase() !== expectedActionAddress.toLowerCase()) {
    throw new Error(
      `keyBinding signer mismatch: expected ${expectedActionAddress}, got ${recovered}`
    );
  }
  return true;
}

/**
 * Sign a short-lived decrypt authorization bound to this exact ciphertext and
 * ephemeral response public key (when `authorizedDecryptor` is set on the key).
 */
export async function signDecryptAuth(
  wallet,
  { keyId, ciphertext, responsePublicKey = null, returnMode = "pq", ttlSeconds = 120 }
) {
  const expiresAt = Math.floor(Date.now() / 1000) + ttlSeconds;
  const ciphertextHash = await sha256Hex(utf8(canonical(ciphertext)));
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
    oldPkpId: oldPkpId.toLowerCase(),
    newPkpId: newPkpId.toLowerCase(),
    newMode,
    newAuthorizedDecryptor: newAuthorizedDecryptor ? newAuthorizedDecryptor.toLowerCase() : null,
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
 * Mint a short-lived, single-use upload grant from `lit-payments` (`/pq/v1/upload_grant`)
 * pinned to a specific Lit Action CID identity (`actionAddress`) and optional Vault PKP.
 */
export async function mintUploadGrant(storeUrl, apiKey, { actionAddress, pkpId = null }) {
  const base = storeUrl.replace(/\/+$/, "");
  const res = await fetch(`${base}/pq/v1/upload_grant`, {
    method: "POST",
    headers: {
      "X-Api-Key": apiKey,
      "Content-Type": "application/json",
    },
    body: JSON.stringify({
      action_address: actionAddress,
      pkp_id: pkpId,
    }),
  });
  const body = await res.json();
  if (!res.ok || !body?.ok || !body.upload_grant) {
    throw new Error(`upload_grant failed (${res.status}): ${JSON.stringify(body)}`);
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

export function canonical(value) {
  if (value === null || typeof value === "boolean" || typeof value === "string") {
    return JSON.stringify(value);
  }
  if (typeof value === "number" && Number.isSafeInteger(value) && !Object.is(value, -0)) {
    return String(value);
  }
  if (Array.isArray(value)) {
    return "[" + value.map(canonical).join(",") + "]";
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
