// Gated TEE decryption with ephemeral post-quantum response re-encryption.
//
// In hosted mode (`PQ_STORE_URL` set): the action fetches `wrappedSeed` directly
// from `lit-payments` (`/pq/v1/keys/<keyId>/fetch`) using its CID-derived EIP-191
// signature — this client never holds `wrappedSeed`.
//
// Usage:
//   npm run decrypt                # Default: ephemeral PQ encrypted response
//   npm run decrypt -- --sha256    # TEE-only consumption: returns SHA-256 only

import fs from "node:fs";
import path from "node:path";
import { Wallet } from "ethers";
import * as env from "./_env.js";
import { runAction } from "./_lit.js";
import {
  generateEphemeralKeypair,
  pqDecryptLocal,
  signDecryptAuth,
} from "../client/pqCrypto.js";

async function main() {
  env.load();
  const sha256Only = process.argv.includes("--sha256");

  const pubPath = path.join(env.DATA_DIR, "public-key.json");
  const seedPath = path.join(env.DATA_DIR, "wrapped-seed.private.json");
  const ctPath = path.join(env.DATA_DIR, "ciphertext.json");

  if (!fs.existsSync(pubPath) || !fs.existsSync(ctPath)) {
    throw new Error("Missing public-key.json or ciphertext.json — run keygen and encrypt first");
  }

  const pubBundle = JSON.parse(fs.readFileSync(pubPath, "utf8"));
  const ciphertext = JSON.parse(fs.readFileSync(ctPath, "utf8"));
  const storeUrl = process.env.PQ_STORE_URL?.trim() || pubBundle.storeUrl || null;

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

  let externalSecret = null;
  if (mode === "split") {
    externalSecret = process.env.EXTERNAL_PQ_SECRET;
    if (!externalSecret) {
      throw new Error("Key uses split mode, so EXTERNAL_PQ_SECRET must be set in .env");
    }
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
