import { ZeroAddress } from "ethers";
import {
  WRAP_SOURCE, generateEphemeralKeypair, normalizeAddress, pqDecryptBytes, pqEncrypt, sha256Hex, verifyKeyBinding,
} from "../client/pqCrypto.js";
import { fileIdFor, isBase64, releaseMessage } from "./shared.js";

export { fileIdFor };

// A publisher can use a public binding alone. Catch mismatched private records
// if present. The Action authenticates the encrypted seed during release.
function checkWrappedSeed(record, vault) {
  if (record == null) return;
  if (
    record.v !== vault.v || record.alg !== vault.alg || record.keyId !== vault.keyId ||
    record.mode !== vault.mode || record.wrapSource !== vault.wrapSource ||
    normalizeAddress(record.pkpId, "wrappedSeed.pkpId") !== vault.pkpId ||
    (record.authorizedDecryptor ?? null) !== vault.authorizedDecryptor ||
    typeof record.pkpMac !== "string" || !/^[0-9a-f]{64}$/.test(record.pkpMac) ||
    !isBase64(record.iv, 12) || !isBase64(record.ct, 32 + 16)
  ) throw new Error("Invalid or mismatched wrappedSeed");
}

export async function encryptFile(bytes, bundle, verification, { chainId, contract, pkpId }) {
  const vault = verifyKeyBinding(bundle, verification);
  if (!verification.expectedChallenge) throw new Error("A fresh keygen challenge is required");
  if (vault.mode !== "split" || vault.wrapSource !== WRAP_SOURCE) throw new Error("Expected a split PKP vault");
  if (pkpId != null && normalizeAddress(pkpId) !== vault.pkpId) throw new Error("Policy pkpId mismatch");
  contract = normalizeAddress(contract);
  if (!Number.isSafeInteger(chainId) || chainId <= 0 || contract === ZeroAddress) throw new Error("Invalid registry");
  if (vault.chainId !== chainId || vault.contract !== contract) throw new Error("Signed registry mismatch");
  checkWrappedSeed(bundle.wrappedSeed, vault);
  const { publicKey, keyId } = vault;

  const dek = crypto.getRandomValues(new Uint8Array(32));
  try {
    const key = await crypto.subtle.importKey("raw", dek, "AES-GCM", false, ["encrypt"]);
    const iv = crypto.getRandomValues(new Uint8Array(12));
    const encrypted = await crypto.subtle.encrypt({ name: "AES-GCM", iv }, key, bytes);
    const file = new Uint8Array(iv.length + encrypted.byteLength);
    file.set(iv);
    file.set(new Uint8Array(encrypted), iv.length);

    const ciphertext = await pqEncrypt(publicKey, dek, {
      keyId,
      context: { domain: "lit-pq/licensed-file/v2", chainId, contract, fileHash: await sha256Hex(file) },
    });
    return { file, ciphertext, fileId: await fileIdFor(ciphertext) };
  } finally {
    dek.fill(0);
  }
}

async function checkArchive(archive, fileId) {
  const { file, ciphertext } = archive ?? {};
  if (
    !(file instanceof Uint8Array) || file.length < 12 + 16 ||
    (await fileIdFor(ciphertext)) !== fileId || (await sha256Hex(file)) !== ciphertext.context.fileHash
  ) throw new Error("File or key envelope does not match the registered file ID");
  return file;
}

async function openFile(file, keyId, responseKey, reply) {
  if (reply?.keyId !== keyId || reply.context?.domain !== "lit-pq/response/v1" || reply.context.keyId !== keyId) {
    throw new Error("Unexpected vault response");
  }
  const dek = await pqDecryptBytes(responseKey, reply);
  try {
    if (dek.length !== 32) throw new Error("Invalid DEK length");
    const key = await crypto.subtle.importKey("raw", dek, "AES-GCM", false, ["decrypt"]);
    const iv = file.subarray(0, 12);
    return new Uint8Array(await crypto.subtle.decrypt({ name: "AES-GCM", iv }, key, file.subarray(12)));
  } finally {
    dek.fill(0);
  }
}

// Obtain fileId independently of the archive. Only params leave the reader.
export async function requestFileKey(wallet, fileId, revision, archive) {
  if (typeof revision === "string" && /^[1-9]\d{0,19}$/.test(revision)) revision = BigInt(revision);
  if ((typeof revision !== "bigint" && !Number.isSafeInteger(revision)) || revision < 1 || revision >= 2n ** 64n) {
    throw new Error("Expected a positive uint64 revision");
  }
  await checkArchive(archive, fileId);
  let { publicKeyB64, secretKey } = generateEphemeralKeypair();
  function discard() {
    secretKey?.fill(0);
    secretKey = null;
  }

  async function open(reply) {
    if (!secretKey) throw new Error("Response key already consumed. Sign a fresh request.");
    const responseKey = secretKey;
    secretKey = null; // Claim the one attempt before any await.
    try {
      const file = await checkArchive(archive, fileId);
      return await openFile(file, archive.ciphertext.keyId, responseKey, reply);
    } catch (cause) {
      throw new Error("Could not open file. Check the archive and sign a fresh request.", { cause });
    } finally {
      responseKey.fill(0);
    }
  }

  try {
    const expiresAt = Math.floor(Date.now() / 1000) + 60;
    const message = await releaseMessage(fileId, revision, publicKeyB64, expiresAt);
    const signature = await wallet.signMessage(message);
    if (Math.floor(Date.now() / 1000) >= expiresAt) throw new Error("Request expired while signing. Sign a fresh request.");
    return {
      params: { op: "release", fileId, responsePublicKey: publicKeyB64, auth: { expiresAt, signature } },
      open, discard,
    };
  } catch (error) {
    discard();
    throw error;
  }
}
