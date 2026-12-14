// Local end-to-end test suite for `action/pqVault.js` + `client/pqCrypto.js`.
//
// Runs completely offline in Node.js (no Lit API key or network needed) by
// executing the REAL `action/pqVault.js` source inside a lightweight shim that
// adapts our dev dependency (`ethers` v6) to Chipotle's ethers v5 surface
// (`ethers.Wallet`, `ethers.utils.{getAddress, isAddress, verifyMessage}`).

import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { ml_kem768_x25519 } from "@noble/post-quantum/hybrid.js";
import { Wallet, getAddress, isAddress, verifyMessage } from "ethers";
import {
  WRAP_SOURCE,
  canonical,
  generateChallenge,
  generateEphemeralKeypair,
  generateExternalSecret,
  generateFetchSecret,
  hashFetchSecret,
  mintOpGrant,
  pqDecryptLocal,
  pqEncrypt,
  sha256Hex,
  signDecryptAuth,
  signDeleteAuth,
  signRewrapAuth,
  signRotateActionsAuth,
  verifyKeyBinding,
} from "../client/pqCrypto.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ACTION_PATH = path.join(__dirname, "..", "action", "pqVault.js");

/**
 * Compile `action/pqVault.js` against a mock Chipotle runtime (`Lit.Actions` + ethers v5 shim).
 * Pass `testAllowedStoreOrigin` ONLY when testing against a local mock `/pq/v1` server
 * (mirrors editing `ALLOWED_STORE_ORIGINS` for a self-hosted store, which changes the CID).
 */
function loadActionHarness({ pkps, actionWallet, testAllowedStoreOrigin = null }) {
  const raw = fs.readFileSync(ACTION_PATH, "utf8");
  let source = raw.replace(
    /^import\s+\{\s*ml_kem768_x25519\s*\}\s+from\s+"@noble\/post-quantum@[^"]+";\s*$/m,
    ""
  );
  assert.notEqual(source, raw, "Expected exact jsDelivr import line in action/pqVault.js");

  if (testAllowedStoreOrigin) {
    const replaced = source.replace(
      'const ALLOWED_STORE_ORIGINS = Object.freeze(["https://payments.litprotocol.com"]);',
      `const ALLOWED_STORE_ORIGINS = Object.freeze(["https://payments.litprotocol.com", ${JSON.stringify(testAllowedStoreOrigin)}]);`
    );
    assert.notEqual(replaced, source, "Expected exact ALLOWED_STORE_ORIGINS line in action/pqVault.js");
    source = replaced;
  }

  // Adapts ethers v6 exports to Chipotle's Deno runtime ethers v5 surface.
  const ethersV5SurfaceShim = {
    Wallet,
    utils: {
      getAddress,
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

  const factory = new Function("ml_kem768_x25519", "Lit", "ethers", `${source}\nreturn main;`);
  return factory(ml_kem768_x25519, Lit, ethersV5SurfaceShim);
}

function makeEnv({ testAllowedStoreOrigin = null } = {}) {
  const pkp1 = Wallet.createRandom();
  const pkp2 = Wallet.createRandom();
  const actionWallet = Wallet.createRandom();
  const pkps = new Map([
    [pkp1.address.toLowerCase(), pkp1.privateKey],
    [pkp2.address.toLowerCase(), pkp2.privateKey],
  ]);
  const main = loadActionHarness({ pkps, actionWallet, testAllowedStoreOrigin });
  return { pkp1, pkp2, actionWallet, main };
}

test("Shared JS/Rust canonical JSON vectors match lit-payments byte-for-byte", async () => {
  // Exact vectors verified in lit-payments/src/pq_store/crypto.rs::canonical_json_shared_cross_language_vectors.
  const v1 = {
    z: 1,
    a: { d: true, b: null, c: false },
    m: [2, 'x"y\\z\n', 0, -42],
  };
  assert.equal(
    canonical(v1),
    '{"a":{"b":null,"c":false,"d":true},"m":[2,"x\\"y\\\\z\\n",0,-42],"z":1}'
  );

  const v2 = {
    v: 1,
    domain: "lit-pq-store/fetch/v1",
    aud: "https://payments.litprotocol.com",
    grantId: "00112233445566778899aabbccddeeff",
    keyId: "ffeeddccbbaa99887766554433221100",
    expiresAt: 1700000100,
  };
  const canonV2 = canonical(v2);
  assert.equal(
    canonV2,
    '{"aud":"https://payments.litprotocol.com","domain":"lit-pq-store/fetch/v1","expiresAt":1700000100,"grantId":"00112233445566778899aabbccddeeff","keyId":"ffeeddccbbaa99887766554433221100","v":1}'
  );
  assert.equal(
    await sha256Hex(new TextEncoder().encode(canonV2)),
    "7a7ba5379d1d6c4bcdc0d019e03df0bbe05c6fb750347c70022b7336a98bc7f2"
  );
  assert.throws(() => canonical({ f: 1.5 }));
});

test("Mode 1 (pkp-only): keygen -> strict verifyKeyBinding -> offline encrypt -> TEE decrypt", async () => {
  const { pkp1, pkp2, actionWallet, main } = makeEnv();
  const challenge = generateChallenge();

  const kg = await main({
    op: "keygen",
    pkpId: pkp1.address,
    challenge,
  });
  assert.equal(kg.ok, true);
  assert.equal(kg.mode, "pkp-only");
  assert.equal(kg.wrapSource, WRAP_SOURCE);
  assert.equal(kg.wrappedSeed.wrapSource, WRAP_SOURCE);
  assert.match(kg.wrappedSeed.pkpMac, /^[0-9a-f]{64}$/);

  // Strict verification binds action signer, expectedPkpId, challenge, AND bundle fields.
  const verified = verifyKeyBinding(kg, {
    expectedActionAddress: actionWallet.address,
    expectedPkpId: pkp1.address,
    expectedChallenge: challenge,
  });
  assert.equal(verified.publicKey, kg.publicKey);
  assert.equal(verified.keyId, kg.keyId);

  // P1-2 regression: swapping top-level publicKey on a signed bundle MUST throw!
  const fakePub = Buffer.alloc(1216, 0xaa).toString("base64");
  assert.throws(
    () =>
      verifyKeyBinding(
        { ...kg, publicKey: fakePub },
        { expectedActionAddress: actionWallet.address, expectedPkpId: pkp1.address }
      ),
    /does not match signed keyBinding/
  );

  // P1-2 regression: genuine signature from same CID under a DIFFERENT pkpId MUST throw!
  assert.throws(
    () =>
      verifyKeyBinding(kg, {
        expectedActionAddress: actionWallet.address,
        expectedPkpId: pkp2.address,
      }),
    /pkpId mismatch/
  );

  // Wrong challenge or wrong action address must also throw.
  assert.throws(() =>
    verifyKeyBinding(kg, {
      expectedActionAddress: actionWallet.address,
      expectedPkpId: pkp1.address,
      expectedChallenge: "00".repeat(32),
    })
  );
  assert.throws(() =>
    verifyKeyBinding(kg, {
      expectedActionAddress: Wallet.createRandom().address,
      expectedPkpId: pkp1.address,
    })
  );

  const secretText = "Harvest now, fail later — X-Wing + AES-256-GCM on Lit!";
  const ciphertext = await pqEncrypt(verified.publicKey, secretText, {
    keyId: verified.keyId,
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

test("P0-1 regression: unedited action rejects arbitrary storeUrl, loopback URLs, and paths", async () => {
  const { pkp1, main } = makeEnv(); // No testAllowedStoreOrigin override!
  for (const badUrl of [
    "https://attacker.example",
    "http://127.0.0.1:9999",
    "https://payments.litprotocol.com/subpath",
    "https://payments.litprotocol.com?x=1",
    "https://user:pass@payments.litprotocol.com",
  ]) {
    await assert.rejects(
      () =>
        main({
          op: "keygen",
          pkpId: pkp1.address,
          storeUrl: badUrl,
          storeGrant: "dummy.grant",
        }),
      /ALLOWED_STORE_ORIGINS|path component|plain origin/
    );
  }
});

test("Randomness & address canonicalization (P2-7)", async () => {
  const { pkp1, main } = makeEnv();
  const kg1 = await main({ op: "keygen", pkpId: pkp1.address });
  const kg2 = await main({ op: "keygen", pkpId: pkp1.address });
  assert.notEqual(kg1.publicKey, kg2.publicKey);
  assert.notEqual(kg1.keyId, kg2.keyId);

  // Unprefixed 40-hex address must be rejected.
  await assert.rejects(
    () => main({ op: "keygen", pkpId: pkp1.address.slice(2) }),
    /0x-prefixed EVM address/
  );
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

  const ok = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    ciphertext,
    externalSecret,
    responsePublicKey: eph.publicKeyB64,
  });
  assert.equal(ok.ok, true);
  assert.equal((await pqDecryptLocal(eph.secretKey, ok.encryptedResponse)).text, secretText);

  // Missing externalSecret
  const missing = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    ciphertext,
    responsePublicKey: eph.publicKeyB64,
  });
  assert.equal(missing.ok, false);
  assert.equal(missing.error, "external_secret_required");

  // Downgrade mode to pkp-only -> GCM AAD fails
  const downgraded = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: { ...kg.wrappedSeed, mode: "pkp-only" },
    ciphertext,
    responsePublicKey: eph.publicKeyB64,
  });
  assert.equal(downgraded.ok, false);
  assert.equal(downgraded.error, "decryption_failed");

  // Tampered pkpMac -> rejected before unwrap
  const badMac = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: { ...kg.wrappedSeed, pkpMac: "00".repeat(32) },
    ciphertext,
    externalSecret,
    responsePublicKey: eph.publicKeyB64,
  });
  assert.equal(badMac.ok, false);
  assert.equal(badMac.error, "decryption_failed");

  // Wrong externalSecret -> decryption_failed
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

test("Authorized decryptor gating: blocks AAD stripping, replay, and tolerates extra ciphertext fields", async () => {
  const { pkp1, pkp2, main } = makeEnv();
  const owner = Wallet.createRandom();
  const attacker = Wallet.createRandom();

  const kg = await main({
    op: "keygen",
    pkpId: pkp1.address,
    authorizedDecryptor: owner.address,
  });

  const ct1 = await pqEncrypt(kg.publicKey, "msg-1", { keyId: kg.keyId });
  const ct1WithExtra = { ...ct1, storageNote: "stored-on-ipfs" };
  const ct2 = await pqEncrypt(kg.publicKey, "msg-2", { keyId: kg.keyId });
  const eph = generateEphemeralKeypair();

  // Extra metadata fields on caller's ciphertext must NOT break signDecryptAuth (Nit fix).
  const ownerAuth = await signDecryptAuth(owner, {
    keyId: kg.keyId,
    ciphertext: ct1WithExtra,
    responsePublicKey: eph.publicKeyB64,
  });
  const good = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: kg.wrappedSeed,
    ciphertext: ct1WithExtra,
    responsePublicKey: eph.publicKeyB64,
    auth: ownerAuth,
  });
  assert.equal(good.ok, true);
  assert.equal((await pqDecryptLocal(eph.secretKey, good.encryptedResponse)).text, "msg-1");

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

  // Replay auth against ct2 -> denied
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

  // Stripping authorizedDecryptor from wrappedSeed JSON -> GCM AAD fails
  const stripped = await main({
    op: "decrypt",
    pkpId: pkp1.address,
    wrappedSeed: { ...kg.wrappedSeed, authorizedDecryptor: null },
    ciphertext: ct1,
    responsePublicKey: eph.publicKeyB64,
  });
  assert.equal(stripped.ok, false);
  assert.equal(stripped.error, "decryption_failed");

  // Unauthorized rewrap -> denied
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

  const kg = await main({
    op: "keygen",
    pkpId: pkp1.address,
    authorizedDecryptor: owner.address,
  });
  const historicalData = "10 TB of historical data encrypted in 2026";
  const oldCiphertext = await pqEncrypt(kg.publicKey, historicalData, { keyId: kg.keyId });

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
  assert.equal(rw.publicKey, kg.publicKey);
  verifyKeyBinding(rw, {
    expectedActionAddress: actionWallet.address,
    expectedPkpId: pkp2.address,
    expectedChallenge: challenge,
  });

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
 * In-process HTTP server mirroring hardened `lit-payments/src/pq_store/routes.rs`:
 * - Single-use, audience-bound, tenant-bound grants via `POST /pq/v1/grants`
 * - Owner-only grants for `put`/`update`/`delete`/`rotate_actions`; usage key for `fetch`
 * - Audience-bound EIP-191 signatures (`auth.alg: "eip191-secp256k1"`)
 * - Signed `publicKeySha256`, `wrapSource`, `fetchSecretSha256`, `lockAllowlist`, `lockOwnerDelete`
 * - CAS `prev_wrapped_seed_sha256` on `PUT`
 * - Action-signed successor allowlist rotation `POST /pq/v1/keys/<id>/actions`
 */
async function startMockPqStoreServer({ ownerKey, usageKey, otherTenantKey }) {
  const grantKey = crypto.randomBytes(32);
  const rows = new Map();
  const usedGrants = new Set();
  let audience = "";

  const OWNER_WALLET = "0x1111111111111111111111111111111111111111";
  const OTHER_WALLET = "0x2222222222222222222222222222222222222222";

  const b64url = (buf) =>
    Buffer.from(buf).toString("base64").replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  const unb64url = (str) => {
    const s = str.replace(/-/g, "+").replace(/_/g, "/");
    return Buffer.from(s + "=".repeat((4 - (s.length % 4)) % 4), "base64");
  };
  const hmacGrant = (payloadB64) =>
    crypto.createHmac("sha256", grantKey).update("lit-pq-store/grant-v2:").update(payloadB64).digest();

  const resolveAuth = (apiKey) => {
    if (apiKey === ownerKey) return { owner: OWNER_WALLET, isOwner: true };
    if (apiKey === usageKey) return { owner: OWNER_WALLET, isOwner: false };
    if (apiKey === otherTenantKey) return { owner: OTHER_WALLET, isOwner: true };
    return null;
  };

  const verifyGrant = (token, expectedOp, expectedKeyId = null) => {
    const [payloadB64, sigB64] = String(token || "").split(".");
    if (!sigB64) return null;
    const expectedSig = hmacGrant(payloadB64);
    const providedSig = unb64url(sigB64);
    if (providedSig.length !== expectedSig.length || !crypto.timingSafeEqual(providedSig, expectedSig)) {
      return null;
    }
    const claims = JSON.parse(unb64url(payloadB64).toString("utf8"));
    if (claims.v !== 1 || claims.op !== expectedOp || claims.aud !== audience) return null;
    if (expectedKeyId !== null && claims.key_id !== expectedKeyId) return null;
    if (expectedKeyId === null && claims.key_id !== null) return null;
    return claims;
  };

  const server = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = chunks.length ? JSON.parse(Buffer.concat(chunks).toString("utf8")) : {};
    const send = (status, json) => {
      res.writeHead(status, { "Content-Type": "application/json", "Cache-Control": "no-store" });
      res.end(JSON.stringify(json));
    };

    const url = new URL(req.url, "http://127.0.0.1");

    // 1. POST /pq/v1/grants
    if (req.method === "POST" && url.pathname === "/pq/v1/grants") {
      const caller = resolveAuth(req.headers["x-api-key"]);
      if (!caller) return send(401, { ok: false, error: "unauthorized" });
      if (body.op !== "fetch" && !caller.isOwner) {
        return send(403, { ok: false, error: "owner_required" });
      }
      const actionAddr = body.action_address.toLowerCase();
      if (body.op !== "put") {
        const row = rows.get(body.key_id);
        if (!row || row.owner_wallet !== caller.owner || !row.allowed_actions.includes(actionAddr)) {
          return send(403, { ok: false, error: "forbidden" });
        }
      }
      const claims = {
        v: 1,
        grant_id: crypto.randomBytes(16).toString("hex"),
        op: body.op,
        owner_wallet: caller.owner,
        action_address: actionAddr,
        key_id: body.op === "put" ? null : body.key_id,
        pkp_id: body.pkp_id ? body.pkp_id.toLowerCase() : null,
        aud: audience,
        allow_lock: Boolean(body.allow_lock),
        expires_at: Math.floor(Date.now() / 1000) + (body.op === "put" ? 300 : 60),
      };
      const payloadB64 = b64url(JSON.stringify(claims));
      const token = `${payloadB64}.${b64url(hmacGrant(payloadB64))}`;
      return send(200, { ok: true, grant: token, grant_id: claims.grant_id, aud: audience });
    }

    // 2. POST /pq/v1/keys
    if (req.method === "POST" && url.pathname === "/pq/v1/keys") {
      const grant = verifyGrant(body.grant, "put", null);
      if (!grant) return send(401, { ok: false, error: "invalid_grant" });
      if (body.auth?.alg !== "eip191-secp256k1") return send(400, { ok: false, error: "unsupported_auth_alg" });
      if ((body.lock_allowlist || body.lock_owner_delete) && !grant.allow_lock) {
        return send(403, { ok: false, error: "lock_not_permitted" });
      }
      const pkSha = await sha256Hex(new TextEncoder().encode(body.public_key));
      const wsSha = await sha256Hex(new TextEncoder().encode(canonical(body.wrapped_seed)));
      const msg = canonical({
        v: 1,
        domain: "lit-pq-store/put/v1",
        aud: audience,
        grantId: grant.grant_id,
        keyId: body.key_id,
        pkpId: body.pkp_id.toLowerCase(),
        alg: body.alg,
        mode: body.mode,
        wrapSource: body.wrap_source,
        publicKeySha256: pkSha,
        wrappedSeedSha256: wsSha,
        fetchSecretSha256: body.fetch_secret_sha256 ?? null,
        lockAllowlist: Boolean(body.lock_allowlist),
        lockOwnerDelete: Boolean(body.lock_owner_delete),
        keyExpiresAt: body.expires_at ?? null,
        expiresAt: body.auth.expires_at,
      });
      const signer = verifyMessage(msg, body.auth.signature).toLowerCase();
      if (signer !== grant.action_address) return send(403, { ok: false, error: "action_mismatch" });
      if (usedGrants.has(grant.grant_id)) return send(409, { ok: false, error: "grant_already_used" });
      usedGrants.add(grant.grant_id);
      rows.set(body.key_id, {
        owner_wallet: grant.owner_wallet,
        pkp_id: body.pkp_id.toLowerCase(),
        alg: body.alg,
        mode: body.mode,
        wrap_source: body.wrap_source,
        public_key: body.public_key,
        wrapped_seed: body.wrapped_seed,
        wrapped_seed_sha256: wsSha,
        fetch_secret_sha256: body.fetch_secret_sha256 ?? null,
        lock_allowlist: Boolean(body.lock_allowlist),
        lock_owner_delete: Boolean(body.lock_owner_delete),
        expires_at: body.expires_at ?? null,
        allowed_actions: [grant.action_address],
      });
      return send(201, { ok: true, key_id: body.key_id, wrapped_seed_sha256: wsSha });
    }

    // 3. POST /pq/v1/keys/:id/fetch
    const fetchMatch = url.pathname.match(/^\/pq\/v1\/keys\/([0-9a-f]{32})\/fetch$/);
    if (req.method === "POST" && fetchMatch) {
      const keyId = fetchMatch[1];
      const grant = verifyGrant(body.grant, "fetch", keyId);
      if (!grant) return send(401, { ok: false, error: "invalid_grant" });
      const msg = canonical({
        v: 1,
        domain: "lit-pq-store/fetch/v1",
        aud: audience,
        grantId: grant.grant_id,
        keyId,
        expiresAt: body.auth.expires_at,
      });
      const signer = verifyMessage(msg, body.auth.signature).toLowerCase();
      if (signer !== grant.action_address) return send(403, { ok: false, error: "forbidden" });
      if (usedGrants.has(grant.grant_id)) return send(409, { ok: false, error: "grant_already_used" });
      const row = rows.get(keyId);
      if (!row || row.owner_wallet !== grant.owner_wallet || !row.allowed_actions.includes(signer)) {
        return send(403, { ok: false, error: "forbidden" });
      }
      usedGrants.add(grant.grant_id);
      if (row.fetch_secret_sha256) {
        if (!body.fetch_secret) return send(403, { ok: false, error: "forbidden" });
        const got = await hashFetchSecret(body.fetch_secret);
        if (got !== row.fetch_secret_sha256) return send(403, { ok: false, error: "forbidden" });
      }
      return send(200, {
        ok: true,
        key_id: keyId,
        pkp_id: row.pkp_id,
        alg: row.alg,
        mode: row.mode,
        wrap_source: row.wrap_source,
        wrapped_seed_sha256: row.wrapped_seed_sha256,
        lock_allowlist: row.lock_allowlist,
        lock_owner_delete: row.lock_owner_delete,
        expires_at: row.expires_at,
        wrapped_seed: row.wrapped_seed,
      });
    }

    // 4. PUT /pq/v1/keys/:id (CAS)
    const putMatch = url.pathname.match(/^\/pq\/v1\/keys\/([0-9a-f]{32})$/);
    if (req.method === "PUT" && putMatch) {
      const keyId = putMatch[1];
      const grant = verifyGrant(body.grant, "update", keyId);
      if (!grant) return send(401, { ok: false, error: "invalid_grant" });
      const wsSha = await sha256Hex(new TextEncoder().encode(canonical(body.wrapped_seed)));
      const msg = canonical({
        v: 1,
        domain: "lit-pq-store/update/v1",
        aud: audience,
        grantId: grant.grant_id,
        keyId,
        pkpId: body.pkp_id.toLowerCase(),
        mode: body.mode,
        wrapSource: body.wrap_source,
        prevWrappedSeedSha256: body.prev_wrapped_seed_sha256,
        wrappedSeedSha256: wsSha,
        expiresAt: body.auth.expires_at,
      });
      const signer = verifyMessage(msg, body.auth.signature).toLowerCase();
      if (signer !== grant.action_address) return send(403, { ok: false, error: "forbidden" });
      if (usedGrants.has(grant.grant_id)) return send(409, { ok: false, error: "grant_already_used" });
      const row = rows.get(keyId);
      if (!row || row.owner_wallet !== grant.owner_wallet || !row.allowed_actions.includes(signer)) {
        return send(403, { ok: false, error: "forbidden" });
      }
      if (row.wrapped_seed_sha256 !== body.prev_wrapped_seed_sha256) {
        return send(409, { ok: false, error: "cas_conflict" });
      }
      usedGrants.add(grant.grant_id);
      row.pkp_id = body.pkp_id.toLowerCase();
      row.mode = body.mode;
      row.wrap_source = body.wrap_source;
      row.wrapped_seed = body.wrapped_seed;
      row.wrapped_seed_sha256 = wsSha;
      return send(200, { ok: true, key_id: keyId, wrapped_seed_sha256: wsSha });
    }

    // 5. POST /pq/v1/keys/:id/delete
    const delMatch = url.pathname.match(/^\/pq\/v1\/keys\/([0-9a-f]{32})\/delete$/);
    if (req.method === "POST" && delMatch) {
      const keyId = delMatch[1];
      const grant = verifyGrant(body.grant, "delete", keyId);
      if (!grant) return send(401, { ok: false, error: "invalid_grant" });
      const msg = canonical({
        v: 1,
        domain: "lit-pq-store/delete/v1",
        aud: audience,
        grantId: grant.grant_id,
        keyId,
        expiresAt: body.auth.expires_at,
      });
      const signer = verifyMessage(msg, body.auth.signature).toLowerCase();
      if (signer !== grant.action_address) return send(403, { ok: false, error: "forbidden" });
      if (usedGrants.has(grant.grant_id)) return send(409, { ok: false, error: "grant_already_used" });
      const row = rows.get(keyId);
      if (!row || row.owner_wallet !== grant.owner_wallet || !row.allowed_actions.includes(signer)) {
        return send(403, { ok: false, error: "forbidden" });
      }
      usedGrants.add(grant.grant_id);
      rows.delete(keyId);
      return send(200, { ok: true, deleted: true, key_id: keyId });
    }

    // 6. POST /pq/v1/keys/:id/actions (action-signed successor path)
    const rotMatch = url.pathname.match(/^\/pq\/v1\/keys\/([0-9a-f]{32})\/actions$/);
    if (req.method === "POST" && rotMatch) {
      const keyId = rotMatch[1];
      const grant = verifyGrant(body.grant, "rotate_actions", keyId);
      if (!grant) return send(401, { ok: false, error: "invalid_grant" });
      const normalized = body.allowed_action_addresses.map((a) => a.toLowerCase());
      const msg = canonical({
        v: 1,
        domain: "lit-pq-store/rotate-actions/v1",
        aud: audience,
        grantId: grant.grant_id,
        keyId,
        allowedActionAddresses: normalized,
        expiresAt: body.auth.expires_at,
      });
      const signer = verifyMessage(msg, body.auth.signature).toLowerCase();
      if (signer !== grant.action_address) return send(403, { ok: false, error: "forbidden" });
      if (usedGrants.has(grant.grant_id)) return send(409, { ok: false, error: "grant_already_used" });
      const row = rows.get(keyId);
      if (!row || row.owner_wallet !== grant.owner_wallet || !row.allowed_actions.includes(signer)) {
        return send(403, { ok: false, error: "forbidden" });
      }
      usedGrants.add(grant.grant_id);
      row.allowed_actions = normalized;
      return send(200, { ok: true, key_id: keyId, allowed_action_addresses: normalized });
    }

    return send(404, { ok: false, error: "not_found" });
  });

  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  audience = `http://127.0.0.1:${port}`;
  return {
    url: audience,
    rows,
    close: () => new Promise((resolve) => server.close(resolve)),
  };
}

test("Hosted direct TEE store: mandatory grants, fetchSecret, locks, rotate_actions, CAS rewrap, pkpMac delete", async () => {
  const ownerKey = "owner-master-key";
  const usageKey = "usage-exec-key";
  const otherTenantKey = "other-tenant-key";
  const store = await startMockPqStoreServer({ ownerKey, usageKey, otherTenantKey });

  try {
    const { pkp1, pkp2, actionWallet, main } = makeEnv({ testAllowedStoreOrigin: store.url });
    const decryptor = Wallet.createRandom();
    const successorAction = Wallet.createRandom();
    const fetchSecret = generateFetchSecret();
    const fetchSecretSha256 = await hashFetchSecret(fetchSecret);

    // Usage key MUST NOT mint a `put` grant.
    await assert.rejects(
      () =>
        mintOpGrant(store.url, usageKey, {
          op: "put",
          actionAddress: actionWallet.address,
          pkpId: pkp1.address,
        }),
      /owner_required/
    );

    // 1. Owner mints `put` grant with allowLock=true.
    const putGrant = await mintOpGrant(store.url, ownerKey, {
      op: "put",
      actionAddress: actionWallet.address,
      pkpId: pkp1.address,
      allowLock: true,
    });

    // 2. Hosted keygen with fetchSecretSha256 + locked flags -> wrappedSeed NOT returned by default.
    const kg = await main({
      op: "keygen",
      pkpId: pkp1.address,
      storeUrl: store.url,
      storeGrant: putGrant.grant,
      fetchSecretSha256,
      authorizedDecryptor: decryptor.address,
      lockAllowlist: true,
      lockOwnerDelete: true,
    });
    assert.equal(kg.ok, true);
    assert.equal(kg.stored, true);
    assert.equal(kg.wrappedSeed, undefined);
    assert.equal(kg.lockAllowlist, true);
    assert.equal(kg.lockOwnerDelete, true);
    assert.equal(store.rows.has(kg.keyId), true);

    const verified = verifyKeyBinding(kg, {
      expectedActionAddress: actionWallet.address,
      expectedPkpId: pkp1.address,
    });
    assert.equal(verified.lockAllowlist, true);
    assert.equal(verified.lockOwnerDelete, true);

    // 3. Offline encrypt to verified publicKey.
    const secret = "Direct TEE -> Railway hardened PQ vault!";
    const ct = await pqEncrypt(verified.publicKey, secret, { keyId: verified.keyId });

    // 4. Cross-tenant account CANNOT mint fetch or delete grant for victim's key (P0-2).
    await assert.rejects(
      () =>
        mintOpGrant(store.url, otherTenantKey, {
          op: "fetch",
          actionAddress: actionWallet.address,
          keyId: kg.keyId,
        }),
      /forbidden/
    );

    // 5. Usage key CAN mint a `fetch` grant; wrong fetchSecret fails, right fetchSecret decrypts!
    const eph = generateEphemeralKeypair();
    const decAuth = await signDecryptAuth(decryptor, {
      keyId: kg.keyId,
      ciphertext: ct,
      responsePublicKey: eph.publicKeyB64,
    });

    const fgBad = await mintOpGrant(store.url, usageKey, {
      op: "fetch",
      actionAddress: actionWallet.address,
      keyId: kg.keyId,
    });
    await assert.rejects(
      () =>
        main({
          op: "decrypt",
          pkpId: pkp1.address,
          keyId: kg.keyId,
          storeUrl: store.url,
          fetchGrant: fgBad.grant,
          fetchSecret: generateFetchSecret(),
          ciphertext: ct,
          responsePublicKey: eph.publicKeyB64,
          auth: decAuth,
        }),
      /pq_store fetch failed \(403\)/
    );

    const fgGood = await mintOpGrant(store.url, usageKey, {
      op: "fetch",
      actionAddress: actionWallet.address,
      keyId: kg.keyId,
    });
    const dec = await main({
      op: "decrypt",
      pkpId: pkp1.address,
      keyId: kg.keyId,
      storeUrl: store.url,
      fetchGrant: fgGood.grant,
      fetchSecret,
      ciphertext: ct,
      responsePublicKey: eph.publicKeyB64,
      auth: decAuth,
    });
    assert.equal(dec.ok, true);
    assert.equal((await pqDecryptLocal(eph.secretKey, dec.encryptedResponse)).text, secret);

    // 6. Hosted rewrap (pkp-only/pkp1 -> split/pkp2) with mandatory fetch + update grants + CAS!
    const externalSecret = generateExternalSecret();
    const fgRw = await mintOpGrant(store.url, ownerKey, {
      op: "fetch",
      actionAddress: actionWallet.address,
      keyId: kg.keyId,
    });
    const ugRw = await mintOpGrant(store.url, ownerKey, {
      op: "update",
      actionAddress: actionWallet.address,
      keyId: kg.keyId,
    });
    const rwAuth = await signRewrapAuth(decryptor, {
      keyId: kg.keyId,
      oldPkpId: pkp1.address,
      newPkpId: pkp2.address,
      newMode: "split",
      newAuthorizedDecryptor: decryptor.address,
    });
    const rw = await main({
      op: "rewrap",
      pkpId: pkp1.address,
      keyId: kg.keyId,
      storeUrl: store.url,
      fetchGrant: fgRw.grant,
      updateGrant: ugRw.grant,
      fetchSecret,
      newPkpId: pkp2.address,
      newExternalSecret: externalSecret,
      auth: rwAuth,
    });
    assert.equal(rw.ok, true);
    assert.equal(rw.stored, true);
    assert.equal(rw.wrappedSeed, undefined);

    // 7. Decrypt original ciphertext after rewrap using pkp2 + externalSecret + fetchSecret!
    const eph2 = generateEphemeralKeypair();
    const decAuth2 = await signDecryptAuth(decryptor, {
      keyId: kg.keyId,
      ciphertext: ct,
      responsePublicKey: eph2.publicKeyB64,
    });
    const fgPostRw = await mintOpGrant(store.url, usageKey, {
      op: "fetch",
      actionAddress: actionWallet.address,
      keyId: kg.keyId,
    });
    const dec2 = await main({
      op: "decrypt",
      pkpId: pkp2.address,
      keyId: kg.keyId,
      storeUrl: store.url,
      fetchGrant: fgPostRw.grant,
      fetchSecret,
      ciphertext: ct,
      externalSecret,
      responsePublicKey: eph2.publicKeyB64,
      auth: decAuth2,
    });
    assert.equal(dec2.ok, true);
    assert.equal((await pqDecryptLocal(eph2.secretKey, dec2.encryptedResponse)).text, secret);

    // 8. Action-signed successor allowlist rotation (`rotate_actions`) moves locked key to successorAction!
    const fgRot = await mintOpGrant(store.url, ownerKey, {
      op: "fetch",
      actionAddress: actionWallet.address,
      keyId: kg.keyId,
    });
    const rgRot = await mintOpGrant(store.url, ownerKey, {
      op: "rotate_actions",
      actionAddress: actionWallet.address,
      keyId: kg.keyId,
    });
    const rotAuth = await signRotateActionsAuth(decryptor, {
      keyId: kg.keyId,
      allowedActionAddresses: [successorAction.address],
    });
    const rot = await main({
      op: "rotate_actions",
      storeUrl: store.url,
      fetchGrant: fgRot.grant,
      rotateGrant: rgRot.grant,
      fetchSecret,
      keyId: kg.keyId,
      pkpId: pkp2.address,
      allowedActionAddresses: [successorAction.address],
      auth: rotAuth,
    });
    assert.equal(rot.ok, true);
    assert.deepEqual(rot.allowedActionAddresses, [successorAction.address.toLowerCase()]);

    // 9. P0-2 regression: caller running successorAction WITHOUT PKP permission in Chipotle
    //    is STILL blocked on delete because `handleDelete` calls `getPrivateKey` + `verifyPkpMac`!
    const noPkpHarness = loadActionHarness({
      pkps: new Map(), // Attacker has NO access to pkp2!
      actionWallet: successorAction,
      testAllowedStoreOrigin: store.url,
    });
    const fgDelBad = await mintOpGrant(store.url, ownerKey, {
      op: "fetch",
      actionAddress: successorAction.address,
      keyId: kg.keyId,
    });
    const dgDelBad = await mintOpGrant(store.url, ownerKey, {
      op: "delete",
      actionAddress: successorAction.address,
      keyId: kg.keyId,
    });
    const delAuth = await signDeleteAuth(decryptor, { keyId: kg.keyId });
    const blockedDel = await noPkpHarness({
      op: "delete",
      storeUrl: store.url,
      fetchGrant: fgDelBad.grant,
      deleteGrant: dgDelBad.grant,
      fetchSecret,
      keyId: kg.keyId,
      pkpId: pkp2.address,
      auth: delAuth,
    });
    assert.equal(blockedDel.ok, false);
    assert.equal(blockedDel.error, "access_denied");
    assert.equal(store.rows.has(kg.keyId), true);

    // 10. Legitimate successorAction WITH pkp2 access + decryptor auth succeeds in deleting!
    const successorHarness = loadActionHarness({
      pkps: new Map([[pkp2.address.toLowerCase(), pkp2.privateKey]]),
      actionWallet: successorAction,
      testAllowedStoreOrigin: store.url,
    });
    const fgDelOk = await mintOpGrant(store.url, ownerKey, {
      op: "fetch",
      actionAddress: successorAction.address,
      keyId: kg.keyId,
    });
    const dgDelOk = await mintOpGrant(store.url, ownerKey, {
      op: "delete",
      actionAddress: successorAction.address,
      keyId: kg.keyId,
    });
    const delOk = await successorHarness({
      op: "delete",
      storeUrl: store.url,
      fetchGrant: fgDelOk.grant,
      deleteGrant: dgDelOk.grant,
      fetchSecret,
      keyId: kg.keyId,
      pkpId: pkp2.address,
      auth: delAuth,
    });
    assert.equal(delOk.ok, true);
    assert.equal(delOk.deleted, true);
    assert.equal(store.rows.has(kg.keyId), false);

    // 11. Opt-in `returnWrappedSeed: true` returns disaster-recovery copy even in hosted mode.
    const pgBackup = await mintOpGrant(store.url, ownerKey, {
      op: "put",
      actionAddress: actionWallet.address,
      pkpId: pkp1.address,
    });
    const kgBackup = await main({
      op: "keygen",
      pkpId: pkp1.address,
      storeUrl: store.url,
      storeGrant: pgBackup.grant,
      returnWrappedSeed: true,
    });
    assert.equal(kgBackup.ok, true);
    assert.equal(kgBackup.stored, true);
    assert.equal(kgBackup.wrappedSeed.keyId, kgBackup.keyId);
  } finally {
    await store.close();
  }
});
