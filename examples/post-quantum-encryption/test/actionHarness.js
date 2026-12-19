// Test-only adapter. Runs trusted local Action source with disposable keys.
import assert from "node:assert/strict";
import fs from "node:fs";
import { ml_kem768_x25519 } from "@noble/post-quantum/hybrid.js";
import { Interface, Wallet, ZeroAddress, getAddress, verifyMessage } from "ethers";

// testAllowedStoreOrigin is only for a local mock store. Editing the allowlist changes the CID.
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
  assert.notEqual(source, raw, "Expected the vault X-Wing import");

  if (testAllowedStoreOrigin) {
    const origin = "https://payments.litprotocol.com";
    const allowlist = (urls) => `const ALLOWED_STORE_ORIGINS = Object.freeze(${JSON.stringify(urls)});`;
    assert(source.includes(allowlist([origin])), "Expected the default vault store allowlist");
    source = source.replace(allowlist([origin]), allowlist([origin, testAllowedStoreOrigin]));
  }

  // Adapts ethers v6 exports to Chipotle's Deno runtime ethers v5 surface.
  const ethersV5SurfaceShim = {
    Wallet,
    constants: { AddressZero: ZeroAddress },
    utils: { Interface, getAddress, verifyMessage },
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
