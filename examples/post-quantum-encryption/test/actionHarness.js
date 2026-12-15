// Test-only adapter. Runs trusted local Action source with disposable keys.
import assert from "node:assert/strict";
import fs from "node:fs";
import { ml_kem768_x25519 } from "@noble/post-quantum/hybrid.js";
import { Interface, Wallet, ZeroAddress, getAddress, isAddress, verifyMessage } from "ethers";

/**
 * Compile `action/pqVault.js` against a mock Chipotle runtime (`Lit.Actions` + ethers v5 shim).
 * Pass `testAllowedStoreOrigin` ONLY when testing against a local mock `/pq/v1` server
 * (mirrors editing `ALLOWED_STORE_ORIGINS` for a self-hosted store, which changes the CID).
 */
export function loadActionHarness({
  pkps,
  actionWallet,
  testAllowedStoreOrigin = null,
  raw = fs.readFileSync(new URL("../action/pqVault.js", import.meta.url), "utf8"),
  fetchImpl = globalThis.fetch,
}) {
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
    constants: { AddressZero: ZeroAddress },
    utils: {
      Interface,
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

  const factory = new Function("ml_kem768_x25519", "Lit", "ethers", "fetch", `${source}\nreturn main;`);
  return factory(ml_kem768_x25519, Lit, ethersV5SurfaceShim, fetchImpl);
}
