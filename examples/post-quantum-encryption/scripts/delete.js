// Permanently erase the stored wrappedSeed from Railway (`/pq/v1/keys/<keyId>/delete`)
// directly from inside the TEE — giving post-quantum forward secrecy (e.g. after an
// auction epoch settles or after migrating away from an old key).
//
// Usage:
//   npm run delete

import fs from "node:fs";
import path from "node:path";
import { Wallet } from "ethers";
import * as env from "./_env.js";
import { runAction } from "./_lit.js";
import { signDeleteAuth } from "../client/pqCrypto.js";

async function main() {
  env.load();
  const pubPath = path.join(env.DATA_DIR, "public-key.json");
  if (!fs.existsSync(pubPath)) {
    throw new Error(`Missing ${pubPath} — run \`npm run keygen\` first`);
  }
  const pubBundle = JSON.parse(fs.readFileSync(pubPath, "utf8"));
  const storeUrl = process.env.PQ_STORE_URL?.trim() || pubBundle.storeUrl;
  if (!storeUrl) {
    throw new Error("PQ_STORE_URL is not set (nothing hosted to delete; remove data/wrapped-seed.private.json locally)");
  }

  let auth = null;
  if (pubBundle.authorizedDecryptor) {
    const priv = process.env.DECRYPTOR_PRIVATE_KEY;
    if (!priv) {
      throw new Error(
        `Key is gated to ${pubBundle.authorizedDecryptor}; set DECRYPTOR_PRIVATE_KEY in .env`
      );
    }
    auth = await signDeleteAuth(new Wallet(priv), { keyId: pubBundle.keyId });
  }

  console.log(`Permanently deleting key ${pubBundle.keyId} from ${storeUrl} via TEE...`);
  const res = await runAction({
    op: "delete",
    storeUrl,
    keyId: pubBundle.keyId,
    pkpId: pubBundle.pkpId,
    auth,
  });

  if (!res?.ok) {
    throw new Error(`delete failed: ${JSON.stringify(res)}`);
  }
  console.log(`\n✓ Key ${pubBundle.keyId} permanently erased from Railway Postgres.`);
}

main().catch((err) => {
  console.error("delete failed:", err.message);
  process.exit(1);
});
