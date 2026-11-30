import { importBytes } from "ipfs-unixfs-importer";
import { fixedSize } from "ipfs-unixfs-importer/chunker";
import { balanced } from "ipfs-unixfs-importer/layout";
import { sha256 } from "@noble/hashes/sha2.js";
import hashes from "./authority-predecessors.json";
import {
  canonical,
  hex,
  utf8,
  requireThat,
  verifyReceipt,
} from "../protocol/crypto.ts";
import { textFetch } from "../protocol/http.ts";
import type { Authority, Credentials, Signed } from "../protocol/schema.ts";
import type { LitRuntime } from "./types.ts";
declare const Lit: LitRuntime;

// Only immutable, reviewed predecessor bytes are accepted, and only as data.
// No fetched source is evaluated or imported. The reconstructed CID binds both
// those bytes and this exact vault's canonical authority document.
export async function verifyPredecessor(
  signed: Signed<Credentials>,
  authority: Authority,
  vaultId: string,
) {
  for (const hash of hashes) {
    const code = await textFetch(
      `${authority.registry}/api/templates/${hash}`,
      {},
      8000,
      4 * 1024 * 1024,
    );
    requireThat(hex(sha256(utf8(code))) === hash);
    const source =
      code +
      "\nconst KEYCHAIN_MANIFEST=" +
      canonical(authority) +
      ";\nasync function main(params){return KeychainAction.run(KEYCHAIN_MANIFEST,params)}\n";
    const result = await importBytes(
      utf8(source),
      { put: async (cid) => cid },
      {
        cidVersion: 0,
        rawLeaves: false,
        leafType: "file",
        chunker: fixedSize({ chunkSize: 262144 }),
        layout: balanced({ maxChildrenPerNode: 174 }),
      },
    );
    const publicKey = (
      await Lit.Actions.getLitActionPublicKey({ ipfsId: result.cid.toString() })
    ).replace(/^0x/, "");
    try {
      verifyReceipt(signed, publicKey, vaultId);
      return;
    } catch {}
  }
  throw new Error("Unrecognized credential receipt");
}
