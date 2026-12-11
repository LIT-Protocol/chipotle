// Generate a fresh random X-Wing (X25519 + ML-KEM-768) keypair inside the TEE.
//
// Usage:
//   npm run keygen                     # Mode 1 ("pkp-only", default)
//   npm run keygen -- --split          # Mode 2 ("split": PKP + independent 32-byte non-EC secret)
//   npm run keygen -- --gated          # Also bind DECRYPTOR_PRIVATE_KEY (or a fresh local wallet)
//                                      # as `authorizedDecryptor` inside wrappedSeed's AAD
//
// Storage behavior:
//   - When `PQ_STORE_URL` is set (recommended): mints a single-use upload grant from
//     `lit-payments` (`POST /pq/v1/upload_grant`), and the Lit Action POSTs `wrappedSeed`
//     DIRECTLY from inside the TEE over X25519MLKEM768 TLS. `wrappedSeed` never touches
//     this machine. Only `data/public-key.json` is written locally.
//   - When `PQ_STORE_URL` is unset (self-hosted/local fallback): `wrappedSeed` is returned
//     and written locally to `data/wrapped-seed.private.json`.

import fs from "node:fs";
import path from "node:path";
import { Wallet } from "ethers";
import * as env from "./_env.js";
import { runAction } from "./_lit.js";
import {
  generateChallenge,
  generateExternalSecret,
  mintUploadGrant,
  verifyKeyBinding,
} from "../client/pqCrypto.js";

async function main() {
  env.load();
  env.ensureDataDir();

  const args = new Set(process.argv.slice(2));
  const useSplit = args.has("--split");
  const useGated = args.has("--gated");

  const {
    VAULT_PKP_ADDRESS,
    ACTION_WALLET_ADDRESS,
    PQ_STORE_URL,
    LIT_USAGE_API_KEY,
    LIT_API_KEY,
  } = process.env;

  if (!VAULT_PKP_ADDRESS || !ACTION_WALLET_ADDRESS) {
    throw new Error("Missing VAULT_PKP_ADDRESS or ACTION_WALLET_ADDRESS — run `npm run setup` first");
  }

  let externalSecret = null;
  if (useSplit) {
    externalSecret = process.env.EXTERNAL_PQ_SECRET || generateExternalSecret();
    if (!process.env.EXTERNAL_PQ_SECRET) {
      env.upsert("EXTERNAL_PQ_SECRET", externalSecret);
      console.log("Generated fresh 32-byte independent non-EC secret -> saved to .env (EXTERNAL_PQ_SECRET)");
    }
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

  let uploadGrant = null;
  const storeUrl = PQ_STORE_URL?.trim() || null;
  if (storeUrl) {
    const authKey = LIT_USAGE_API_KEY || LIT_API_KEY;
    if (!authKey) {
      throw new Error("LIT_USAGE_API_KEY or LIT_API_KEY is required to mint a PQ store upload grant");
    }
    console.log(`Minting single-use upload grant from ${storeUrl} pinned to action ${ACTION_WALLET_ADDRESS}...`);
    const grantRes = await mintUploadGrant(storeUrl, authKey, {
      actionAddress: ACTION_WALLET_ADDRESS,
      pkpId: VAULT_PKP_ADDRESS,
    });
    uploadGrant = grantRes.upload_grant;
  }

  const challenge = generateChallenge();
  console.log(
    `Calling pqVault keygen in TEE (mode=${useSplit ? "split" : "pkp-only"}, gated=${Boolean(authorizedDecryptor)}, store=${storeUrl || "local"})...`
  );

  const res = await runAction({
    op: "keygen",
    pkpId: VAULT_PKP_ADDRESS,
    storeUrl,
    uploadGrant,
    externalSecret,
    authorizedDecryptor,
    challenge,
  });

  if (!res?.ok) {
    throw new Error(`keygen failed: ${JSON.stringify(res)}`);
  }

  verifyKeyBinding(res.keyBinding, ACTION_WALLET_ADDRESS, challenge);
  console.log(`✓ Verified keyBinding signature from action ${ACTION_WALLET_ADDRESS}`);

  // Save PUBLIC bundle (safe to distribute to anyone who wants to encrypt to this vault).
  const publicBundle = {
    v: res.v,
    alg: res.alg,
    keyId: res.keyId,
    mode: res.mode,
    pkpId: res.pkpId,
    authorizedDecryptor: res.authorizedDecryptor,
    publicKey: res.publicKey,
    keyBinding: res.keyBinding,
    stored: Boolean(res.stored),
    storeUrl,
  };
  const pubPath = path.join(env.DATA_DIR, "public-key.json");
  fs.writeFileSync(pubPath, JSON.stringify(publicBundle, null, 2) + "\n");

  const seedPath = path.join(env.DATA_DIR, "wrapped-seed.private.json");
  if (res.stored) {
    if (fs.existsSync(seedPath)) fs.unlinkSync(seedPath);
    console.log("\n✓ X-Wing keypair generated inside the TEE and wrappedSeed POSTed directly to Railway.");
    console.log(`  Key ID:       ${res.keyId}`);
    console.log(`  Mode:         ${res.mode}`);
    console.log(`  Public key:   ${pubPath} (1216 bytes — safe to publish anywhere)`);
    console.log(`  Wrapped seed: stored privately at ${storeUrl}/pq/v1/keys (never touched this machine)`);
  } else {
    fs.writeFileSync(seedPath, JSON.stringify(res.wrappedSeed, null, 2) + "\n", { mode: 0o600 });
    console.log("\n✓ X-Wing keypair generated inside the TEE (local fallback mode).");
    console.log(`  Key ID:       ${res.keyId}`);
    console.log(`  Mode:         ${res.mode}`);
    console.log(`  Public key:   ${pubPath} (1216 bytes — safe to publish anywhere)`);
    console.log(`  Wrapped seed: ${seedPath} (PRIVATE — keep separate from public ciphertexts)`);
  }

  if (authorizedDecryptor) {
    console.log(`  Decryptor:    ${authorizedDecryptor} (locked into wrappedSeed AAD)`);
  }
}

main().catch((err) => {
  console.error("keygen failed:", err.message);
  process.exit(1);
});
