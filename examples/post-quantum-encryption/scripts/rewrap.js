// Zero-re-encryption key migration / re-wrap inside the TEE.
//
// In hosted mode (`PQ_STORE_URL` set): the action fetches `wrappedSeed` from
// `lit-payments`, re-wraps the exact same 32-byte X-Wing seed under the new
// PKP/mode, and atomically PUTs the replacement directly back to Railway.
//
// Usage:
//   npm run rewrap -- --split        # Upgrade pkp-only -> split (or rotate EXTERNAL_PQ_SECRET)
//   npm run rewrap -- --pkp-only     # Move split -> pkp-only (e.g. after future PQ KMS upgrade)
//   npm run rewrap -- --rotate-pkp   # Move wrappedSeed from VAULT_PKP_ADDRESS to ROTATION_PKP_ADDRESS

import fs from "node:fs";
import path from "node:path";
import { Wallet } from "ethers";
import * as env from "./_env.js";
import { runAction } from "./_lit.js";
import {
  generateChallenge,
  generateExternalSecret,
  signRewrapAuth,
  verifyKeyBinding,
} from "../client/pqCrypto.js";

async function main() {
  env.load();
  const args = new Set(process.argv.slice(2));
  const toSplit = args.has("--split");
  const toPkpOnly = args.has("--pkp-only");
  const rotatePkp = args.has("--rotate-pkp");

  if (toSplit && toPkpOnly) {
    throw new Error("Specify at most one of --split or --pkp-only");
  }

  const pubPath = path.join(env.DATA_DIR, "public-key.json");
  const seedPath = path.join(env.DATA_DIR, "wrapped-seed.private.json");
  if (!fs.existsSync(pubPath)) {
    throw new Error(`Missing ${pubPath} — run \`npm run keygen\` first`);
  }

  const pubBundle = JSON.parse(fs.readFileSync(pubPath, "utf8"));
  const storeUrl = process.env.PQ_STORE_URL?.trim() || pubBundle.storeUrl || null;
  let currentWrapped = null;
  if (!storeUrl) {
    if (!fs.existsSync(seedPath)) {
      throw new Error(`Missing ${seedPath} and PQ_STORE_URL is unset`);
    }
    currentWrapped = JSON.parse(fs.readFileSync(seedPath, "utf8"));
  }

  const currentMode = currentWrapped?.mode ?? pubBundle.mode;
  const currentPkpId = currentWrapped?.pkpId ?? pubBundle.pkpId;
  const keyId = currentWrapped?.keyId ?? pubBundle.keyId;
  const authorizedDecryptor = currentWrapped?.authorizedDecryptor ?? pubBundle.authorizedDecryptor;

  const oldExternalSecret = currentMode === "split" ? process.env.EXTERNAL_PQ_SECRET : null;
  if (currentMode === "split" && !oldExternalSecret) {
    throw new Error("Current key uses split mode; EXTERNAL_PQ_SECRET must be set in .env");
  }

  const targetMode = toSplit ? "split" : toPkpOnly ? "pkp-only" : currentMode;
  const newExternalSecret = targetMode === "split" ? generateExternalSecret() : null;

  const newPkpId = rotatePkp
    ? currentPkpId.toLowerCase() === process.env.VAULT_PKP_ADDRESS?.toLowerCase()
      ? process.env.ROTATION_PKP_ADDRESS
      : process.env.VAULT_PKP_ADDRESS
    : currentPkpId;
  if (!newPkpId) {
    throw new Error("Missing ROTATION_PKP_ADDRESS in .env — run `npm run setup` first");
  }

  let auth = null;
  if (authorizedDecryptor) {
    const priv = process.env.DECRYPTOR_PRIVATE_KEY;
    if (!priv) {
      throw new Error(
        `Key is gated to ${authorizedDecryptor}; set DECRYPTOR_PRIVATE_KEY in .env`
      );
    }
    auth = await signRewrapAuth(new Wallet(priv), {
      keyId,
      oldPkpId: currentPkpId,
      newPkpId,
      newMode: targetMode,
      newAuthorizedDecryptor: authorizedDecryptor,
    });
  }

  const challenge = generateChallenge();
  console.log(
    `Re-wrapping key ${keyId}: ${currentMode} (${currentPkpId}) -> ${targetMode} (${newPkpId}) [store=${storeUrl || "local"}]...`
  );

  const res = await runAction({
    op: "rewrap",
    pkpId: currentPkpId,
    keyId,
    storeUrl,
    wrappedSeed: currentWrapped,
    externalSecret: oldExternalSecret,
    newPkpId,
    newExternalSecret,
    challenge,
    auth,
  });

  if (!res?.ok) {
    throw new Error(`rewrap failed: ${JSON.stringify(res)}`);
  }

  if (process.env.ACTION_WALLET_ADDRESS) {
    verifyKeyBinding(res.keyBinding, process.env.ACTION_WALLET_ADDRESS, challenge);
    console.log("✓ Verified refreshed keyBinding signature");
  }

  if (pubBundle.publicKey !== res.publicKey) {
    throw new Error("public key changed unexpectedly during rewrap!");
  }
  fs.writeFileSync(
    pubPath,
    JSON.stringify(
      {
        ...pubBundle,
        mode: res.mode,
        pkpId: res.pkpId,
        keyBinding: res.keyBinding,
        stored: Boolean(res.stored),
        storeUrl,
      },
      null,
      2
    ) + "\n"
  );

  if (!res.stored) {
    fs.writeFileSync(seedPath, JSON.stringify(res.wrappedSeed, null, 2) + "\n", { mode: 0o600 });
  }
  if (newExternalSecret) {
    env.upsert("EXTERNAL_PQ_SECRET", newExternalSecret);
  }

  console.log("\n✓ Re-wrap complete (old wrappedSeed overwritten).");
  console.log("  Public X-Wing key: UNCHANGED — existing ciphertexts need ZERO re-encryption.");
  console.log(`  New mode:          ${res.mode}`);
  console.log(`  New PKP:           ${res.pkpId}`);
  console.log("\nRun `npm run decrypt` now to verify existing ciphertexts still open!");
}

main().catch((err) => {
  console.error("rewrap failed:", err.message);
  process.exit(1);
});
