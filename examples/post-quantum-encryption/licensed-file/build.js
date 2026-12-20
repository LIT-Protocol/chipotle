import { readFileSync } from "node:fs";
import { Interface, ZeroAddress, ZeroHash } from "ethers";
import { normalizeAddress } from "../client/pqCrypto.js";
import { readLicense } from "./shared.js";

function normalizePolicy({ rpcUrl, publicRpcPath = "/", chainId, contract, pkpId, maxFinalizedAgeSeconds }) {
  // Never include a rejected endpoint in an error or in the public Action.
  if (typeof rpcUrl !== "string" || !URL.canParse(rpcUrl)) throw new Error("Invalid RPC URL");
  const url = new URL(rpcUrl);
  const local = url.protocol === "http:" && url.hostname === "127.0.0.1";
  if ((!local && url.protocol !== "https:") || url.username || url.password || /[?#]/.test(url.href)) {
    throw new Error("Use a public HTTPS RPC URL without credentials or a loopback test RPC");
  }
  if (url.pathname !== publicRpcPath) {
    throw new Error("The Action publishes the RPC URL. Set publicRpcPath only for a reviewed, keyless path.");
  }
  if (!Number.isSafeInteger(chainId) || chainId <= 0) throw new Error("Invalid chain ID");
  if (!Number.isSafeInteger(maxFinalizedAgeSeconds) || maxFinalizedAgeSeconds <= 0) {
    throw new Error("Set maxFinalizedAgeSeconds to a positive integer for this chain");
  }
  contract = normalizeAddress(contract, "contract");
  pkpId = normalizeAddress(pkpId, "pkpId");
  if (contract === ZeroAddress || pkpId === ZeroAddress) throw new Error("Expected nonzero contract and PKP addresses");
  return { rpcUrl: url.href, chainId, contract, pkpId, maxFinalizedAgeSeconds };
}

// Check the pinned endpoint with a dummy ID and no vault inputs.
export async function checkLicenseRpc(policy, fetchImpl = fetch) {
  const { error } = await readLicense(normalizePolicy(policy), ZeroHash, Interface, fetchImpl);
  return error ? { ok: false, error } : { ok: true };
}

// Stop the build if an upstream insertion point changes.
function replaceOnce(source, marker, replacement) {
  if (source.split(marker).length !== 2) throw new Error(`Expected one pqVault marker: ${marker}`);
  return source.replace(marker, replacement);
}

// Normalize line endings so Windows and Unix produce the same licensed CID.
// The base Action already defines the helpers shared.js imports on the client.
export function buildLicensedAction(policy) {
  const config = normalizePolicy(policy);
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8").replace(/\r\n/g, "\n");
  const vault = replaceOnce(
    read("../action/pqVault.js"), "async function main(params) {", "async function vaultMain(params) {"
  );
  // Match the client's rejection of sparse arrays without changing the base CID.
  const strict = replaceOnce(vault, "value.map(canonical)", "Array.from(value, canonical)");
  // Extend the payload before the Action signs it. Only the generated source changes.
  const domain = 'domain: "lit-pq/key-binding/v1",';
  const licensed = replaceOnce(strict, domain, `${domain}
    chainId: FILE_POLICY.chainId,
    contract: FILE_POLICY.contract,`);
  const shared = read("./shared.js")
    .replace(/^import \{ [\w, ]+ \} from "\.\.\/client\/pqCrypto\.js";$/m, "")
    .replace(/^export /gm, "");
  return [
    licensed,
    `const FILE_POLICY = Object.freeze(${JSON.stringify(config)});`,
    shared, read("./policy.js"),
  ].join("\n");
}
