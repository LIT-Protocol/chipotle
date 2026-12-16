import {
  DATA_ALG,
  PROTOCOL_VERSION,
  canonical,
  generateEphemeralKeypair,
  normalizeAddress,
  pqDecryptLocal,
  pqEncrypt,
  sha256Hex,
  verifyKeyBinding,
} from "../client/pqCrypto.js";
import { validateFileEnvelope } from "./shared.js";

const utf8 = (s) => new TextEncoder().encode(s);

// The publisher registers this exact envelope, including its authenticated
// context, with FileLicense. A reader gets the file ID from the publisher.
export async function fileIdFor(ciphertext) {
  validateFileEnvelope(ciphertext, PROTOCOL_VERSION, DATA_ALG);
  return "0x" + (await sha256Hex(utf8(canonical(ciphertext))));
}

export async function encryptFile(bytes, bundle, verification, { chainId, contract }) {
  const vault = verifyKeyBinding(bundle, verification);
  if (vault.mode !== "split") throw new Error("Expected a split vault");
  const dek = crypto.getRandomValues(new Uint8Array(32));
  try {
    const key = await crypto.subtle.importKey("raw", dek, "AES-GCM", false, ["encrypt"]);
    const iv = crypto.getRandomValues(new Uint8Array(12));
    const encrypted = await crypto.subtle.encrypt({ name: "AES-GCM", iv }, key, bytes);
    const file = new Uint8Array(iv.length + encrypted.byteLength);
    file.set(iv);
    file.set(new Uint8Array(encrypted), iv.length);

    const ciphertext = await pqEncrypt(vault.publicKey, dek, {
      keyId: vault.keyId,
      context: {
        domain: "lit-pq/licensed-file/v1",
        chainId,
        contract: normalizeAddress(contract),
        pkpId: vault.pkpId,
        fileHash: await sha256Hex(file),
      },
    });
    return { file, ciphertext, fileId: await fileIdFor(ciphertext) };
  } finally {
    dek.fill(0);
  }
}

// Only send params. The single-use response private key stays with the reader.
export async function requestFileKey(wallet, fileId, revision) {
  const { publicKeyB64, secretKey } = generateEphemeralKeypair();
  const expiresAt = Math.floor(Date.now() / 1000) + 60;
  const payload = {
    domain: "lit-pq/release-file-key/v1",
    fileId,
    revision: revision.toString(),
    responsePublicKeyHash: await sha256Hex(utf8(publicKeyB64)),
    expiresAt,
  };
  const signature = await wallet.signMessage(canonical(payload));
  return {
    params: { op: "release", responsePublicKey: publicKeyB64, auth: { expiresAt, signature } },
    async open({ file, ciphertext }, encryptedResponse) {
      try {
        if ((await fileIdFor(ciphertext)) !== fileId || (await sha256Hex(file)) !== ciphertext.context.fileHash) {
          throw new Error("File or key envelope does not match the registered file ID");
        }
        const { bytes } = await pqDecryptLocal(secretKey, encryptedResponse);
        try {
          if (bytes.length !== 32) throw new Error("Invalid DEK length");
          const key = await crypto.subtle.importKey("raw", bytes, "AES-GCM", false, ["decrypt"]);
          const iv = file.subarray(0, 12);
          const plaintext = await crypto.subtle.decrypt({ name: "AES-GCM", iv }, key, file.subarray(12));
          return new Uint8Array(plaintext);
        } finally {
          bytes.fill(0);
        }
      } finally {
        secretKey.fill(0);
      }
    },
  };
}
