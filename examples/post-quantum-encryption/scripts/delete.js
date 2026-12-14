// Permanently erase the stored wrappedSeed from Railway (`/pq/v1/keys/<keyId>/delete`)
// directly from inside the TEE (verified via single-use `fetch` + `delete` grants,
// Chipotle PKP group possession + `pkpMac`, and optional `authorizedDecryptor` auth).
//
// Usage:
//   npm run delete
//   npm run delete -- --allow-classical-tls

import fs from "node:fs";
import path from "node:path";
import { Wallet } from "ethers";
import * as env from "./_env.js";
import { runAction } from "./_lit.js";
import { assertHybridPqTls } from "./_tls.js";
import { mintOpGrant, signDeleteAuth } from "../client/pqCrypto.js";

async function main() {
  env.load();
  const allowClassicalTls = process.argv.includes("--allow-classical-tls");
  const pubPath = path.join(env.DATA_DIR, "public-key.json");
  if (!fs.existsSync(pubPath)) {
    throw new Error(`Missing ${pubPath} — run \`npm run keygen\` first`);
  }
  const pubBundle = JSON.parse(fs.readFileSync(pubPath, "utf8"));
  const storeUrl = process.env.PQ_STORE_URL?.trim() || pubBundle.storeUrl;
  const litApiBase = process.env.LIT_API_BASE || "https://api2.chipotle.litprotocol.com";
  if (!storeUrl) {
    throw new Error(
      "PQ_STORE_URL is not set (nothing hosted to delete; remove data/wrapped-seed.private.json locally)"
    );
  }

  const actionAddr = process.env.ACTION_WALLET_ADDRESS;
  const ownerKey = process.env.LIT_API_KEY;
  if (!actionAddr || !ownerKey) {
    throw new Error(
      "ACTION_WALLET_ADDRESS and LIT_API_KEY (account owner master key) are required to delete a hosted key"
    );
  }

  const hasFetchSecret = Boolean(pubBundle.hasFetchSecret);
  const fetchSecret = hasFetchSecret ? process.env.FETCH_PQ_SECRET || null : null;
  if (hasFetchSecret && !fetchSecret) {
    throw new Error("Key requires FETCH_PQ_SECRET in .env");
  }
  if (fetchSecret) {
    const tlsInfo = await assertHybridPqTls(litApiBase, { allowClassical: allowClassicalTls });
    if (tlsInfo.group) {
      console.log(`✓ Verified hybrid PQ TLS to ${tlsInfo.origin} (${tlsInfo.group}, ${tlsInfo.cipher})`);
    }
  }

  const fg = await mintOpGrant(storeUrl, ownerKey, {
    op: "fetch",
    actionAddress: actionAddr,
    keyId: pubBundle.keyId,
  });
  const dg = await mintOpGrant(storeUrl, ownerKey, {
    op: "delete",
    actionAddress: actionAddr,
    keyId: pubBundle.keyId,
  });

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
    fetchGrant: fg.grant,
    deleteGrant: dg.grant,
    fetchSecret,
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
