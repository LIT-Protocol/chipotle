// Local end-to-end test suite for `action/pqVault.js` + `client/pqCrypto.js`.
//
// Runs completely offline in Node.js (no Lit API key or network needed) by
// executing the REAL `action/pqVault.js` source inside a lightweight shim of
// Chipotle's runtime globals (`Lit.Actions` + ethers v5 surface).

import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { ml_kem768_x25519 } from "@noble/post-quantum/hybrid.js";
import { Wallet, isAddress, verifyMessage } from "ethers";
import {
  canonical,
  generateChallenge,
  generateEphemeralKeypair,
  generateExternalSecret,
  mintUploadGrant,
  pqDecryptLocal,
  pqEncrypt,
  sha256Hex,
  signDecryptAuth,
  signDeleteAuth,
  signRewrapAuth,
  verifyKeyBinding,
} from "../client/pqCrypto.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ACTION_PATH = path.join(__dirname, "..", "action", "pqVault.js");

/**
 * Compile `action/pqVault.js` against a mock Chipotle runtime (`Lit.Actions` + ethers v5).
 */
function loadActionHarness({ pkps, actionWallet }) {
  const raw = fs.readFileSync(ACTION_PATH, "utf8");
  const stripped = raw.replace(
    /^import\s+\{\s*ml_kem768_x25519\s*\}\s+from\s+"@noble\/post-quantum@[^"]+";\s*$/m,
    ""
  );
  assert.notEqual(stripped, raw, "Expected exact jsDelivr import line in action/pqVault.js");

  // Chipotle's runtime exposes ethers v5 (`ethers.Wallet`, `ethers.utils.*`).
  const ethersV5Shim = {
    Wallet,
    utils: {
      isAddress,
      verifyMessage,
    },
  };

  const Lit = {
    Actions: {
      async getPrivateKey({ pkpId }) {
        const key = pkps.get(pkpId.toLowerCase());
        if (!key) throw new Error(`PKP ${pkpId} not permitted in group`);
        return key;
      },
      async getLitActionPrivateKey() {
        return actionWallet.privateKey;
      },
    },
  };

  const factory = new Function("ml_kem768_x25519", "Lit", "ethers", `${stripped}\nreturn main;`);
  return factory(ml_kem768_x25519, Lit, ethersV5Shim);
}

function makeEnv() {
  const pkp1 = Wallet.createRandom();
  const pkp2 = Wallet.createRandom();
  const actionWallet = Wallet.createRandom();
  const pkps = new Map([
    [pkp1.address.toLowerCase(), pkp1.privateKey],
    [pkp2.address.toLowerCase(), pkp2.privateKey],
  ]);
  const main = loadActionHarness({ pkps, actionWallet });
  return { pkp1, pkp2, actionWallet, main };
}

test("Mode 1 (pkp-only): keygen -> verifyKeyBinding -> offline encrypt -> TEE decrypt -> ephemeral PQ open", async () => {
  const { pkp1, actionWallet, main } = makeEnv();
  const challenge = generateChallenge();

  const kg = await main({
    op: "keygen",
    pkpId: pkp1.address,
    challenge,
  });
  assert.equal(kg.ok, true);
  assert.equal(kg.mode, "pkp-only");
  assert.equal(kg.wrappedSeed.mode, "pkp-only");
  assert.equal(verifyKeyBinding(kg.keyBinding, actionWallet.address, challenge), true);

  // Wrong challenge or wrong action address must fail keyBinding verification.
  assert.throws(() => verifyKeyBinding(kg.keyBinding, actionWallet.address, "00".repeat(32)));
  assert.throws(() => verifyKeyBinding(kg.keyBinding, Wallet.createRandom().address, challenge));

  const secretText = "Harvest now, fail later — X-Wing + AES-256-GCM on Lit!";
  const ciphertext = await pqEncrypt(kg.publicKey, secretText, {
    keyId: kg.keyId,
    context: { doc: "report-2026" },
  });

  const eph = generateEphemeralKeypair();
  const dec = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    ciphertext,
    responsePublicKey: eph.publicKeyB64,
  });
  assert.equal(dec.ok, true);
  assert.equal(dec.returnMode, "pq");

  const opened = await pqDecryptLocal(eph.secretKey, dec.encryptedResponse);
  assert.equal(opened.text, secretText);
});

test("Randomness: two keygens on the exact same PKP produce distinct X-Wing keypairs", async () => {
  const { pkp1, main } = makeEnv();
  const kg1 = await main({ op: "keygen", pkpId: pkp1.address });
  const kg2 = await main({ op: "keygen", pkpId: pkp1.address });
  assert.notEqual(kg1.publicKey, kg2.publicKey);
  assert.notEqual(kg1.keyId, kg2.keyId);
});

test("Mode 2 (split): requires independent non-EC secret and resists downgrade + tampering", async () => {
  const { pkp1, main } = makeEnv();
  const externalSecret = generateExternalSecret();

  const kg = await main({
    op: "keygen",
    pkpId: pkp1.address,
    externalSecret,
  });
  assert.equal(kg.ok, true);
  assert.equal(kg.mode, "split");

  const secretText = "Zero-gap HNDL secret with independent 256-bit non-EC pepper";
  const ciphertext = await pqEncrypt(kg.publicKey, secretText, { keyId: kg.keyId });

  const eph = generateEphemeralKeypair();

  // Happy path with correct externalSecret
  const ok = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    ciphertext,
    externalSecret,
    responsePublicKey: eph.publicKeyB64,
  });
  assert.equal(ok.ok, true);
  const opened = await pqDecryptLocal(eph.secretKey, ok.encryptedResponse);
  assert.equal(opened.text, secretText);

  // Attack 1: omit externalSecret
  const missing = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    ciphertext,
    responsePublicKey: eph.publicKeyB64,
  });
  assert.equal(missing.ok, false);
  assert.equal(missing.error, "external_secret_required");

  // Attack 2: attempt mode downgrade by flipping wrappedSeed.mode to "pkp-only"
  const downgraded = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: { ...kg.wrappedSeed, mode: "pkp-only" },
    ciphertext,
    responsePublicKey: eph.publicKeyB64,
  });
  assert.equal(downgraded.ok, false);
  assert.equal(downgraded.error, "decryption_failed");

  // Attack 3: wrong externalSecret
  const wrongSecret = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    ciphertext,
    externalSecret: generateExternalSecret(),
    responsePublicKey: eph.publicKeyB64,
  });
  assert.equal(wrongSecret.ok, false);
  assert.equal(wrongSecret.error, "decryption_failed");

  // Attack 4: tamper ciphertext context AAD
  const tamperedContext = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    ciphertext: { ...ciphertext, context: { doc: "tampered" } },
    externalSecret,
    responsePublicKey: eph.publicKeyB64,
  });
  assert.equal(tamperedContext.ok, false);
  assert.equal(tamperedContext.error, "decryption_failed");
});

test("TEE-only consumption (returnMode: sha256) never returns plaintext", async () => {
  const { pkp1, main } = makeEnv();
  const kg = await main({ op: "keygen", pkpId: pkp1.address });
  const secretText = "stays-inside-enclave";
  const ciphertext = await pqEncrypt(kg.publicKey, secretText, { keyId: kg.keyId });

  const res = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    ciphertext,
    returnMode: "sha256",
  });
  assert.equal(res.ok, true);
  assert.equal(res.plaintext, undefined);
  assert.equal(res.plaintextLength, secretText.length);
  assert.equal(res.plaintextSha256, await sha256Hex(new TextEncoder().encode(secretText)));
});

test("Authorized decryptor gating: enforces EIP-191 auth and blocks AAD stripping & replay", async () => {
  const { pkp1, pkp2, main } = makeEnv();
  const owner = Wallet.createRandom();
  const attacker = Wallet.createRandom();

  const kg = await main({
    op: "keygen",
    pkpId: pkp1.address,
    authorizedDecryptor: owner.address,
  });
  assert.equal(kg.ok, true);
  assert.equal(kg.wrappedSeed.authorizedDecryptor, owner.address.toLowerCase());

  const ct1 = await pqEncrypt(kg.publicKey, "msg-1", { keyId: kg.keyId });
  const ct2 = await pqEncrypt(kg.publicKey, "msg-2", { keyId: kg.keyId });
  const eph = generateEphemeralKeypair();

  // No auth -> denied
  const noAuth = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    ciphertext: ct1,
    responsePublicKey: eph.publicKeyB64,
  });
  assert.equal(noAuth.ok, false);
  assert.equal(noAuth.error, "access_denied");

  // Attacker signature -> denied
  const badAuth = await signDecryptAuth(attacker, {
    keyId: kg.keyId,
    ciphertext: ct1,
    responsePublicKey: eph.publicKeyB64,
  });
  const wrongSigner = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    ciphertext: ct1,
    responsePublicKey: eph.publicKeyB64,
    auth: badAuth,
  });
  assert.equal(wrongSigner.ok, false);
  assert.equal(wrongSigner.error, "access_denied");

  // Attacker tries to strip authorizedDecryptor from wrappedSeed JSON -> GCM AAD fails
  const stripped = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: { ...kg.wrappedSeed, authorizedDecryptor: null },
    ciphertext: ct1,
    responsePublicKey: eph.publicKeyB64,
  });
  assert.equal(stripped.ok, false);
  assert.equal(stripped.error, "decryption_failed");

  // Valid owner auth for ct1 succeeds
  const ownerAuth = await signDecryptAuth(owner, {
    keyId: kg.keyId,
    ciphertext: ct1,
    responsePublicKey: eph.publicKeyB64,
  });
  const good = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    ciphertext: ct1,
    responsePublicKey: eph.publicKeyB64,
    auth: ownerAuth,
  });
  assert.equal(good.ok, true);
  assert.equal((await pqDecryptLocal(eph.secretKey, good.encryptedResponse)).text, "msg-1");

  // Replaying ownerAuth from ct1 against ct2 -> denied (ciphertextHash mismatch)
  const replayed = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    ciphertext: ct2,
    responsePublicKey: eph.publicKeyB64,
    auth: ownerAuth,
  });
  assert.equal(replayed.ok, false);
  assert.equal(replayed.error, "access_denied");

  // Unauthorized rewrap trying to strip authorizedDecryptor -> denied
  const badRewrap = await main({
    op: "rewrap",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    newPkpId: pkp2.address,
    newAuthorizedDecryptor: null,
  });
  assert.equal(badRewrap.ok, false);
  assert.equal(badRewrap.error, "access_denied");
});

test("Zero-re-encryption migration (rewrap): pkp-only/pkp1 -> split/pkp2 decrypts old ciphertext", async () => {
  const { pkp1, pkp2, actionWallet, main } = makeEnv();
  const owner = Wallet.createRandom();

  // 1. Start in Mode 1 ("pkp-only") on pkp1
  const kg = await main({
    op: "keygen",
    pkpId: pkp1.address,
    authorizedDecryptor: owner.address,
  });
  assert.equal(kg.ok, true);

  // 2. Encrypt historical data BEFORE migration
  const historicalData = "10 TB of historical data encrypted in 2026";
  const oldCiphertext = await pqEncrypt(kg.publicKey, historicalData, { keyId: kg.keyId });

  // 3. Migrate in-place to Mode 2 ("split") on pkp2 with a new independent non-EC secret
  const newExternalSecret = generateExternalSecret();
  const challenge = generateChallenge();
  const rewrapAuth = await signRewrapAuth(owner, {
    keyId: kg.keyId,
    oldPkpId: pkp1.address,
    newPkpId: pkp2.address,
    newMode: "split",
    newAuthorizedDecryptor: owner.address,
  });

  const rw = await main({
    op: "rewrap",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    newPkpId: pkp2.address,
    newExternalSecret,
    auth: rewrapAuth,
    challenge,
  });
  assert.equal(rw.ok, true);
  assert.equal(rw.mode, "split");
  assert.equal(rw.pkpId, pkp2.address.toLowerCase());
  // Exact same X-Wing public key!
  assert.equal(rw.publicKey, kg.publicKey);
  assert.equal(verifyKeyBinding(rw.keyBinding, actionWallet.address, challenge), true);

  // 4. Decrypt the ORIGINAL ciphertext (zero re-encryption!) using the new wrappedSeed
  const eph = generateEphemeralKeypair();
  const decAuth = await signDecryptAuth(owner, {
    keyId: kg.keyId,
    ciphertext: oldCiphertext,
    responsePublicKey: eph.publicKeyB64,
  });
  const dec = await main({
    op: "decrypt",
    pkpId: pkp2.address,
    wrappedSeed: rw.wrappedSeed,
    ciphertext: oldCiphertext,
    externalSecret: newExternalSecret,
    responsePublicKey: eph.publicKeyB64,
    auth: decAuth,
  });
  assert.equal(dec.ok, true);
  assert.equal((await pqDecryptLocal(eph.secretKey, dec.encryptedResponse)).text, historicalData);
});

/**
 * Minimal in-process HTTP server mirroring `lit-payments/src/pq_store/routes.rs`
 * verbatim (HMAC upload grants, EIP-191 action-identity verification, replay
 * protection, and allowlisted action checks).
 */
async function startMockPqStoreServer() {
  const grantKey = crypto.randomBytes(32);
  const rows = new Map();
  const usedGrants = new Set();
  const seenNonces = new Set();

  const b64url = (buf) =>
    Buffer.from(buf).toString("base64").replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  const unb64url = (str) => {
    const s = str.replace(/-/g, "+").replace(/_/g, "/");
    return Buffer.from(s + "=".repeat((4 - (s.length % 4)) % 4), "base64");
  };
  const hmacGrant = (payloadB64) =>
    crypto.createHmac("sha256", grantKey).update("lit-pq-store/grant-v1:").update(payloadB64).digest();

  const server = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = chunks.length ? JSON.parse(Buffer.concat(chunks).toString("utf8")) : {};
    const send = (status, json) => {
      res.writeHead(status, { "Content-Type": "application/json", "Cache-Control": "no-store" });
      res.end(JSON.stringify(json));
    };

    const url = new URL(req.url, "http://127.0.0.1");

    // 1. POST /pq/v1/upload_grant
    if (req.method === "POST" && url.pathname === "/pq/v1/upload_grant") {
      if (!req.headers["x-api-key"]) return send(401, { ok: false, error: "unauthorized" });
      const claims = {
        v: 1,
        grant_id: crypto.randomBytes(16).toString("hex"),
        owner_wallet: "0x1111111111111111111111111111111111111111",
        action_address: body.action_address.toLowerCase(),
        pkp_id: body.pkp_id ? body.pkp_id.toLowerCase() : null,
        expires_at: Math.floor(Date.now() / 1000) + 300,
      };
      const payloadB64 = b64url(JSON.stringify(claims));
      const token = `${payloadB64}.${b64url(hmacGrant(payloadB64))}`;
      return send(200, { ok: true, upload_grant: token, grant_id: claims.grant_id });
    }

    // 2. POST /pq/v1/keys (direct TEE post)
    if (req.method === "POST" && url.pathname === "/pq/v1/keys") {
      const [payloadB64, sigB64] = String(body.upload_grant || "").split(".");
      if (!sigB64 || !crypto.timingSafeEqual(unb64url(sigB64), hmacGrant(payloadB64))) {
        return send(401, { ok: false, error: "invalid_upload_grant" });
      }
      const grant = JSON.parse(unb64url(payloadB64).toString("utf8"));
      if (usedGrants.has(grant.grant_id)) return send(409, { ok: false, error: "grant_already_used" });

      const wrappedSha = await sha256Hex(new TextEncoder().encode(canonical(body.wrapped_seed)));
      const msg = canonical({
        v: 1,
        domain: "lit-pq-store/put/v1",
        grantId: grant.grant_id,
        keyId: body.key_id,
        pkpId: body.pkp_id.toLowerCase(),
        mode: body.mode,
        wrappedSeedSha256: wrappedSha,
        expiresAt: body.auth.expires_at,
      });
      const signer = verifyMessage(msg, body.auth.signature).toLowerCase();
      if (signer !== grant.action_address) return send(403, { ok: false, error: "action_mismatch" });

      usedGrants.add(grant.grant_id);
      rows.set(body.key_id, {
        key_id: body.key_id,
        pkp_id: body.pkp_id.toLowerCase(),
        alg: body.alg,
        mode: body.mode,
        allowed_action_addresses: [grant.action_address],
        wrapped_seed: body.wrapped_seed,
      });
      return send(201, { ok: true, key_id: body.key_id });
    }

    // 3. POST /pq/v1/keys/<id>/fetch
    const fetchMatch = url.pathname.match(/^\/pq\/v1\/keys\/([0-9a-f]{32})\/fetch$/);
    if (req.method === "POST" && fetchMatch) {
      const keyId = fetchMatch[1];
      const msg = canonical({
        v: 1,
        domain: "lit-pq-store/fetch/v1",
        keyId,
        nonce: body.auth.nonce,
        expiresAt: body.auth.expires_at,
      });
      const signer = verifyMessage(msg, body.auth.signature).toLowerCase();
      const row = rows.get(keyId);
      if (!row || !row.allowed_action_addresses.includes(signer)) {
        return send(403, { ok: false, error: "forbidden" });
      }
      const rk = `fetch:${keyId}:${body.auth.nonce}`;
      if (seenNonces.has(rk)) return send(409, { ok: false, error: "nonce_replayed" });
      seenNonces.add(rk);
      return send(200, { ok: true, key_id: keyId, wrapped_seed: row.wrapped_seed });
    }

    // 4. PUT /pq/v1/keys/<id>
    const putMatch = url.pathname.match(/^\/pq\/v1\/keys\/([0-9a-f]{32})$/);
    if (req.method === "PUT" && putMatch) {
      const keyId = putMatch[1];
      const row = rows.get(keyId);
      const wrappedSha = await sha256Hex(new TextEncoder().encode(canonical(body.wrapped_seed)));
      const msg = canonical({
        v: 1,
        domain: "lit-pq-store/update/v1",
        keyId,
        pkpId: body.pkp_id.toLowerCase(),
        mode: body.mode,
        wrappedSeedSha256: wrappedSha,
        nonce: body.auth.nonce,
        expiresAt: body.auth.expires_at,
      });
      const signer = verifyMessage(msg, body.auth.signature).toLowerCase();
      if (!row || !row.allowed_action_addresses.includes(signer)) {
        return send(403, { ok: false, error: "forbidden" });
      }
      row.pkp_id = body.pkp_id.toLowerCase();
      row.mode = body.mode;
      row.wrapped_seed = body.wrapped_seed;
      return send(200, { ok: true, key_id: keyId });
    }

    // 5. POST /pq/v1/keys/<id>/delete
    const delMatch = url.pathname.match(/^\/pq\/v1\/keys\/([0-9a-f]{32})\/delete$/);
    if (req.method === "POST" && delMatch) {
      const keyId = delMatch[1];
      const row = rows.get(keyId);
      const msg = canonical({
        v: 1,
        domain: "lit-pq-store/delete/v1",
        keyId,
        nonce: body.auth.nonce,
        expiresAt: body.auth.expires_at,
      });
      const signer = verifyMessage(msg, body.auth.signature).toLowerCase();
      if (!row || !row.allowed_action_addresses.includes(signer)) {
        return send(403, { ok: false, error: "forbidden" });
      }
      rows.delete(keyId);
      return send(200, { ok: true, deleted: true, key_id: keyId });
    }

    send(404, { ok: false, error: "not_found" });
  });

  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  return {
    url: `http://127.0.0.1:${port}`,
    close: () => new Promise((resolve) => server.close(resolve)),
  };
}

test("Direct TEE Store (/pq/v1/*): keygen POST -> decrypt FETCH -> rogue action rejected -> rewrap PUT -> delete", async () => {
  const store = await startMockPqStoreServer();
  try {
    const { pkp1, pkp2, actionWallet, main } = makeEnv();
    const owner = Wallet.createRandom();

    // 1. Client mints single-use upload grant pinned to actionWallet + pkp1
    const grantRes = await mintUploadGrant(store.url, "test-api-key", {
      actionAddress: actionWallet.address,
      pkpId: pkp1.address,
    });

    // 2. Action runs keygen and POSTs wrappedSeed DIRECTLY to store — never returned to caller!
    const challenge = generateChallenge();
    const kg = await main({
      op: "keygen",
      pkpId: pkp1.address,
      storeUrl: store.url,
      uploadGrant: grantRes.upload_grant,
      authorizedDecryptor: owner.address,
      challenge,
    });
    assert.equal(kg.ok, true);
    assert.equal(kg.stored, true);
    assert.equal(kg.wrappedSeed, undefined, "wrappedSeed must NOT be returned in hosted store mode");
    assert.equal(verifyKeyBinding(kg.keyBinding, actionWallet.address, challenge), true);

    // 3. Offline client-side encrypt
    const secretText = "Stored on Railway, never touched the client!";
    const ct = await pqEncrypt(kg.publicKey, secretText, { keyId: kg.keyId });

    // 4. Action decrypts by fetching wrappedSeed directly from store
    const eph1 = generateEphemeralKeypair();
    const decAuth1 = await signDecryptAuth(owner, {
      keyId: kg.keyId,
      ciphertext: ct,
      responsePublicKey: eph1.publicKeyB64,
    });
    const dec1 = await main({
      op: "decrypt",
      pkpId: pkp1.address,
      keyId: kg.keyId,
      storeUrl: store.url,
      ciphertext: ct,
      responsePublicKey: eph1.publicKeyB64,
      auth: decAuth1,
    });
    assert.equal(dec1.ok, true);
    assert.equal((await pqDecryptLocal(eph1.secretKey, dec1.encryptedResponse)).text, secretText);

    // 5. A rogue action (different CID -> different actionWallet) is blocked with 403 by the store!
    const rogueMain = loadActionHarness({
      pkps: new Map([[pkp1.address.toLowerCase(), pkp1.privateKey]]),
      actionWallet: Wallet.createRandom(),
    });
    await assert.rejects(
      () =>
        rogueMain({
          op: "decrypt",
          pkpId: pkp1.address,
          keyId: kg.keyId,
          storeUrl: store.url,
          ciphertext: ct,
          responsePublicKey: eph1.publicKeyB64,
          auth: decAuth1,
        }),
      /pq_store fetch failed \(403\)/
    );

    // 6. Direct TEE rewrap: pkp1/pkp-only -> pkp2/split, updating Railway atomically
    const externalSecret = generateExternalSecret();
    const rwAuth = await signRewrapAuth(owner, {
      keyId: kg.keyId,
      oldPkpId: pkp1.address,
      newPkpId: pkp2.address,
      newMode: "split",
      newAuthorizedDecryptor: owner.address,
    });
    const rw = await main({
      op: "rewrap",
      pkpId: pkp1.address,
      keyId: kg.keyId,
      storeUrl: store.url,
      newPkpId: pkp2.address,
      newExternalSecret: externalSecret,
      auth: rwAuth,
    });
    assert.equal(rw.ok, true);
    assert.equal(rw.stored, true);
    assert.equal(rw.wrappedSeed, undefined);
    assert.equal(rw.publicKey, kg.publicKey);

    // Original ciphertext still opens using pkp2 + externalSecret fetched directly from store!
    const eph2 = generateEphemeralKeypair();
    const decAuth2 = await signDecryptAuth(owner, {
      keyId: kg.keyId,
      ciphertext: ct,
      responsePublicKey: eph2.publicKeyB64,
    });
    const dec2 = await main({
      op: "decrypt",
      pkpId: pkp2.address,
      keyId: kg.keyId,
      storeUrl: store.url,
      ciphertext: ct,
      externalSecret,
      responsePublicKey: eph2.publicKeyB64,
      auth: decAuth2,
    });
    assert.equal(dec2.ok, true);
    assert.equal((await pqDecryptLocal(eph2.secretKey, dec2.encryptedResponse)).text, secretText);

    // 7. Forward secrecy: unauthorized delete fails, authorized delete permanently erases key
    const badDel = await main({
      op: "delete",
      pkpId: pkp2.address,
      keyId: kg.keyId,
      storeUrl: store.url,
    });
    assert.equal(badDel.ok, false);
    assert.equal(badDel.error, "access_denied");

    const delAuth = await signDeleteAuth(owner, { keyId: kg.keyId });
    const goodDel = await main({
      op: "delete",
      pkpId: pkp2.address,
      keyId: kg.keyId,
      storeUrl: store.url,
      auth: delAuth,
    });
    assert.equal(goodDel.ok, true);
    assert.equal(goodDel.deleted, true);

    // After deletion, subsequent fetch fails with 403
    await assert.rejects(
      () =>
        main({
          op: "decrypt",
          pkpId: pkp2.address,
          keyId: kg.keyId,
          storeUrl: store.url,
          ciphertext: ct,
          externalSecret,
          responsePublicKey: eph2.publicKeyB64,
          auth: decAuth2,
        }),
      /pq_store fetch failed \(403\)/
    );
  } finally {
    await store.close();
  }
});
