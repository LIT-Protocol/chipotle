// The entry point for the separate Action assembled by build.js. FILE_POLICY,
// vaultMain and the encoding/verification helpers are part of its pinned source.
const LICENSE_ABI = ["function licenses(bytes32) view returns (address signer, uint64 revision)"];
const MAX_FINALIZED_AGE = 20 * 60; // Example budget, including time to finality.

async function rpc(method, params) {
  const response = await fetch(FILE_POLICY.rpcUrl, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
    redirect: "error",
    signal: AbortSignal.timeout(10_000),
  });
  if (!response.ok) throw new Error("RPC unavailable");
  const body = await response.json();
  if (body.jsonrpc !== "2.0" || body.id !== 1 || body.error || body.result == null) {
    throw new Error("No RPC result");
  }
  return body.result;
}

async function readLicense(fileId) {
  const chainId = await rpc("eth_chainId", []);
  if (chainId !== "0x" + FILE_POLICY.chainId.toString(16)) throw new Error("Wrong network");

  const block = await rpc("eth_getBlockByNumber", ["finalized", false]);
  const quantity = /^0x(?:0|[1-9a-f][0-9a-f]*)$/i;
  if (!/^0x[0-9a-f]{64}$/i.test(block.hash) || !quantity.test(block.number) || !quantity.test(block.timestamp)) {
    throw new Error("Invalid finalized block");
  }

  // EIP-1898 keeps the call on the exact block whose age we check.
  const iface = new ethers.utils.Interface(LICENSE_ABI);
  const data = iface.encodeFunctionData("licenses", [fileId]);
  const result = await rpc("eth_call", [
    { to: FILE_POLICY.contract, data },
    { blockHash: block.hash, requireCanonical: true },
  ]);
  const age = Math.floor(Date.now() / 1000) - Number(block.timestamp);
  if (age > MAX_FINALIZED_AGE || age < -CLOCK_SKEW_SECONDS) throw new Error("Stale block");
  const [signer, revision] = iface.decodeFunctionResult("licenses", result);
  return { signer, revision: revision.toString(), height: BigInt(block.number), hash: block.hash };
}

function isRequestCurrent(expiresAt) {
  const now = Math.floor(Date.now() / 1000);
  return Number.isSafeInteger(expiresAt) && now < expiresAt && expiresAt <= now + 60 + CLOCK_SKEW_SECONDS;
}

async function main(params) {
  const denied = { ok: false, error: "access_denied" };
  const { pkpId, contract, chainId } = FILE_POLICY;
  if (!params || !params.externalSecret) return denied;

  if (params.op === "keygen") {
    return vaultMain({
      op: "keygen", pkpId, challenge: params.challenge, externalSecret: params.externalSecret,
    });
  }
  if (params.op !== "release" || (params.returnMode != null && params.returnMode !== "pq")) return denied;

  try {
    const { wrappedSeed, externalSecret, responsePublicKey, auth } = params;
    const ciphertext = validateCiphertextShape(params.ciphertext);
    const context = ciphertext.context;
    if (wrappedSeed.mode !== "split" || !ciphertext.keyId || ciphertext.keyId !== wrappedSeed.keyId) return denied;
    if (
      context?.domain !== "lit-pq/licensed-file/v1" ||
      context.chainId !== chainId ||
      context.contract !== contract ||
      context.pkpId !== pkpId
    ) return denied;
    if (base64ToBytes(ciphertext.ct).length !== 32 + 16) return denied; // DEK + GCM tag
    if (typeof responsePublicKey !== "string" || !isRequestCurrent(auth?.expiresAt)) return denied;
    requireLowerHex(context.fileHash, 32, "fileHash");

    // The publisher approved this envelope (including file hash and key ID)
    // by registering its digest. The reader signs for the current revision.
    const fileId = "0x" + (await sha256Hex(utf8(canonical(ciphertext))));
    const before = await readLicense(fileId);
    const message = canonical({
      domain: "lit-pq/release-file-key/v1",
      fileId,
      revision: before.revision,
      responsePublicKeyHash: await sha256Hex(utf8(responsePublicKey)),
      expiresAt: auth.expiresAt,
    });
    if (before.signer === ethers.constants.AddressZero || !isRequestCurrent(auth.expiresAt)) return denied;
    if (!verifyEip191(message, auth.signature, before.signer)) return denied;

    // Pass only the required fields. The caller cannot dispatch a generic decrypt, change
    // the PKP, select a store or request a plaintext/hash response.
    const result = await vaultMain({
      op: "decrypt", pkpId, wrappedSeed, externalSecret, ciphertext,
      returnMode: "pq", responsePublicKey,
    });
    if (!result.ok) return denied;

    // Discard the sealed response if the policy changed during decryption.
    const after = await readLicense(fileId);
    if (after.height < before.height || (after.height === before.height && after.hash !== before.hash)) return denied;
    if (after.signer !== before.signer || after.revision !== before.revision || !isRequestCurrent(auth.expiresAt)) {
      return denied;
    }
    return { ok: true, encryptedResponse: result.encryptedResponse };
  } catch {
    return denied;
  }
}
