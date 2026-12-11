// 100% OFFLINE client-side post-quantum encryption (X-Wing + AES-256-GCM).
//
// Zero network calls to Lit — plaintext never leaves this machine.
// Output (`data/ciphertext.json`) is safe to store publicly on IPFS, on-chain,
// Arweave, or a public database.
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

  if (process.env.ACTION_WALLET_ADDRESS && pubBundle.keyBinding) {
    verifyKeyBinding(pubBundle.keyBinding, process.env.ACTION_WALLET_ADDRESS);
    console.log("✓ Verified cached public key binding before encrypting");
  }

  const ciphertext = await pqEncrypt(pubBundle.publicKey, message, {
    keyId: pubBundle.keyId,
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
