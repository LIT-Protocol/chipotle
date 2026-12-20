// build.js uses the vault Action's matching helpers in place of this import.
import { canonical, DATA_ALG, PROTOCOL_VERSION, sha256Hex } from "../client/pqCrypto.js";

const fileFields = ["v", "alg", "keyId", "context", "kemCt", "iv", "ct"];
const isRecord = (x) => x != null && Object.getPrototypeOf(x) === Object.prototype;
const isAddress = (s) => typeof s === "string" && /^0x(?!0{40}$)[0-9a-f]{40}$/.test(s);
const hashText = (s) => sha256Hex(new TextEncoder().encode(s));

export function isBase64(s, length) {
  if (typeof s !== "string" || s.length !== 4 * Math.ceil(length / 3)) return false;
  try {
    const raw = atob(s);
    return raw.length === length && btoa(raw) === s;
  } catch {
    return false;
  }
}

// Check the original object before the vault can project away extra fields.
export async function fileIdFor(c) {
  if (!isRecord(c) || Object.keys(c).length !== fileFields.length || !fileFields.every((k) => Object.hasOwn(c, k))) {
    throw new Error("Expected exactly seven file envelope fields");
  }
  const { context } = c;
  if (!isRecord(context)) throw new Error("Invalid file envelope");
  const validBinding = context.domain === "lit-pq/licensed-file/v1"
    ? isAddress(context.pkpId)
    : context.domain === "lit-pq/licensed-file/v2" && !("pkpId" in context);
  if (
    c.v !== PROTOCOL_VERSION || c.alg !== DATA_ALG ||
    typeof c.keyId !== "string" || !/^[0-9a-f]{32}$/.test(c.keyId) ||
    !validBinding || !Number.isSafeInteger(context.chainId) || context.chainId <= 0 ||
    !isAddress(context.contract) ||
    typeof context.fileHash !== "string" || !/^[0-9a-f]{64}$/.test(context.fileHash) ||
    !isBase64(c.kemCt, 1120) || !isBase64(c.iv, 12) || !isBase64(c.ct, 32 + 16)
  ) throw new Error("Invalid file envelope");
  return "0x" + await hashText(canonical(c));
}

export async function releaseMessage(fileId, revision, publicKey, expiresAt) {
  return canonical({
    domain: "lit-pq/release-file-key/v1", fileId, revision: String(revision),
    responsePublicKeyHash: await hashText(publicKey), expiresAt,
  });
}

// One deadline covers the whole read, including the hash-pinned eth_call.
export async function readLicense({ rpcUrl, chainId, contract, maxFinalizedAgeSeconds }, fileId, Interface, fetchImpl = fetch) {
  const signal = AbortSignal.timeout(10_000);
  async function rpc(method, params) {
    const response = await fetchImpl(rpcUrl, {
      method: "POST", headers: { "Content-Type": "application/json" }, redirect: "error", signal,
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
    });
    if (!response.ok) throw new Error("RPC unavailable");
    const body = await response.json();
    if (signal.aborted || body?.jsonrpc !== "2.0" || body.id !== 1 || "error" in body || !("result" in body)) {
      throw new Error("Invalid RPC response");
    }
    return body.result;
  }

  try {
    const [network, block] = await Promise.all([
      rpc("eth_chainId", []), rpc("eth_getBlockByNumber", ["finalized", false]),
    ]);
    if (typeof network !== "string" || network.toLowerCase() !== "0x" + chainId.toString(16)) {
      return { error: "wrong_network" };
    }
    const quantity = (s) => typeof s === "string" && /^0x(?:0|[1-9a-f][0-9a-f]{0,15})$/i.test(s);
    if (
      typeof block?.hash !== "string" || !/^0x(?!0{64}$)[0-9a-f]{64}$/i.test(block.hash) ||
      !quantity(block.number) || !quantity(block.timestamp)
    ) return { error: "invalid_finalized_block" };

    const timestamp = Number(block.timestamp);
    const fresh = () => {
      const age = Math.floor(Date.now() / 1000) - timestamp;
      return age >= -30 && age <= maxFinalizedAgeSeconds;
    };
    if (!fresh()) return { error: "stale_block" };
    const iface = new Interface(["function licenses(bytes32) view returns (address, uint64)"]);
    const result = await rpc("eth_call", [
      { to: contract, data: iface.encodeFunctionData("licenses", [fileId]) },
      { blockHash: block.hash, requireCanonical: true },
    ]);
    if (!fresh()) return { error: "stale_block" };
    // Enforce ABI padding before ethers can truncate an oversized uint64.
    if (typeof result !== "string" || !/^0x0{24}[0-9a-f]{40}0{48}[0-9a-f]{16}$/i.test(result)) {
      return { error: "invalid_license_result" };
    }
    const [signer, value] = iface.decodeFunctionResult("licenses", result);
    const revision = value.toString(); // ethers v5 BigNumber or v6 bigint
    if (revision === "0" && !/^0x0{40}$/.test(signer)) return { error: "invalid_license_result" };
    return { signer, revision, height: BigInt(block.number), hash: block.hash.toLowerCase(), timestamp };
  } catch {
    return { error: "rpc_unavailable" };
  }
}
