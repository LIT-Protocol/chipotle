// Gated TEE decryption with ephemeral post-quantum response re-encryption.
//
// In hosted mode (`PQ_STORE_URL` set): mints a 60-second single-use `fetch` grant
// via `POST /pq/v1/grants` (usage key or owner key), and the Lit Action fetches
// `wrappedSeed` directly from `lit-payments` using BOTH the grant AND its
// audience-bound CID signature — this client never holds `wrappedSeed`.
//
// Usage:
//   npm run decrypt                         # Default: ephemeral PQ encrypted response
//   npm run decrypt -- --sha256             # TEE-only consumption: returns SHA-256 only
//   npm run decrypt -- --allow-classical-tls# Bypass hybrid PQ TLS check (testing only)

import fs from "node:fs";
import path from "node:path";
import { Wallet } from "ethers";
import * as env from "./_env.js";
import { runAction } from "./_lit.js";
import { assertHybridPqTls } from "./_tls.js";
import {
  generateEphemeralKeypair,
  mintOpGrant,
  pqDecryptLocal,
  signDecryptAuth,
} from "../client/pqCrypto.js";

async function main() {
  env.load();
  const args = new Set(process.argv.slice(2));
  const sha256Only = args.has("--sha256");
  const allowClassicalTls = args.has("--allow-classical-tls");

  const pubPath = path.join(env.DATA_DIR, "public-key.json");
  const seedPath = path.join(env.DATA_DIR, "wrapped-seed.private.json");
  const ctPath = path.join(env.DATA_DIR, "ciphertext.json");

  if (!fs.existsSync(pubPath) || !fs.existsSync(ctPath)) {
    throw new Error("Missing public-key.json or ciphertext.json — run keygen and encrypt first");
  }

  const pubBundle = JSON.parse(fs.readFileSync(pubPath, "utf8"));
  const ciphertext = JSON.parse(fs.readFileSync(ctPath, "utf8"));
  const storeUrl = process.env.PQ_STORE_URL?.trim() || pubBundle.storeUrl || null;
  const litApiBase = process.env.LIT_API_BASE || "https://api2.chipotle.litprotocol.com";

  let wrappedSeed = null;
  if (!storeUrl) {
    if (!fs.existsSync(seedPath)) {
      throw new Error("Missing wrapped-seed.private.json and PQ_STORE_URL is unset");
    }
    wrappedSeed = JSON.parse(fs.readFileSync(seedPath, "utf8"));
  }

  const mode = wrappedSeed?.mode ?? pubBundle.mode;
  const pkpId = wrappedSeed?.pkpId ?? pubBundle.pkpId;
  const keyId = wrappedSeed?.keyId ?? pubBundle.keyId;
  const authorizedDecryptor = wrappedSeed?.authorizedDecryptor ?? pubBundle.authorizedDecryptor;
  const hasFetchSecret = Boolean(pubBundle.hasFetchSecret);

  let externalSecret = null;
  if (mode === "split") {
    externalSecret = process.env.EXTERNAL_PQ_SECRET;
    if (!externalSecret) {
      throw new Error("Key uses split mode, so EXTERNAL_PQ_SECRET must be set in .env");
    }
  }
  const fetchSecret = hasFetchSecret ? process.env.FETCH_PQ_SECRET || null : null;
  if (hasFetchSecret && !fetchSecret) {
    throw new Error("Key requires FETCH_PQ_SECRET in .env");
  }

  if (externalSecret || fetchSecret) {
    const tlsInfo = await assertHybridPqTls(litApiBase, { allowClassical: allowClassicalTls });
    if (tlsInfo.group) {
      console.log(`✓ Verified hybrid PQ TLS to ${tlsInfo.origin} (${tlsInfo.group}, ${tlsInfo.cipher})`);
    }
  }

  let fetchGrant = null;
  if (storeUrl) {
    const actionAddr = process.env.ACTION_WALLET_ADDRESS;
    const authKey = process.env.LIT_USAGE_API_KEY || process.env.LIT_API_KEY;
    if (!actionAddr || !authKey) {
      throw new Error(
        "ACTION_WALLET_ADDRESS and LIT_USAGE_API_KEY (or LIT_API_KEY) are required to mint a fetch grant"
      );
    }
    const grantRes = await mintOpGrant(storeUrl, authKey, {
      op: "fetch",
      actionAddress: actionAddr,
      keyId,
    });
    fetchGrant = grantRes.grant;
  }

  const ephemeral = sha256Only ? null : generateEphemeralKeypair();
  const returnMode = sha256Only ? "sha256" : "pq";

  let auth = null;
  if (authorizedDecryptor) {
    const priv = process.env.DECRYPTOR_PRIVATE_KEY;
    if (!priv) {
      throw new Error(
        `Key is gated to ${authorizedDecryptor}; set DECRYPTOR_PRIVATE_KEY in .env`
      );
    }
    auth = await signDecryptAuth(new Wallet(priv), {
      keyId,
      ciphertext,
      responsePublicKey: ephemeral?.publicKeyB64 ?? null,
      returnMode,
    });
  }

  try {
    console.log(
      `Requesting TEE decrypt (mode=${mode}, store=${storeUrl || "local"}, returnMode=${returnMode})...`
    );
    const res = await runAction({
      op: "decrypt",
      pkpId,
      keyId,
      storeUrl,
      fetchGrant,
      fetchSecret,
      wrappedSeed,
      ciphertext,
      externalSecret,
      responsePublicKey: ephemeral?.publicKeyB64 ?? null,
      returnMode,
      auth,
    });

    if (!res?.ok) {
      throw new Error(`decrypt refused: ${JSON.stringify(res)}`);
    }

    if (sha256Only) {
      console.log("\n✓ Decrypted inside the TEE (plaintext never left the enclave):");
      console.log(`  Plaintext bytes:  ${res.plaintextLength}`);
      console.log(`  Plaintext SHA256: ${res.plaintextSha256}`);
      return;
    }

    const { text } = await pqDecryptLocal(ephemeral.secretKey, res.encryptedResponse);
    console.log("\n✓ Decrypted inside the TEE and opened ephemeral PQ response locally:");
    console.log(`  Plaintext: ${text}`);
  } finally {
    ephemeral?.secretKey.fill(0);
  }
}

main().catch((err) => {
  console.error("decrypt failed:", err.message);
  process.exit(1);
});
