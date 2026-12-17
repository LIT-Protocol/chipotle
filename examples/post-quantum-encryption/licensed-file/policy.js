// The entry point for the separate Action assembled by build.js. FILE_POLICY,
// vaultMain and the encoding/verification helpers are part of its pinned source.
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
    const { wrappedSeed, externalSecret, responsePublicKey, auth, ciphertext } = params;
    // Validate before the base vault can project away unrecognized fields.
    validateFileEnvelope(ciphertext, PROTOCOL_VERSION, DATA_ALG);
    const context = ciphertext.context;
    if (wrappedSeed.mode !== "split" || wrappedSeed.wrapSource !== WRAP_SOURCE) return denied;
    if (ciphertext.keyId !== wrappedSeed.keyId) return denied;
    if (context.chainId !== chainId || context.contract !== contract) return denied;
    // Only legacy files pin the wallet. The base vault checks the wrapped
    // seed against the configured PKP for both formats.
    if ("pkpId" in context && context.pkpId !== pkpId) return denied;
    if (typeof responsePublicKey !== "string" || !isRequestCurrent(auth?.expiresAt)) return denied;

    // The publisher approved this envelope (including file hash and key ID)
    // by registering its digest. The reader signs for the current revision.
    const fileId = "0x" + (await sha256Hex(utf8(canonical(ciphertext))));
    const before = await readLicense(FILE_POLICY, fileId, ethers.utils.Interface);
    if (before.error) return denied;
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
    const after = await readLicense(FILE_POLICY, fileId, ethers.utils.Interface);
    if (after.error) return denied;
    if (after.height < before.height || (after.height === before.height && after.hash !== before.hash)) return denied;
    if (after.signer !== before.signer || after.revision !== before.revision || !isRequestCurrent(auth.expiresAt)) {
      return denied;
    }
    return { ok: true, encryptedResponse: result.encryptedResponse };
  } catch {
    return denied;
  }
}
