// Lit Action: Post-Quantum Hybrid Encryption Vault (X-Wing = X25519 + ML-KEM-768)
//
// Protects data against Harvest Now, Decrypt Later (HNDL) without modifying Chipotle:
//
//   1. Truly random PQ keypair (never derived from Lit's EC key hierarchy):
//      During `keygen`, the TEE generates a fresh 32-byte random X-Wing seed via
//      `crypto.getRandomValues()`. Because the seed is NOT deterministically derived
//      from any secp256k1 key (neither `getLitActionPrivateKey` nor `getPrivateKey`),
//      breaking Lit/dstack's EC root on Q-Day cannot offline-derive the decryption key.
//
//   2. Unified two-tier key-wrapping (Option 1 + optional Option 2):
//      - Mode 1 ("pkp-only", default): the 32-byte seed is wrapped with AES-256-GCM
//        under HKDF-SHA256(pkpKey), tagged with `wrapSource: "dstack-k256-pkp/v1"`.
//      - Mode 2 ("split", hardened / zero-gap HNDL): caller also supplies an
//        independent 32-byte non-EC symmetric secret (`externalSecret` — e.g. from an
//        HSM/KMS, Argon2id passphrase, WebAuthn PRF, or Shamir share). The TEE mixes
//        HKDF-SHA256(pkpKey || externalSecret) and binds `mode: "split"` in GCM AAD.
//        Even if `wrappedSeed` leaks AND every EC key is broken on Q-Day, the seed
//        still cannot be unwrapped without `externalSecret`.
//      - Every envelope also binds a PKP-derived HMAC (`pkpMac`) so every decrypt,
//        rewrap, rotate_actions, and delete proves Chipotle on-chain PKP permission.
//
//   3. Direct TEE-to-Railway Private Key-Envelope Store (recommended):
//      When `storeUrl` is provided (MUST match the CID-pinned `ALLOWED_STORE_ORIGINS`
//      allowlist — arbitrary caller-supplied hosts are rejected to prevent relay):
//        - Every store op (`put`, `fetch`, `update`, `delete`, `rotate_actions`)
//          requires BOTH a short-lived, single-use, tenant- & audience-bound grant
//          minted via `POST /pq/v1/grants` AND a fresh audience-bound EIP-191
//          signature (`auth.alg: "eip191-secp256k1"`) from this action's CID key.
//        - Optional per-key non-EC `fetchSecretSha256` / `fetchSecret` gates live
//          fetches independently of Lit's EC root (and survives `PQ_STORE_DISABLE_EC_FETCH`).
//        - Optional owner-consented lock flags (`lockAllowlist`, `lockOwnerDelete`)
//          prevent owner allowlist injection or unilateral deletion, while
//          `op: "rotate_actions"` provides an action-signed successor migration path.
//      Omit `storeUrl` to fall back to returning/passing `wrappedSeed` manually
//      (for local tests or self-hosted storage).
//
//   4. End-to-end PQ transport:
//      - Encryption happens 100% client-side against `publicKey` (plaintext never
//        leaves the client).
//      - Decryption runs inside the TEE after gating, and re-encrypts the plaintext
//        to the caller's ephemeral X-Wing `responsePublicKey` before returning.
//
//   5. Zero-re-encryption upgrade path (`rewrap`), CID migration (`rotate_actions`),
//      and key erasure (`delete`):
//      Re-wrap the exact same X-Wing seed across modes, PKPs, or onto Lit's future
//      PQ-rooted KMS + Ethereum SLH-DSA / leanSPHINCS upgrade — without re-encrypting
//      stored ciphertexts.
//
// Operations (selected by `params.op`):
//   "keygen"         -> generate random X-Wing keypair, wrap seed, store in Railway (or return)
//   "decrypt"        -> fetch/unwrap seed, verify policy, decapsulate & decrypt, re-seal to caller
//   "rewrap"         -> unwrap seed from old PKP/mode, re-wrap under new PKP/mode, CAS-update store
//   "delete"         -> verify PKP possession + decryptor policy, hard-delete wrappedSeed
//   "rotate_actions" -> verify PKP possession + decryptor policy, rotate allowlisted CIDs on store
//
// Pinned ESM import from jsDelivr (fetched by Chipotle's Deno runtime; pin an inline
// `#sha384-...` fragment if you want strict subresource integrity inside the CID).
// Swap `ml_kem768_x25519` for `ml_kem768` or `ml_kem1024` from
// `@noble/post-quantum@0.7.1/ml-kem.js/+esm` if you prefer pure ML-KEM.
import { ml_kem768_x25519 } from "@noble/post-quantum@0.7.1/hybrid.js/+esm";

const PROTOCOL_VERSION = 1;
const KEM_ALG = "X-Wing";
const DATA_ALG = "X-Wing+AES-256-GCM";
const WRAP_SOURCE = "dstack-k256-pkp/v1";
const AUTH_ALG = "eip191-secp256k1";
const MAX_AUTH_TTL_SECONDS = 300;
const STORE_SIG_TTL_SECONDS = 90;
const CLOCK_SKEW_SECONDS = 30;
const STORE_FETCH_TIMEOUT_MS = 10_000;

// Optional: hardcode a single authorized decryptor address here to pin it directly
// into this action's immutable IPFS CID (defense-in-depth beyond per-key AAD).
const PINNED_DECRYPTOR_ADDRESS = "";

// Hardcoded allowlist of trusted PQ key-envelope store origins pinned into this
// action's immutable IPFS CID. Callers CANNOT redirect signed store requests to
// an arbitrary URL (preventing cross-tenant relay attacks). If you self-host
// `lit-payments`, edit this array (which intentionally produces a distinct CID).
const ALLOWED_STORE_ORIGINS = Object.freeze(["https://payments.litprotocol.com"]);

async function main(params) {
  if (!params || typeof params !== "object") {
    return { ok: false, error: "invalid_params" };
  }

  switch (params.op) {
    case "keygen":
      return handleKeygen(params);
    case "decrypt":
      return handleDecrypt(params);
    case "rewrap":
      return handleRewrap(params);
    case "delete":
      return handleDelete(params);
    case "rotate_actions":
      return handleRotateActions(params);
    default:
      return { ok: false, error: "unsupported_operation" };
  }
}

// ---------------------------------------------------------------------------
// 1. KEYGEN — Generate a fresh random X-Wing keypair inside the TEE
// ---------------------------------------------------------------------------
// js_params:
//   op                   "keygen"
//   pkpId                Vault PKP Ethereum address (in the same group as this action)
//   storeUrl             (recommended) Origin in ALLOWED_STORE_ORIGINS
//   storeGrant           (required when storeUrl is set) Single-use `op: "put"` grant
//   externalSecret       (optional) 32-byte hex non-EC secret -> enables "split" mode
//   fetchSecretSha256    (optional) 64-hex SHA-256 of a 32-byte non-EC fetch secret
//   authorizedDecryptor  (optional) EVM address locked into wrappedSeed AAD
//   lockAllowlist        (optional, bool) Freeze owner allowlist PATCH (requires allow_lock grant)
//   lockOwnerDelete      (optional, bool) Freeze owner DELETE (requires allow_lock grant)
//   keyExpiresAt         (optional, int)  Unix timestamp when locks expire (> now + 60)
//   returnWrappedSeed    (optional, bool) Opt-in offline backup copy in hosted mode (default false)
//   challenge            (optional) 32-byte hex caller nonce echoed in keyBinding
async function handleKeygen(params) {
  let externalSecret = null;
  let pkpBytes = null;
  let seed = null;

  try {
    const pkpId = normalizeAddress(params.pkpId, "pkpId");
    const authorizedDecryptor = normalizeOptionalDecryptor(params.authorizedDecryptor);
    const challenge =
      params.challenge == null ? null : requireHexBytes(params.challenge, 32, "challenge");
    const fetchSecretSha256 =
      params.fetchSecretSha256 == null ? null : requireLowerHex(params.fetchSecretSha256, 32, "fetchSecretSha256");
    const lockAllowlist = Boolean(params.lockAllowlist);
    const lockOwnerDelete = Boolean(params.lockOwnerDelete);
    const keyExpiresAt =
      params.keyExpiresAt == null ? null : requireSafeInteger(params.keyExpiresAt, "keyExpiresAt");
    const returnWrappedSeed = params.returnWrappedSeed === true;

    externalSecret =
      params.externalSecret == null
        ? null
        : parseHexBytes(params.externalSecret, 32, "externalSecret");
    const mode = externalSecret ? "split" : "pkp-only";
    const storeOrigin = resolveStoreOrigin(params.storeUrl);

    if (storeOrigin && (typeof params.storeGrant !== "string" || !params.storeGrant.trim())) {
      return { ok: false, error: "store_grant_required" };
    }

    // Generate 32 bytes of independent TEE entropy — NEVER derived from any EC key.
    seed = crypto.getRandomValues(new Uint8Array(ml_kem768_x25519.lengths.seed));
    const { publicKey } = ml_kem768_x25519.keygen(seed);
    const publicKeyB64 = bytesToBase64(publicKey);
    const keyId = bytesToHex(crypto.getRandomValues(new Uint8Array(16)));

    pkpBytes = await fetchPkpBytes(pkpId);
    const wrappedSeed = await wrapSeed({
      seed,
      pkpBytes,
      externalSecret,
      mode,
      wrapSource: WRAP_SOURCE,
      pkpId,
      keyId,
      authorizedDecryptor,
    });

    const actionWallet = new ethers.Wallet(await Lit.Actions.getLitActionPrivateKey());

    // Direct TEE POST to Railway private key-envelope store (wrappedSeed never
    // leaves the TEE <-> Railway boundary unless returnWrappedSeed is explicitly true).
    if (storeOrigin) {
      await storePutWrappedSeed({
        storeOrigin,
        storeGrant: params.storeGrant.trim(),
        actionWallet,
        keyId,
        pkpId,
        alg: KEM_ALG,
        mode,
        wrapSource: WRAP_SOURCE,
        publicKey: publicKeyB64,
        wrappedSeed,
        fetchSecretSha256,
        lockAllowlist,
        lockOwnerDelete,
        keyExpiresAt,
      });
    }

    // Sign a real-time authenticity binding with the action's CID-derived ECDSA key.
    // Note: signatures are verified NOW (before Q-Day) and do NOT expose or derive
    // the random X-Wing seed above.
    const keyBinding = await signKeyBinding(actionWallet, {
      keyId,
      mode,
      wrapSource: WRAP_SOURCE,
      pkpId,
      authorizedDecryptor,
      lockAllowlist: storeOrigin ? lockAllowlist : false,
      lockOwnerDelete: storeOrigin ? lockOwnerDelete : false,
      keyExpiresAt: storeOrigin ? keyExpiresAt : null,
      publicKey: publicKeyB64,
      challenge: challenge ? bytesToHex(challenge) : null,
    });

    const response = {
      ok: true,
      v: PROTOCOL_VERSION,
      alg: KEM_ALG,
      keyId,
      mode,
      wrapSource: WRAP_SOURCE,
      pkpId,
      authorizedDecryptor,
      hasFetchSecret: Boolean(fetchSecretSha256),
      lockAllowlist: storeOrigin ? lockAllowlist : false,
      lockOwnerDelete: storeOrigin ? lockOwnerDelete : false,
      keyExpiresAt: storeOrigin ? keyExpiresAt : null,
      publicKey: publicKeyB64,
      keyBinding,
      stored: Boolean(storeOrigin),
    };
    if (!storeOrigin || returnWrappedSeed) {
      response.wrappedSeed = wrappedSeed;
    }
    return response;
  } finally {
    zeroBytes(pkpBytes);
    zeroBytes(externalSecret);
    zeroBytes(seed);
  }
}

// ---------------------------------------------------------------------------
// 2. DECRYPT — Fetch/unwrap seed, gate access, decapsulate, re-seal to caller
// ---------------------------------------------------------------------------
// js_params:
//   op                      "decrypt"
//   pkpId                   Vault PKP Ethereum address
//   storeUrl                (hosted mode) Origin in ALLOWED_STORE_ORIGINS
//   fetchGrant              (hosted mode) Single-use `op: "fetch"` grant
//   fetchSecret             (optional) 32-byte hex non-EC secret if key requires one
//   keyId                   (hosted mode) 32-hex key identifier to fetch from storeUrl
//   wrappedSeed             (self-hosted mode) Wrapped-seed envelope supplied directly
//   ciphertext              Public X-Wing + AES-256-GCM ciphertext envelope
//   externalSecret          Required iff wrappedSeed.mode === "split"
//   responsePublicKey       (recommended) base64 ephemeral X-Wing public key (1216 B)
//   auth                    Required if authorizedDecryptor is set:
//                             { expiresAt, signature }
//   returnMode              "pq" (default, re-encrypted to responsePublicKey)
//                           | "sha256" (demo of TEE-only consumption: returns digest only)
//                           | "plaintext" (requires explicit allowPlaintext: true)
//   allowPlaintext          Must be true to use returnMode === "plaintext"
async function handleDecrypt(params) {
  let externalSecret = null;
  let pkpBytes = null;
  let seed = null;
  let sharedSecret = null;
  let plaintextBytes = null;

  try {
    const pkpId = normalizeAddress(params.pkpId, "pkpId");
    const ciphertext = validateCiphertextShape(params.ciphertext);
    const storeOrigin = resolveStoreOrigin(params.storeUrl);

    const returnMode = params.returnMode || "pq";
    let responsePubBytes = null;
    if (returnMode === "pq") {
      if (typeof params.responsePublicKey !== "string") {
        return { ok: false, error: "response_public_key_required" };
      }
      responsePubBytes = base64ToBytes(params.responsePublicKey);
      if (responsePubBytes.length !== ml_kem768_x25519.lengths.publicKey) {
        return { ok: false, error: "invalid_response_public_key_length" };
      }
    } else if (returnMode === "plaintext") {
      if (params.allowPlaintext !== true) {
        return { ok: false, error: "plaintext_response_not_allowed" };
      }
    } else if (returnMode !== "sha256") {
      return { ok: false, error: "invalid_return_mode" };
    }

    let rawWrappedSeed = params.wrappedSeed;
    if (storeOrigin) {
      if (typeof params.fetchGrant !== "string" || !params.fetchGrant.trim()) {
        return { ok: false, error: "fetch_grant_required" };
      }
      const keyId = requireKeyId(params.keyId || ciphertext.keyId);
      const actionWallet = new ethers.Wallet(await Lit.Actions.getLitActionPrivateKey());
      const fetched = await storeFetchWrappedSeed({
        storeOrigin,
        fetchGrant: params.fetchGrant.trim(),
        fetchSecret: params.fetchSecret ?? null,
        actionWallet,
        keyId,
      });
      rawWrappedSeed = fetched.wrappedSeed;
    }

    const wrappedSeed = validateWrappedSeedShape(rawWrappedSeed, pkpId);
    if (ciphertext.keyId && ciphertext.keyId !== wrappedSeed.keyId) {
      return { ok: false, error: "key_id_mismatch" };
    }

    // Enforce mode match BEFORE requesting the Vault PKP private key.
    if (wrappedSeed.mode === "split") {
      if (params.externalSecret == null) {
        return { ok: false, error: "external_secret_required" };
      }
      externalSecret = parseHexBytes(params.externalSecret, 32, "externalSecret");
    } else if (params.externalSecret != null) {
      return { ok: false, error: "unexpected_external_secret_for_pkp_only_mode" };
    }

    // Policy gate BEFORE requesting the Vault PKP private key ("request the key last").
    const requiredDecryptor = resolveRequiredDecryptor(wrappedSeed.authorizedDecryptor);
    if (requiredDecryptor) {
      const authOk = await verifyDecryptAuth({
        expectedSigner: requiredDecryptor,
        keyId: wrappedSeed.keyId,
        ciphertext,
        responsePublicKey: returnMode === "pq" ? params.responsePublicKey : null,
        returnMode,
        auth: params.auth,
      });
      if (!authOk) {
        return { ok: false, error: "access_denied" };
      }
    }

    try {
      pkpBytes = await fetchPkpBytes(pkpId);
      const macOk = await verifyPkpMac(pkpBytes, wrappedSeed);
      if (!macOk) {
        return { ok: false, error: "decryption_failed" };
      }
      seed = await unwrapSeed({ wrappedSeed, pkpBytes, externalSecret });

      const kemCt = base64ToBytes(ciphertext.kemCt);
      if (kemCt.length !== ml_kem768_x25519.lengths.cipherText) {
        return { ok: false, error: "invalid_kem_ciphertext_length" };
      }
      const iv = base64ToBytes(ciphertext.iv);
      if (iv.length !== 12) {
        return { ok: false, error: "invalid_iv_length" };
      }
      const ct = base64ToBytes(ciphertext.ct);

      // Reconstruct the KEM secret key from the unwrapped seed and decapsulate.
      const { secretKey } = ml_kem768_x25519.keygen(seed);
      try {
        sharedSecret = ml_kem768_x25519.decapsulate(kemCt, secretKey);
      } finally {
        zeroBytes(secretKey);
      }
      const dek = await deriveDataKey(sharedSecret, kemCt, ciphertext.keyId || "");
      const aad = buildCiphertextAad(ciphertext.keyId || null, ciphertext.context ?? null);

      plaintextBytes = new Uint8Array(
        await crypto.subtle.decrypt({ name: "AES-GCM", iv, additionalData: aad }, dek, ct)
      );

      if (returnMode === "sha256") {
        const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", plaintextBytes));
        return {
          ok: true,
          keyId: wrappedSeed.keyId,
          returnMode: "sha256",
          plaintextLength: plaintextBytes.length,
          plaintextSha256: bytesToHex(digest),
        };
      }

      if (returnMode === "plaintext") {
        return {
          ok: true,
          keyId: wrappedSeed.keyId,
          returnMode: "plaintext",
          plaintext: new TextDecoder().decode(plaintextBytes),
        };
      }

      // Default ("pq"): re-encrypt plaintext to caller's ephemeral X-Wing public key
      // so plaintext never crosses the network on decrypt either.
      const encryptedResponse = await pqEncryptBytes(responsePubBytes, plaintextBytes, {
        keyId: wrappedSeed.keyId,
        context: { domain: "lit-pq/response/v1", keyId: wrappedSeed.keyId },
      });

      return {
        ok: true,
        keyId: wrappedSeed.keyId,
        returnMode: "pq",
        encryptedResponse,
      };
    } catch (_err) {
      // Single generic error on cryptographic failure.
      return { ok: false, error: "decryption_failed" };
    }
  } finally {
    zeroBytes(pkpBytes);
    zeroBytes(externalSecret);
    zeroBytes(seed);
    zeroBytes(sharedSecret);
    zeroBytes(plaintextBytes);
  }
}

// ---------------------------------------------------------------------------
// 3. REWRAP — Migrate / upgrade wrappedSeed with ZERO ciphertext re-encryption
// ---------------------------------------------------------------------------
// js_params:
//   op                      "rewrap"
//   pkpId                   Current Vault PKP address
//   storeUrl                (hosted mode) Origin in ALLOWED_STORE_ORIGINS
//   fetchGrant              (hosted mode) Single-use `op: "fetch"` grant
//   updateGrant             (hosted mode) Single-use `op: "update"` grant
//   fetchSecret             (optional) 32-byte hex non-EC secret if key requires one
//   keyId                   (hosted mode) 32-hex key identifier to rewrap in-place
//   wrappedSeed             (self-hosted mode) Current wrappedSeed envelope
//   externalSecret          Current 32-byte hex secret (required iff current mode === "split")
//   newPkpId                (optional) Target PKP address (defaults to pkpId)
//   newExternalSecret       (optional) Target 32-byte hex secret (omit -> "pkp-only", provide -> "split")
//   newAuthorizedDecryptor  (optional) Target decryptor address (defaults to current)
//   auth                    Required if current wrappedSeed has authorizedDecryptor:
//                             { expiresAt, signature }
//   challenge               (optional) 32-byte hex nonce for refreshed keyBinding
async function handleRewrap(params) {
  let oldExternalSecret = null;
  let newExternalSecret = null;
  let oldPkpBytes = null;
  let newPkpBytes = null;
  let seed = null;

  try {
    const oldPkpId = normalizeAddress(params.pkpId, "pkpId");
    const newPkpId = params.newPkpId ? normalizeAddress(params.newPkpId, "newPkpId") : oldPkpId;
    const storeOrigin = resolveStoreOrigin(params.storeUrl);
    const challenge =
      params.challenge == null ? null : requireHexBytes(params.challenge, 32, "challenge");

    let actionWallet = null;
    let rawWrappedSeed = params.wrappedSeed;
    let prevWrappedSeedSha256 = null;
    let lockAllowlist = false;
    let lockOwnerDelete = false;
    let keyExpiresAt = null;

    if (storeOrigin) {
      if (typeof params.fetchGrant !== "string" || !params.fetchGrant.trim()) {
        return { ok: false, error: "fetch_grant_required" };
      }
      if (typeof params.updateGrant !== "string" || !params.updateGrant.trim()) {
        return { ok: false, error: "update_grant_required" };
      }
      const keyId = requireKeyId(params.keyId);
      actionWallet = new ethers.Wallet(await Lit.Actions.getLitActionPrivateKey());
      const fetched = await storeFetchWrappedSeed({
        storeOrigin,
        fetchGrant: params.fetchGrant.trim(),
        fetchSecret: params.fetchSecret ?? null,
        actionWallet,
        keyId,
      });
      rawWrappedSeed = fetched.wrappedSeed;
      prevWrappedSeedSha256 = fetched.wrappedSeedSha256;
      lockAllowlist = fetched.lockAllowlist;
      lockOwnerDelete = fetched.lockOwnerDelete;
      keyExpiresAt = fetched.expiresAt;
    }

    const wrappedSeed = validateWrappedSeedShape(rawWrappedSeed, oldPkpId);
    if (storeOrigin && !prevWrappedSeedSha256) {
      prevWrappedSeedSha256 = await sha256Hex(utf8(canonical(wrappedSeed)));
    }
    const newAuthorizedDecryptor =
      params.newAuthorizedDecryptor === undefined
        ? wrappedSeed.authorizedDecryptor
        : normalizeOptionalDecryptor(params.newAuthorizedDecryptor);

    if (wrappedSeed.mode === "split") {
      if (params.externalSecret == null) {
        return { ok: false, error: "external_secret_required" };
      }
      oldExternalSecret = parseHexBytes(params.externalSecret, 32, "externalSecret");
    } else if (params.externalSecret != null) {
      return { ok: false, error: "unexpected_external_secret_for_pkp_only_mode" };
    }

    newExternalSecret =
      params.newExternalSecret == null
        ? null
        : parseHexBytes(params.newExternalSecret, 32, "newExternalSecret");
    const newMode = newExternalSecret ? "split" : "pkp-only";

    // Prevent stripping or altering authorizedDecryptor without the current decryptor's signature.
    const requiredDecryptor = resolveRequiredDecryptor(wrappedSeed.authorizedDecryptor);
    if (requiredDecryptor) {
      const authOk = await verifyRewrapAuth({
        expectedSigner: requiredDecryptor,
        keyId: wrappedSeed.keyId,
        oldPkpId,
        newPkpId,
        newMode,
        newAuthorizedDecryptor,
        auth: params.auth,
      });
      if (!authOk) {
        return { ok: false, error: "access_denied" };
      }
    }

    try {
      oldPkpBytes = await fetchPkpBytes(oldPkpId);
      const macOk = await verifyPkpMac(oldPkpBytes, wrappedSeed);
      if (!macOk) {
        return { ok: false, error: "rewrap_failed" };
      }
      seed = await unwrapSeed({
        wrappedSeed,
        pkpBytes: oldPkpBytes,
        externalSecret: oldExternalSecret,
      });

      newPkpBytes = newPkpId === oldPkpId ? oldPkpBytes : await fetchPkpBytes(newPkpId);
      const { publicKey } = ml_kem768_x25519.keygen(seed);
      const publicKeyB64 = bytesToBase64(publicKey);

      const newWrappedSeed = await wrapSeed({
        seed,
        pkpBytes: newPkpBytes,
        externalSecret: newExternalSecret,
        mode: newMode,
        wrapSource: WRAP_SOURCE,
        pkpId: newPkpId,
        keyId: wrappedSeed.keyId,
        authorizedDecryptor: newAuthorizedDecryptor,
      });

      if (!actionWallet) {
        actionWallet = new ethers.Wallet(await Lit.Actions.getLitActionPrivateKey());
      }

      if (storeOrigin) {
        await storeUpdateWrappedSeed({
          storeOrigin,
          updateGrant: params.updateGrant.trim(),
          actionWallet,
          keyId: wrappedSeed.keyId,
          pkpId: newPkpId,
          mode: newMode,
          wrapSource: WRAP_SOURCE,
          prevWrappedSeedSha256,
          wrappedSeed: newWrappedSeed,
        });
      }

      const keyBinding = await signKeyBinding(actionWallet, {
        keyId: wrappedSeed.keyId,
        mode: newMode,
        wrapSource: WRAP_SOURCE,
        pkpId: newPkpId,
        authorizedDecryptor: newAuthorizedDecryptor,
        lockAllowlist,
        lockOwnerDelete,
        keyExpiresAt,
        publicKey: publicKeyB64,
        challenge: challenge ? bytesToHex(challenge) : null,
      });

      const response = {
        ok: true,
        v: PROTOCOL_VERSION,
        alg: KEM_ALG,
        keyId: wrappedSeed.keyId,
        mode: newMode,
        wrapSource: WRAP_SOURCE,
        pkpId: newPkpId,
        authorizedDecryptor: newAuthorizedDecryptor,
        lockAllowlist,
        lockOwnerDelete,
        keyExpiresAt,
        publicKey: publicKeyB64,
        keyBinding,
        stored: Boolean(storeOrigin),
      };
      if (!storeOrigin || params.returnWrappedSeed === true) {
        response.wrappedSeed = newWrappedSeed;
      }
      return response;
    } catch (_err) {
      return { ok: false, error: "rewrap_failed" };
    }
  } finally {
    if (newPkpBytes && newPkpBytes !== oldPkpBytes) zeroBytes(newPkpBytes);
    zeroBytes(oldPkpBytes);
    zeroBytes(oldExternalSecret);
    zeroBytes(newExternalSecret);
    zeroBytes(seed);
  }
}

// ---------------------------------------------------------------------------
// 4. DELETE — Permanently destroy stored wrappedSeed
// ---------------------------------------------------------------------------
// js_params:
//   op           "delete"
//   storeUrl     Origin in ALLOWED_STORE_ORIGINS
//   fetchGrant   Single-use `op: "fetch"` grant
//   deleteGrant  Single-use `op: "delete"` grant
//   fetchSecret  (optional) 32-byte hex non-EC secret if key requires one
//   keyId        32-hex key identifier to permanently erase
//   pkpId        Vault PKP address (verified via Chipotle on-chain PKP group + pkpMac)
//   auth         Required if the stored key has authorizedDecryptor set:
//                  { expiresAt, signature } over `lit-pq/delete-auth/v1`
async function handleDelete(params) {
  let pkpBytes = null;
  try {
    const storeOrigin = resolveStoreOrigin(params.storeUrl);
    if (!storeOrigin) {
      return { ok: false, error: "store_url_required" };
    }
    if (typeof params.fetchGrant !== "string" || !params.fetchGrant.trim()) {
      return { ok: false, error: "fetch_grant_required" };
    }
    if (typeof params.deleteGrant !== "string" || !params.deleteGrant.trim()) {
      return { ok: false, error: "delete_grant_required" };
    }
    const keyId = requireKeyId(params.keyId);
    const actionWallet = new ethers.Wallet(await Lit.Actions.getLitActionPrivateKey());

    // Fetch envelope first so we honor both `authorizedDecryptor` and `pkpMac`.
    const fetched = await storeFetchWrappedSeed({
      storeOrigin,
      fetchGrant: params.fetchGrant.trim(),
      fetchSecret: params.fetchSecret ?? null,
      actionWallet,
      keyId,
    });
    const expectedPkp = params.pkpId
      ? normalizeAddress(params.pkpId, "pkpId")
      : normalizeAddress(fetched.wrappedSeed.pkpId, "wrappedSeed.pkpId");
    const wrappedSeed = validateWrappedSeedShape(fetched.wrappedSeed, expectedPkp);

    const requiredDecryptor = resolveRequiredDecryptor(wrappedSeed.authorizedDecryptor);
    if (requiredDecryptor) {
      const authOk = await verifyDeleteAuth({
        expectedSigner: requiredDecryptor,
        keyId,
        auth: params.auth,
      });
      if (!authOk) {
        return { ok: false, error: "access_denied" };
      }
    }

    // Prove this caller's Lit account is authorized to use the Vault PKP inside
    // Chipotle AND that the PKP authenticates `wrappedSeed.pkpMac` before deleting.
    try {
      pkpBytes = await fetchPkpBytes(wrappedSeed.pkpId);
      const macOk = await verifyPkpMac(pkpBytes, wrappedSeed);
      if (!macOk) {
        return { ok: false, error: "access_denied" };
      }
    } catch (_err) {
      return { ok: false, error: "access_denied" };
    }

    await storeDeleteWrappedSeed({
      storeOrigin,
      deleteGrant: params.deleteGrant.trim(),
      actionWallet,
      keyId,
    });
    return { ok: true, deleted: true, keyId };
  } finally {
    zeroBytes(pkpBytes);
  }
}

// ---------------------------------------------------------------------------
// 5. ROTATE_ACTIONS — Action-signed successor allowlist path for locked keys
// ---------------------------------------------------------------------------
// js_params:
//   op                      "rotate_actions"
//   storeUrl                Origin in ALLOWED_STORE_ORIGINS
//   fetchGrant              Single-use `op: "fetch"` grant
//   rotateGrant             Single-use `op: "rotate_actions"` grant
//   fetchSecret             (optional) 32-byte hex non-EC secret if key requires one
//   keyId                   32-hex key identifier
//   pkpId                   Vault PKP address
//   allowedActionAddresses  Non-empty array of successor action EVM addresses (1..16)
//   auth                    Required if stored key has authorizedDecryptor set:
//                             { expiresAt, signature } over `lit-pq/rotate-actions-auth/v1`
async function handleRotateActions(params) {
  let pkpBytes = null;
  try {
    const storeOrigin = resolveStoreOrigin(params.storeUrl);
    if (!storeOrigin) {
      return { ok: false, error: "store_url_required" };
    }
    if (typeof params.fetchGrant !== "string" || !params.fetchGrant.trim()) {
      return { ok: false, error: "fetch_grant_required" };
    }
    if (typeof params.rotateGrant !== "string" || !params.rotateGrant.trim()) {
      return { ok: false, error: "rotate_grant_required" };
    }
    if (
      !Array.isArray(params.allowedActionAddresses) ||
      params.allowedActionAddresses.length === 0 ||
      params.allowedActionAddresses.length > 16
    ) {
      return { ok: false, error: "invalid_allowed_actions" };
    }
    const normalizedActions = [];
    for (const raw of params.allowedActionAddresses) {
      const addr = normalizeAddress(raw, "allowedActionAddresses[]");
      if (!normalizedActions.includes(addr)) normalizedActions.push(addr);
    }

    const keyId = requireKeyId(params.keyId);
    const actionWallet = new ethers.Wallet(await Lit.Actions.getLitActionPrivateKey());
    const fetched = await storeFetchWrappedSeed({
      storeOrigin,
      fetchGrant: params.fetchGrant.trim(),
      fetchSecret: params.fetchSecret ?? null,
      actionWallet,
      keyId,
    });
    const expectedPkp = params.pkpId
      ? normalizeAddress(params.pkpId, "pkpId")
      : normalizeAddress(fetched.wrappedSeed.pkpId, "wrappedSeed.pkpId");
    const wrappedSeed = validateWrappedSeedShape(fetched.wrappedSeed, expectedPkp);

    const requiredDecryptor = resolveRequiredDecryptor(wrappedSeed.authorizedDecryptor);
    if (requiredDecryptor) {
      const authOk = await verifyRotateActionsAuth({
        expectedSigner: requiredDecryptor,
        keyId,
        allowedActionAddresses: normalizedActions,
        auth: params.auth,
      });
      if (!authOk) {
        return { ok: false, error: "access_denied" };
      }
    }

    try {
      pkpBytes = await fetchPkpBytes(wrappedSeed.pkpId);
      const macOk = await verifyPkpMac(pkpBytes, wrappedSeed);
      if (!macOk) {
        return { ok: false, error: "access_denied" };
      }
    } catch (_err) {
      return { ok: false, error: "access_denied" };
    }

    await storeRotateActions({
      storeOrigin,
      rotateGrant: params.rotateGrant.trim(),
      actionWallet,
      keyId,
      allowedActionAddresses: normalizedActions,
    });
    return {
      ok: true,
      keyId,
      allowedActionAddresses: normalizedActions,
    };
  } finally {
    zeroBytes(pkpBytes);
  }
}

// ---------------------------------------------------------------------------
// Direct TEE <-> Railway PQ Key-Envelope Store Client (`/pq/v1/*`)
// ---------------------------------------------------------------------------

function resolveStoreOrigin(rawUrl) {
  if (rawUrl == null || rawUrl === "") return null;
  if (typeof rawUrl !== "string") {
    throw new Error("storeUrl must be a string");
  }
  const trimmed = rawUrl.trim();
  if (!trimmed) return null;

  const parsed = new URL(trimmed);
  if (parsed.username || parsed.password || parsed.search || parsed.hash) {
    throw new Error("storeUrl must be a plain origin with no credentials, query, or fragment");
  }
  if (parsed.pathname !== "" && parsed.pathname !== "/") {
    throw new Error("storeUrl must not include a path component");
  }
  const origin = parsed.origin;
  if (!ALLOWED_STORE_ORIGINS.includes(origin)) {
    throw new Error(`storeUrl origin ${origin} is not in CID-pinned ALLOWED_STORE_ORIGINS`);
  }
  return origin;
}

function extractGrantId(grantToken) {
  const dot = grantToken.indexOf(".");
  if (dot <= 0) throw new Error("malformed store grant");
  const payloadB64Url = grantToken.slice(0, dot);
  const payloadB64 = payloadB64Url.replace(/-/g, "+").replace(/_/g, "/");
  const padded = payloadB64 + "=".repeat((4 - (payloadB64.length % 4)) % 4);
  const claims = JSON.parse(new TextDecoder().decode(base64ToBytes(padded)));
  if (typeof claims?.grant_id !== "string" || !claims.grant_id) {
    throw new Error("store grant missing grant_id");
  }
  return claims.grant_id;
}

async function storePutWrappedSeed({
  storeOrigin,
  storeGrant,
  actionWallet,
  keyId,
  pkpId,
  alg,
  mode,
  wrapSource,
  publicKey,
  wrappedSeed,
  fetchSecretSha256,
  lockAllowlist,
  lockOwnerDelete,
  keyExpiresAt,
}) {
  const grantId = extractGrantId(storeGrant);
  const expiresAt = Math.floor(Date.now() / 1000) + STORE_SIG_TTL_SECONDS;
  const publicKeySha256 = await sha256Hex(utf8(publicKey));
  const wrappedSeedSha256 = await sha256Hex(utf8(canonical(wrappedSeed)));
  const authPayload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq-store/put/v1",
    aud: storeOrigin,
    grantId,
    keyId,
    pkpId,
    alg,
    mode,
    wrapSource,
    publicKeySha256,
    wrappedSeedSha256,
    fetchSecretSha256: fetchSecretSha256 ?? null,
    lockAllowlist,
    lockOwnerDelete,
    keyExpiresAt: keyExpiresAt ?? null,
    expiresAt,
  };
  const signature = await actionWallet.signMessage(canonical(authPayload));
  const res = await fetch(`${storeOrigin}/pq/v1/keys`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      grant: storeGrant,
      key_id: keyId,
      pkp_id: pkpId,
      alg,
      mode,
      wrap_source: wrapSource,
      public_key: publicKey,
      wrapped_seed: wrappedSeed,
      fetch_secret_sha256: fetchSecretSha256 ?? null,
      lock_allowlist: lockAllowlist,
      lock_owner_delete: lockOwnerDelete,
      expires_at: keyExpiresAt ?? null,
      auth: { alg: AUTH_ALG, expires_at: expiresAt, signature },
    }),
    redirect: "error",
    signal: AbortSignal.timeout(STORE_FETCH_TIMEOUT_MS),
  });
  const body = await res.json();
  if (!res.ok || !body?.ok) {
    throw new Error(`pq_store put failed (${res.status}): ${body?.error || "unknown"}`);
  }
}

async function storeFetchWrappedSeed({
  storeOrigin,
  fetchGrant,
  fetchSecret,
  actionWallet,
  keyId,
}) {
  const grantId = extractGrantId(fetchGrant);
  const expiresAt = Math.floor(Date.now() / 1000) + STORE_SIG_TTL_SECONDS;
  const authPayload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq-store/fetch/v1",
    aud: storeOrigin,
    grantId,
    keyId,
    expiresAt,
  };
  const signature = await actionWallet.signMessage(canonical(authPayload));
  const payload = {
    grant: fetchGrant,
    auth: { alg: AUTH_ALG, expires_at: expiresAt, signature },
  };
  if (fetchSecret != null && fetchSecret !== "") {
    payload.fetch_secret = fetchSecret;
  }
  const res = await fetch(`${storeOrigin}/pq/v1/keys/${keyId}/fetch`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
    redirect: "error",
    signal: AbortSignal.timeout(STORE_FETCH_TIMEOUT_MS),
  });
  const body = await res.json();
  if (!res.ok || !body?.ok || !body.wrapped_seed) {
    throw new Error(`pq_store fetch failed (${res.status}): ${body?.error || "unknown"}`);
  }
  return {
    wrappedSeed: body.wrapped_seed,
    wrappedSeedSha256: body.wrapped_seed_sha256 || null,
    lockAllowlist: Boolean(body.lock_allowlist),
    lockOwnerDelete: Boolean(body.lock_owner_delete),
    expiresAt: body.expires_at ?? null,
  };
}

async function storeUpdateWrappedSeed({
  storeOrigin,
  updateGrant,
  actionWallet,
  keyId,
  pkpId,
  mode,
  wrapSource,
  prevWrappedSeedSha256,
  wrappedSeed,
}) {
  const grantId = extractGrantId(updateGrant);
  const expiresAt = Math.floor(Date.now() / 1000) + STORE_SIG_TTL_SECONDS;
  const wrappedSeedSha256 = await sha256Hex(utf8(canonical(wrappedSeed)));
  const authPayload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq-store/update/v1",
    aud: storeOrigin,
    grantId,
    keyId,
    pkpId,
    mode,
    wrapSource,
    prevWrappedSeedSha256,
    wrappedSeedSha256,
    expiresAt,
  };
  const signature = await actionWallet.signMessage(canonical(authPayload));
  const res = await fetch(`${storeOrigin}/pq/v1/keys/${keyId}`, {
    method: "PUT",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      grant: updateGrant,
      pkp_id: pkpId,
      mode,
      wrap_source: wrapSource,
      prev_wrapped_seed_sha256: prevWrappedSeedSha256,
      wrapped_seed: wrappedSeed,
      auth: { alg: AUTH_ALG, expires_at: expiresAt, signature },
    }),
    redirect: "error",
    signal: AbortSignal.timeout(STORE_FETCH_TIMEOUT_MS),
  });
  const body = await res.json();
  if (!res.ok || !body?.ok) {
    throw new Error(`pq_store update failed (${res.status}): ${body?.error || "unknown"}`);
  }
}

async function storeDeleteWrappedSeed({ storeOrigin, deleteGrant, actionWallet, keyId }) {
  const grantId = extractGrantId(deleteGrant);
  const expiresAt = Math.floor(Date.now() / 1000) + STORE_SIG_TTL_SECONDS;
  const authPayload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq-store/delete/v1",
    aud: storeOrigin,
    grantId,
    keyId,
    expiresAt,
  };
  const signature = await actionWallet.signMessage(canonical(authPayload));
  const res = await fetch(`${storeOrigin}/pq/v1/keys/${keyId}/delete`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      grant: deleteGrant,
      auth: { alg: AUTH_ALG, expires_at: expiresAt, signature },
    }),
    redirect: "error",
    signal: AbortSignal.timeout(STORE_FETCH_TIMEOUT_MS),
  });
  const body = await res.json();
  if (!res.ok || !body?.ok) {
    throw new Error(`pq_store delete failed (${res.status}): ${body?.error || "unknown"}`);
  }
}

async function storeRotateActions({
  storeOrigin,
  rotateGrant,
  actionWallet,
  keyId,
  allowedActionAddresses,
}) {
  const grantId = extractGrantId(rotateGrant);
  const expiresAt = Math.floor(Date.now() / 1000) + STORE_SIG_TTL_SECONDS;
  const authPayload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq-store/rotate-actions/v1",
    aud: storeOrigin,
    grantId,
    keyId,
    allowedActionAddresses,
    expiresAt,
  };
  const signature = await actionWallet.signMessage(canonical(authPayload));
  const res = await fetch(`${storeOrigin}/pq/v1/keys/${keyId}/actions`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      grant: rotateGrant,
      allowed_action_addresses: allowedActionAddresses,
      auth: { alg: AUTH_ALG, expires_at: expiresAt, signature },
    }),
    redirect: "error",
    signal: AbortSignal.timeout(STORE_FETCH_TIMEOUT_MS),
  });
  const body = await res.json();
  if (!res.ok || !body?.ok) {
    throw new Error(`pq_store rotate_actions failed (${res.status}): ${body?.error || "unknown"}`);
  }
}

// ---------------------------------------------------------------------------
// Key-Wrapping, PKP Possession MAC & KEM-DEM Helpers (WebCrypto)
// ---------------------------------------------------------------------------

async function computePkpMac(pkpBytes, { keyId, pkpId }) {
  const baseKey = await crypto.subtle.importKey("raw", pkpBytes, "HKDF", false, ["deriveKey"]);
  const macKey = await crypto.subtle.deriveKey(
    {
      name: "HKDF",
      hash: "SHA-256",
      salt: utf8("lit-pq/pkp-mac-salt/v1"),
      info: utf8(`lit-pq/pkp-mac/v1|${pkpId}|${keyId}`),
    },
    baseKey,
    { name: "HMAC", hash: "SHA-256", length: 256 },
    false,
    ["sign"]
  );
  const tag = new Uint8Array(
    await crypto.subtle.sign("HMAC", macKey, utf8(`lit-pq/pkp-mac-msg/v1|${keyId}`))
  );
  return bytesToHex(tag);
}

async function verifyPkpMac(pkpBytes, wrappedSeed) {
  const expected = await computePkpMac(pkpBytes, {
    keyId: wrappedSeed.keyId,
    pkpId: wrappedSeed.pkpId,
  });
  return constantTimeEqualStr(expected, wrappedSeed.pkpMac);
}

async function deriveWrapKey(pkpBytes, externalSecret, { mode, wrapSource, pkpId, keyId }) {
  const ikm = mode === "split" ? concatBytes(pkpBytes, externalSecret) : pkpBytes;
  try {
    const baseKey = await crypto.subtle.importKey("raw", ikm, "HKDF", false, ["deriveKey"]);
    const salt = utf8(`lit-pq/wrap/v1/${mode}`);
    const info = utf8(`wrap-aes256gcm|${wrapSource}|${pkpId}|${keyId}|${KEM_ALG}`);
    return await crypto.subtle.deriveKey(
      { name: "HKDF", hash: "SHA-256", salt, info },
      baseKey,
      { name: "AES-GCM", length: 256 },
      false,
      ["encrypt", "decrypt"]
    );
  } finally {
    if (ikm !== pkpBytes) zeroBytes(ikm);
  }
}

function buildWrapAad({ mode, wrapSource, pkpId, keyId, authorizedDecryptor, pkpMac }) {
  return utf8(
    canonical({
      v: PROTOCOL_VERSION,
      domain: "lit-pq/wrapped-seed/v1",
      alg: KEM_ALG,
      mode,
      wrapSource,
      pkpId,
      keyId,
      authorizedDecryptor: authorizedDecryptor || null,
      pkpMac,
    })
  );
}

async function wrapSeed({
  seed,
  pkpBytes,
  externalSecret,
  mode,
  wrapSource,
  pkpId,
  keyId,
  authorizedDecryptor,
}) {
  const pkpMac = await computePkpMac(pkpBytes, { keyId, pkpId });
  const wrapKey = await deriveWrapKey(pkpBytes, externalSecret, {
    mode,
    wrapSource,
    pkpId,
    keyId,
  });
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const aad = buildWrapAad({ mode, wrapSource, pkpId, keyId, authorizedDecryptor, pkpMac });
  const ct = new Uint8Array(
    await crypto.subtle.encrypt({ name: "AES-GCM", iv, additionalData: aad }, wrapKey, seed)
  );
  return {
    v: PROTOCOL_VERSION,
    alg: KEM_ALG,
    mode,
    wrapSource,
    pkpId,
    keyId,
    authorizedDecryptor: authorizedDecryptor || null,
    pkpMac,
    iv: bytesToBase64(iv),
    ct: bytesToBase64(ct),
  };
}

async function unwrapSeed({ wrappedSeed, pkpBytes, externalSecret }) {
  const wrapKey = await deriveWrapKey(pkpBytes, externalSecret, {
    mode: wrappedSeed.mode,
    wrapSource: wrappedSeed.wrapSource,
    pkpId: wrappedSeed.pkpId,
    keyId: wrappedSeed.keyId,
  });
  const iv = base64ToBytes(wrappedSeed.iv);
  if (iv.length !== 12) throw new Error("invalid wrap iv");
  const ct = base64ToBytes(wrappedSeed.ct);
  const aad = buildWrapAad({
    mode: wrappedSeed.mode,
    wrapSource: wrappedSeed.wrapSource,
    pkpId: wrappedSeed.pkpId,
    keyId: wrappedSeed.keyId,
    authorizedDecryptor: wrappedSeed.authorizedDecryptor,
    pkpMac: wrappedSeed.pkpMac,
  });
  const plain = new Uint8Array(
    await crypto.subtle.decrypt({ name: "AES-GCM", iv, additionalData: aad }, wrapKey, ct)
  );
  if (plain.length !== ml_kem768_x25519.lengths.seed) {
    zeroBytes(plain);
    throw new Error("unexpected unwrapped seed length");
  }
  return plain;
}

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

async function pqEncryptBytes(publicKeyBytes, plaintextBytes, { keyId = null, context = null } = {}) {
  const { cipherText: kemCt, sharedSecret } = ml_kem768_x25519.encapsulate(publicKeyBytes);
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
    zeroBytes(sharedSecret);
  }
}

// ---------------------------------------------------------------------------
// Authenticity Binding & Access-Policy Verification (Real-Time Signatures)
// ---------------------------------------------------------------------------

async function signKeyBinding(
  actionWallet,
  {
    keyId,
    mode,
    wrapSource,
    pkpId,
    authorizedDecryptor,
    lockAllowlist,
    lockOwnerDelete,
    keyExpiresAt,
    publicKey,
    challenge,
  }
) {
  const payload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq/key-binding/v1",
    alg: KEM_ALG,
    keyId,
    mode,
    wrapSource,
    pkpId,
    authorizedDecryptor: authorizedDecryptor || null,
    lockAllowlist: Boolean(lockAllowlist),
    lockOwnerDelete: Boolean(lockOwnerDelete),
    keyExpiresAt: keyExpiresAt ?? null,
    publicKey,
    challenge: challenge || null,
  };
  const signature = await actionWallet.signMessage(canonical(payload));
  return {
    payload,
    signerAddress: actionWallet.address.toLowerCase(),
    signature,
  };
}

function resolveRequiredDecryptor(wrappedDecryptor) {
  if (PINNED_DECRYPTOR_ADDRESS) {
    return normalizeAddress(PINNED_DECRYPTOR_ADDRESS, "PINNED_DECRYPTOR_ADDRESS");
  }
  return wrappedDecryptor || null;
}

async function verifyDecryptAuth({
  expectedSigner,
  keyId,
  ciphertext,
  responsePublicKey,
  returnMode,
  auth,
}) {
  if (!auth || typeof auth !== "object" || typeof auth.signature !== "string") return false;
  if (!checkExpiryWindow(auth.expiresAt)) return false;

  const ciphertextHash = await sha256Hex(utf8(canonical(ciphertext)));
  const responsePublicKeyHash = responsePublicKey
    ? await sha256Hex(utf8(responsePublicKey))
    : null;

  const payload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq/decrypt-auth/v1",
    keyId,
    ciphertextHash,
    returnMode,
    responsePublicKeyHash,
    expiresAt: auth.expiresAt,
  };
  return verifyEip191(canonical(payload), auth.signature, expectedSigner);
}

async function verifyRewrapAuth({
  expectedSigner,
  keyId,
  oldPkpId,
  newPkpId,
  newMode,
  newAuthorizedDecryptor,
  auth,
}) {
  if (!auth || typeof auth !== "object" || typeof auth.signature !== "string") return false;
  if (!checkExpiryWindow(auth.expiresAt)) return false;

  const payload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq/rewrap-auth/v1",
    keyId,
    oldPkpId,
    newPkpId,
    newMode,
    newAuthorizedDecryptor: newAuthorizedDecryptor || null,
    expiresAt: auth.expiresAt,
  };
  return verifyEip191(canonical(payload), auth.signature, expectedSigner);
}

async function verifyDeleteAuth({ expectedSigner, keyId, auth }) {
  if (!auth || typeof auth !== "object" || typeof auth.signature !== "string") return false;
  if (!checkExpiryWindow(auth.expiresAt)) return false;

  const payload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq/delete-auth/v1",
    keyId,
    expiresAt: auth.expiresAt,
  };
  return verifyEip191(canonical(payload), auth.signature, expectedSigner);
}

async function verifyRotateActionsAuth({ expectedSigner, keyId, allowedActionAddresses, auth }) {
  if (!auth || typeof auth !== "object" || typeof auth.signature !== "string") return false;
  if (!checkExpiryWindow(auth.expiresAt)) return false;

  const payload = {
    v: PROTOCOL_VERSION,
    domain: "lit-pq/rotate-actions-auth/v1",
    keyId,
    allowedActionAddresses,
    expiresAt: auth.expiresAt,
  };
  return verifyEip191(canonical(payload), auth.signature, expectedSigner);
}

function checkExpiryWindow(expiresAt) {
  if (typeof expiresAt !== "number" || !Number.isSafeInteger(expiresAt)) return false;
  const now = Math.floor(Date.now() / 1000);
  if (expiresAt <= now - CLOCK_SKEW_SECONDS) return false;
  if (expiresAt > now + MAX_AUTH_TTL_SECONDS + CLOCK_SKEW_SECONDS) return false;
  return true;
}

function verifyEip191(message, signature, expectedAddress) {
  try {
    const recovered = ethers.utils.verifyMessage(message, signature);
    return recovered.toLowerCase() === expectedAddress.toLowerCase();
  } catch {
    return false;
  }
}

// ---------------------------------------------------------------------------
// Validation & Utility Helpers
// ---------------------------------------------------------------------------

async function fetchPkpBytes(pkpId) {
  const hex = (await Lit.Actions.getPrivateKey({ pkpId })).replace(/^0x/i, "");
  return parseHexBytes(hex, 32, "pkpPrivateKey");
}

function requireKeyId(value) {
  return requireLowerHex(value, 16, "keyId");
}

function requireLowerHex(value, lenBytes, label) {
  const re = new RegExp(`^[0-9a-f]{${lenBytes * 2}}$`);
  if (typeof value !== "string" || !re.test(value)) {
    throw new Error(`${label} must be ${lenBytes * 2} lowercase hex characters`);
  }
  return value;
}

function requireSafeInteger(value, label) {
  if (typeof value !== "number" || !Number.isSafeInteger(value)) {
    throw new Error(`${label} must be a safe integer`);
  }
  return value;
}

function normalizeAddress(value, label) {
  if (typeof value !== "string" || !/^0x[0-9a-fA-F]{40}$/.test(value.trim())) {
    throw new Error(`${label} must be a valid 0x-prefixed EVM address`);
  }
  // Canonicalize via getAddress (rejects ICAP/unprefixed forms and invalid checksums).
  return ethers.utils.getAddress(value.trim()).toLowerCase();
}

function normalizeOptionalDecryptor(value) {
  if (value == null || value === "") return null;
  return normalizeAddress(value, "authorizedDecryptor");
}

function validateWrappedSeedShape(ws, expectedPkpId) {
  if (!ws || typeof ws !== "object") throw new Error("wrappedSeed is required");
  if (ws.v !== PROTOCOL_VERSION || ws.alg !== KEM_ALG) {
    throw new Error("unsupported wrappedSeed version or algorithm");
  }
  if (ws.mode !== "pkp-only" && ws.mode !== "split") {
    throw new Error("invalid wrappedSeed mode");
  }
  if (typeof ws.wrapSource !== "string" || !/^[a-z0-9][a-z0-9._/-]{0,63}$/.test(ws.wrapSource)) {
    throw new Error("invalid wrappedSeed wrapSource");
  }
  const wsPkp = normalizeAddress(ws.pkpId, "wrappedSeed.pkpId");
  if (wsPkp !== expectedPkpId) {
    throw new Error("wrappedSeed.pkpId does not match pkpId");
  }
  requireKeyId(ws.keyId);
  const pkpMac = requireLowerHex(ws.pkpMac, 32, "wrappedSeed.pkpMac");
  if (typeof ws.iv !== "string" || typeof ws.ct !== "string") {
    throw new Error("invalid wrappedSeed iv/ct");
  }
  return {
    v: ws.v,
    alg: ws.alg,
    mode: ws.mode,
    wrapSource: ws.wrapSource,
    pkpId: wsPkp,
    keyId: ws.keyId,
    authorizedDecryptor: normalizeOptionalDecryptor(ws.authorizedDecryptor),
    pkpMac,
    iv: ws.iv,
    ct: ws.ct,
  };
}

function validateCiphertextShape(c) {
  if (!c || typeof c !== "object") throw new Error("ciphertext is required");
  if (c.v !== PROTOCOL_VERSION || c.alg !== DATA_ALG) {
    throw new Error("unsupported ciphertext version or algorithm");
  }
  if (typeof c.kemCt !== "string" || typeof c.iv !== "string" || typeof c.ct !== "string") {
    throw new Error("invalid ciphertext fields");
  }
  if (c.keyId != null) requireKeyId(c.keyId);
  return {
    v: c.v,
    alg: c.alg,
    keyId: c.keyId ?? null,
    context: c.context ?? null,
    kemCt: c.kemCt,
    iv: c.iv,
    ct: c.ct,
  };
}

function canonical(value) {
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

function constantTimeEqualStr(a, b) {
  if (typeof a !== "string" || typeof b !== "string" || a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) {
    diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  }
  return diff === 0;
}

async function sha256Hex(bytes) {
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
  return bytesToHex(digest);
}

function utf8(str) {
  return new TextEncoder().encode(str);
}

function requireHexBytes(value, expectedLen, label) {
  return parseHexBytes(value, expectedLen, label);
}

function parseHexBytes(value, expectedLen, label) {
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

function bytesToHex(bytes) {
  let hex = "";
  for (let i = 0; i < bytes.length; i++) hex += bytes[i].toString(16).padStart(2, "0");
  return hex;
}

function base64ToBytes(b64) {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

function bytesToBase64(bytes) {
  let bin = "";
  for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
  return btoa(bin);
}

function concatBytes(a, b) {
  const out = new Uint8Array(a.length + b.length);
  out.set(a, 0);
  out.set(b, a.length);
  return out;
}

function zeroBytes(buf) {
  if (buf instanceof Uint8Array) buf.fill(0);
}
