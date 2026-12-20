function isRequestCurrent(expiresAt) {
  const now = Math.floor(Date.now() / 1000);
  return Number.isSafeInteger(expiresAt) && now < expiresAt && expiresAt <= now + 60 + CLOCK_SKEW_SECONDS;
}

function sameLicense(before, after) {
  if (after.error || after.signer !== before.signer || after.revision !== before.revision) return false;
  if (after.height === before.height) return after.hash === before.hash && after.timestamp === before.timestamp;
  return after.height > before.height && after.hash !== before.hash && after.timestamp >= before.timestamp;
}

// The assembled Action exposes only keygen and licensed release.
async function main(params) {
  const denied = { ok: false, error: "access_denied" };
  const { pkpId, contract, chainId } = FILE_POLICY;
  try {
    const { op, externalSecret, challenge, ciphertext, responsePublicKey, auth } = params;
    if (typeof externalSecret !== "string" || !/^(?:0x)?(?!0{64}$)[0-9a-f]{64}$/i.test(externalSecret)) return denied;
    if (op === "keygen") {
      if (challenge == null) return denied;
      return await vaultMain({ op, pkpId, challenge, externalSecret });
    }
    if (op !== "release" || (params.returnMode != null && params.returnMode !== "pq")) return denied;
    if (!isRequestCurrent(auth?.expiresAt) || typeof auth.signature !== "string") return denied;
    // Reject malformed input before RPC. Verify the actual signer against finalized state below.
    if (!/^0x(?:[0-9a-fA-F]{2}){64,65}$/.test(auth.signature)) return denied;
    if (!isBase64(responsePublicKey, ml_kem768_x25519.lengths.publicKey)) return denied;

    const wrappedSeed = validateWrappedSeedShape(params.wrappedSeed, pkpId);
    if (wrappedSeed.mode !== "split" || wrappedSeed.wrapSource !== WRAP_SOURCE) return denied;
    if (!isBase64(wrappedSeed.iv, 12) || !isBase64(wrappedSeed.ct, 32 + 16)) return denied;
    const fileId = await fileIdFor(ciphertext);
    // New readers include a lookup hint. Authorization always uses the recomputed ID.
    if (params.fileId !== undefined && params.fileId !== fileId) return denied;
    const { context, keyId } = ciphertext;
    if (keyId !== wrappedSeed.keyId || context.chainId !== chainId || context.contract !== contract) return denied;
    if ("pkpId" in context && context.pkpId !== pkpId) return denied; // v1 only

    const before = await readLicense(FILE_POLICY, fileId, ethers.utils.Interface);
    if (before.error || before.signer === ethers.constants.AddressZero) return denied;
    const message = await releaseMessage(fileId, before.revision, responsePublicKey, auth.expiresAt);
    if (!verifyEip191(message, auth.signature, before.signer) || !isRequestCurrent(auth.expiresAt)) return denied;

    // Forward only the pinned inputs and the signed response key.
    const result = await vaultMain({
      op: "decrypt", pkpId, wrappedSeed, externalSecret, ciphertext, returnMode: "pq", responsePublicKey,
    });
    if (!result.ok || !isRequestCurrent(auth.expiresAt)) return denied;

    const after = await readLicense(FILE_POLICY, fileId, ethers.utils.Interface);
    if (!sameLicense(before, after) || !isRequestCurrent(auth.expiresAt)) return denied;
    return { ok: true, encryptedResponse: result.encryptedResponse };
  } catch {
    return denied;
  }
}
