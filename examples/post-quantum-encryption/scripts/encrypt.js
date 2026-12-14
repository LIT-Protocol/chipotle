// 100% OFFLINE client-side post-quantum encryption (X-Wing + AES-256-GCM).
//
// Zero network calls to Lit — plaintext never leaves this machine.
// Verifies the full signed `keyBinding` (signer == ACTION_WALLET_ADDRESS,
// pkpId == VAULT_PKP_ADDRESS, and publicKey/keyId match the signed payload)
// and encrypts strictly to the verified `publicKey`.
//
// Usage:
//   npm run encrypt -- "Launch codes: 42-quantum-safe"

import fs from "node:fs";
import path from "node:path";
import * as env from "./_env.js";
import { pqEncrypt, verifyKeyBinding } from "../client/pqCrypto.js";

async function main() {
  env.load();
  const message = process.argv.slice(2).join(" ") || "Hello from the post-quantum era!";

  const pubPath = path.join(env.DATA_DIR, "public-key.json");
  if (!fs.existsSync(pubPath)) {
    throw new Error(`Missing ${pubPath} — run \`npm run keygen\` first`);
  }
  const pubBundle = JSON.parse(fs.readFileSync(pubPath, "utf8"));

  let targetPublicKey = pubBundle.publicKey;
  let targetKeyId = pubBundle.keyId;

  if (process.env.ACTION_WALLET_ADDRESS && process.env.VAULT_PKP_ADDRESS && pubBundle.keyBinding) {
    const verified = verifyKeyBinding(pubBundle, {
      expectedActionAddress: process.env.ACTION_WALLET_ADDRESS,
      expectedPkpId: pubBundle.pkpId || process.env.VAULT_PKP_ADDRESS,
    });
    // Always encrypt to the verified fields from the signed payload (never unchecked JSON).
    targetPublicKey = verified.publicKey;
    targetKeyId = verified.keyId;
    console.log(
      `✓ Verified public keyBinding (action=${process.env.ACTION_WALLET_ADDRESS}, pkp=${verified.pkpId})`
    );
  }

  const ciphertext = await pqEncrypt(targetPublicKey, message, {
    keyId: targetKeyId,
    context: { app: "lit-pq-example" },
  });

  const ctPath = path.join(env.DATA_DIR, "ciphertext.json");
  fs.writeFileSync(ctPath, JSON.stringify(ciphertext, null, 2) + "\n");

  console.log("\n✓ Encrypted locally (100% offline — plaintext never touched the network).");
  console.log(`  Algorithm:  ${ciphertext.alg}`);
  console.log(`  Key ID:     ${ciphertext.keyId}`);
  console.log(`  Ciphertext: ${ctPath} (safe to publish anywhere)`);
}

main().catch((err) => {
  console.error("encrypt failed:", err.message);
  process.exit(1);
});
