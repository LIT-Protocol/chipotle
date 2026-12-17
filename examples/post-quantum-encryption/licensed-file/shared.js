// Shared by the local client and the pinned Action. Keep this module free of
// imports so build.js can include the same functions in the Action source.
export function validateFileEnvelope(c, version, algorithm) {
  const fields = ["v", "alg", "keyId", "context", "kemCt", "iv", "ct"];
  const isObject = (x) => x && typeof x === "object" && Object.getPrototypeOf(x) === Object.prototype;
  const keys = isObject(c) ? Object.keys(c) : [];
  if (keys.length !== fields.length || !fields.every((k) => keys.includes(k))) {
    throw new Error("Expected exactly seven file envelope fields");
  }
  const isAddress = (s) => typeof s === "string" && /^0x[0-9a-f]{40}$/.test(s) && !/^0x0{40}$/.test(s);
  function isBase64(s, length) {
    if (typeof s !== "string" || s.length !== 4 * Math.ceil(length / 3)) return false;
    try {
      const raw = atob(s);
      return raw.length === length && btoa(raw) === s;
    } catch {
      return false;
    }
  }
  // A v1 envelope always names the original PKP. A v2 envelope never does.
  // Reject mixed forms instead of stripping fields before hashing or decrypting.
  const { context } = c;
  if (!isObject(context)) throw new Error("Invalid file envelope");
  const validBinding = context.domain === "lit-pq/licensed-file/v1"
    ? isAddress(context.pkpId)
    : context.domain === "lit-pq/licensed-file/v2" && !("pkpId" in context);
  if (
    c.v !== version || c.alg !== algorithm ||
    typeof c.keyId !== "string" || !/^[0-9a-f]{32}$/.test(c.keyId) ||
    !validBinding || !Number.isSafeInteger(context.chainId) || context.chainId <= 0 ||
    !isAddress(context.contract) ||
    typeof context.fileHash !== "string" || !/^[0-9a-f]{64}$/.test(context.fileHash) ||
    !isBase64(c.kemCt, 1120) || // X-Wing encapsulation
    !isBase64(c.iv, 12) || !isBase64(c.ct, 32 + 16) // DEK + GCM tag
  ) throw new Error("Invalid file envelope");
}

// Run the same read in the local operator check and on both sides of release.
// The caller supplies the ethers v6 (local) or v5 (Action) Interface.
export async function readLicense({ rpcUrl, chainId, contract }, fileId, Interface, fetchImpl = fetch) {
  async function rpc(method, params) {
    const response = await fetchImpl(rpcUrl, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
      redirect: "error",
      signal: AbortSignal.timeout(10_000),
    });
    if (!response.ok) throw new Error("RPC unavailable");
    const body = await response.json();
    if (body.jsonrpc !== "2.0" || body.id !== 1 || body.error || !("result" in body)) {
      throw new Error("No RPC result");
    }
    return body.result;
  }

  const iface = new Interface(["function licenses(bytes32) view returns (address signer, uint64 revision)"]);
  let block, result;
  try {
    if ((await rpc("eth_chainId", [])) !== "0x" + chainId.toString(16)) return { error: "wrong_network" };
    block = await rpc("eth_getBlockByNumber", ["finalized", false]);
    const quantity = (s) => typeof s === "string" && /^0x(?:0|[1-9a-f][0-9a-f]*)$/i.test(s);
    if (
      typeof block?.hash !== "string" || !/^0x[0-9a-f]{64}$/i.test(block.hash) ||
      !quantity(block.number) || !quantity(block.timestamp)
    ) return { error: "invalid_finalized_block" };

    // EIP-1898 keeps the call on the exact block whose age we check.
    result = await rpc("eth_call", [
      { to: contract, data: iface.encodeFunctionData("licenses", [fileId]) },
      { blockHash: block.hash, requireCanonical: true },
    ]);
  } catch {
    return { error: "rpc_unavailable" };
  }

  // Allow 20 minutes including finality delay and 30 seconds of clock skew.
  const age = Math.floor(Date.now() / 1000) - Number(block.timestamp);
  if (age > 20 * 60 || age < -30) return { error: "stale_block" };
  // Two ABI words. Reject nonzero padding rather than silently truncating it.
  if (typeof result !== "string" || !/^0x0{24}[0-9a-f]{40}0{48}[0-9a-f]{16}$/i.test(result)) {
    return { error: "invalid_license_result" };
  }
  try {
    const [signer, revision] = iface.decodeFunctionResult("licenses", result);
    return { signer, revision: revision.toString(), height: BigInt(block.number), hash: block.hash };
  } catch {
    return { error: "invalid_license_result" };
  }
}
