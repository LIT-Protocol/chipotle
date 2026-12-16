import { readFileSync } from "node:fs";
import { Interface, ZeroHash } from "ethers";
import { normalizeAddress } from "../client/pqCrypto.js";
import { readLicense } from "./shared.js";

function normalizePolicy({ rpcUrl, chainId, contract, pkpId }) {
  const url = new URL(rpcUrl);
  const local = url.protocol === "http:" && url.hostname === "127.0.0.1";
  if ((!local && url.protocol !== "https:") || url.username || url.password || url.search || url.hash) {
    throw new Error("Use a public HTTPS RPC URL without credentials or a loopback test RPC");
  }
  if (!Number.isSafeInteger(chainId) || chainId <= 0) throw new Error("Invalid chain ID");
  const config = {
    rpcUrl: url.href,
    chainId,
    contract: normalizeAddress(contract, "contract"),
    pkpId: normalizeAddress(pkpId, "pkpId"),
  };

  if ([config.pkpId, config.contract].some((address) => /^0x0{40}$/.test(address))) {
    throw new Error("Expected nonzero contract and PKP addresses");
  }
  return config;
}

// Operator-side setup check. A dummy file ID needs no credentials or active license.
export async function checkLicenseRpc(policy, fetchImpl = fetch) {
  const { error } = await readLicense(normalizePolicy(policy), ZeroHash, Interface, fetchImpl);
  return error ? { ok: false, error } : { ok: true };
}

// Assemble a separate, pinned Lit Action. Never accept the RPC or registry
// from js_params. Keep the original pqVault.js (and its CID) unchanged.
export function buildLicensedAction(policyConfig) {
  const config = normalizePolicy(policyConfig);
  // A Windows checkout should produce the same licensed Action CID as Unix.
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8").replace(/\r\n/g, "\n");
  const vault = read("../action/pqVault.js");
  const shared = read("./shared.js").replace(/^export (?=(?:async )?function )/gm, "");
  const policy = read("./policy.js");
  const entry = "async function main(params) {";
  if (vault.split(entry).length !== 2) throw new Error("Unexpected pqVault entry point");
  return [
    vault.replace(entry, "async function vaultMain(params) {"),
    `const FILE_POLICY = Object.freeze(${JSON.stringify(config)});`,
    shared,
    policy,
  ].join("\n");
}
