// Generate a fresh random X-Wing (X25519 + ML-KEM-768) keypair inside the TEE.
//
// Usage:
//   npm run keygen                         # Mode 1 ("pkp-only", default)
//   npm run keygen -- --split              # Mode 2 ("split": PKP + independent 32-byte non-EC secret)
//   npm run keygen -- --fetch-secret       # Also bind a per-key non-EC FETCH_PQ_SECRET on Railway
//   npm run keygen -- --gated              # Bind DECRYPTOR_PRIVATE_KEY as `authorizedDecryptor` in AAD
//   npm run keygen -- --lock               # Lock allowlist + owner delete on Railway (owner-consented)
//   npm run keygen -- --return-wrapped-seed# Opt-in offline disaster-recovery backup of wrappedSeed
//   npm run keygen -- --allow-classical-tls# Bypass hybrid PQ TLS check (non-production testing only)
//
// Storage behavior:
//   - When `PQ_STORE_URL` is set (recommended): mints a single-use `op: "put"` grant
//     from `lit-payments` (`POST /pq/v1/grants`, requires owner `LIT_API_KEY`), and
//     the Lit Action POSTs `wrappedSeed` DIRECTLY from inside the TEE. Only
//     `data/public-key.json` is written locally (unless `--return-wrapped-seed` is set).
//   - When `PQ_STORE_URL` is unset (self-hosted/local fallback): `wrappedSeed` is
//     returned and written locally to `data/wrapped-seed.private.json`.

import fs from "node:fs";
import path from "node:path";
import { Wallet } from "ethers";
import * as env from "./_env.js";
import { runAction } from "./_lit.js";
import { assertHybridPqTls } from "./_tls.js";
import {
  generateChallenge,
  generateExternalSecret,
  generateFetchSecret,
  hashFetchSecret,
  mintOpGrant,
  verifyKeyBinding,
} from "../client/pqCrypto.js";

async function main() {
  env.load();
  env.ensureDataDir();

  const args = new Set(process.argv.slice(2));
  const useSplit = args.has("--split");
  const useFetchSecret = args.has("--fetch-secret");
  const useGated = args.has("--gated");
  const useLock = args.has("--lock");
  const returnWrappedSeed = args.has("--return-wrapped-seed");
  const allowClassicalTls = args.has("--allow-classical-tls");

  const {
    LIT_API_BASE = "https://api2.chipotle.litprotocol.com",
    VAULT_PKP_ADDRESS,
    ACTION_WALLET_ADDRESS,
    PQ_STORE_URL,
    LIT_API_KEY,
  } = process.env;

  if (!VAULT_PKP_ADDRESS || !ACTION_WALLET_ADDRESS) {
    throw new Error("Missing VAULT_PKP_ADDRESS or ACTION_WALLET_ADDRESS — run `npm run setup` first");
  }

  let externalSecret = null;
  if (useSplit) {
    // Verify the client's TLS connection to Chipotle negotiates hybrid PQ key
    // exchange (X25519MLKEM768) before putting externalSecret into js_params.
    const tlsInfo = await assertHybridPqTls(LIT_API_BASE, { allowClassical: allowClassicalTls });
    if (tlsInfo.group) {
      console.log(`✓ Verified hybrid PQ TLS to ${tlsInfo.origin} (${tlsInfo.group}, ${tlsInfo.cipher})`);
    }
    externalSecret = process.env.EXTERNAL_PQ_SECRET || generateExternalSecret();
    if (!process.env.EXTERNAL_PQ_SECRET) {
      env.upsert("EXTERNAL_PQ_SECRET", externalSecret);
      console.log("Generated fresh 32-byte independent non-EC secret -> saved to .env (EXTERNAL_PQ_SECRET)");
    }
  }

  // Optional non-EC fetch secret: only its SHA-256 hash is sent during keygen!
  let fetchSecretSha256 = null;
  if (useFetchSecret) {
    const fetchSecret = process.env.FETCH_PQ_SECRET || generateFetchSecret();
    if (!process.env.FETCH_PQ_SECRET) {
      env.upsert("FETCH_PQ_SECRET", fetchSecret);
      console.log("Generated fresh 32-byte non-EC fetch secret -> saved to .env (FETCH_PQ_SECRET)");
    }
    fetchSecretSha256 = await hashFetchSecret(fetchSecret);
  }

  let authorizedDecryptor = null;
  if (useGated) {
    let priv = process.env.DECRYPTOR_PRIVATE_KEY;
    if (!priv) {
      const fresh = Wallet.createRandom();
      priv = fresh.privateKey;
      env.upsert("DECRYPTOR_PRIVATE_KEY", priv);
      console.log(`Generated local decryptor wallet ${fresh.address} -> saved to .env (DECRYPTOR_PRIVATE_KEY)`);
    }
    authorizedDecryptor = new Wallet(priv).address;
  }

  let storeGrant = null;
  const storeUrl = PQ_STORE_URL?.trim() || null;
  if (storeUrl) {
    if (!LIT_API_KEY) {
      throw new Error(
        "LIT_API_KEY (account owner master key) is required to mint a PQ store `put` grant"
      );
    }
    console.log(
      `Minting single-use 'put' grant from ${storeUrl} pinned to action ${ACTION_WALLET_ADDRESS}...`
    );
    const grantRes = await mintOpGrant(storeUrl, LIT_API_KEY, {
      op: "put",
      actionAddress: ACTION_WALLET_ADDRESS,
      pkpId: VAULT_PKP_ADDRESS,
      allowLock: useLock,
    });
    storeGrant = grantRes.grant;
  }

  const challenge = generateChallenge();
  console.log(
    `Calling pqVault keygen in TEE (mode=${useSplit ? "split" : "pkp-only"}, fetchSecret=${Boolean(fetchSecretSha256)}, gated=${Boolean(authorizedDecryptor)}, locked=${useLock}, store=${storeUrl || "local"})...`
  );

  const res = await runAction({
    op: "keygen",
    pkpId: VAULT_PKP_ADDRESS,
    storeUrl,
    storeGrant,
    externalSecret,
    fetchSecretSha256,
    authorizedDecryptor,
    lockAllowlist: useLock,
    lockOwnerDelete: useLock,
    returnWrappedSeed,
    challenge,
  });

  if (!res?.ok) {
    throw new Error(`keygen failed: ${JSON.stringify(res)}`);
  }

  const verified = verifyKeyBinding(res, {
    expectedActionAddress: ACTION_WALLET_ADDRESS,
    expectedPkpId: VAULT_PKP_ADDRESS,
    expectedChallenge: challenge,
  });
  console.log(
    `✓ Verified keyBinding signature from action ${ACTION_WALLET_ADDRESS} for PKP ${verified.pkpId}`
  );

  // Save PUBLIC bundle (safe to distribute to anyone who wants to encrypt to this vault).
  const publicBundle = {
    v: res.v,
    alg: res.alg,
    keyId: verified.keyId,
    mode: verified.mode,
    wrapSource: verified.wrapSource,
    pkpId: verified.pkpId,
    authorizedDecryptor: verified.authorizedDecryptor,
    hasFetchSecret: Boolean(res.hasFetchSecret),
    lockAllowlist: Boolean(verified.lockAllowlist),
    lockOwnerDelete: Boolean(verified.lockOwnerDelete),
    keyExpiresAt: verified.keyExpiresAt ?? null,
    publicKey: verified.publicKey,
    keyBinding: res.keyBinding,
    stored: Boolean(res.stored),
    storeUrl,
  };
  const pubPath = path.join(env.DATA_DIR, "public-key.json");
  fs.writeFileSync(pubPath, JSON.stringify(publicBundle, null, 2) + "\n");

  const seedPath = path.join(env.DATA_DIR, "wrapped-seed.private.json");
  if (res.stored && !returnWrappedSeed) {
    if (fs.existsSync(seedPath)) fs.unlinkSync(seedPath);
    console.log("\n✓ X-Wing keypair generated inside the TEE and wrappedSeed POSTed directly to Railway.");
    console.log(`  Key ID:       ${verified.keyId}`);
    console.log(`  Mode:         ${verified.mode} (${verified.wrapSource})`);
    console.log(`  Public key:   ${pubPath} (1216 bytes — safe to publish anywhere)`);
    console.log(`  Wrapped seed: stored privately at ${storeUrl}/pq/v1/keys (never touched this machine)`);
  } else {
    fs.writeFileSync(seedPath, JSON.stringify(res.wrappedSeed, null, 2) + "\n", { mode: 0o600 });
    console.log(
      res.stored
        ? "\n✓ X-Wing keypair stored on Railway AND offline disaster-recovery backup written locally."
        : "\n✓ X-Wing keypair generated inside the TEE (local fallback mode)."
    );
    console.log(`  Key ID:       ${verified.keyId}`);
    console.log(`  Mode:         ${verified.mode} (${verified.wrapSource})`);
    console.log(`  Public key:   ${pubPath} (1216 bytes — safe to publish anywhere)`);
    console.log(`  Wrapped seed: ${seedPath} (PRIVATE — keep offline & separate from public ciphertexts)`);
  }

  if (authorizedDecryptor) {
    console.log(`  Decryptor:    ${authorizedDecryptor} (locked into wrappedSeed AAD)`);
  }
  if (useLock) {
    console.log("  Locks:        lockAllowlist=true, lockOwnerDelete=true (use op=rotate_actions to migrate CID)");
  }
}

main().catch((err) => {
  console.error("keygen failed:", err.message);
  process.exit(1);
});
