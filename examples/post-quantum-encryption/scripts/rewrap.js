// Zero-re-encryption key migration / re-wrap inside the TEE.
//
// In hosted mode (`PQ_STORE_URL` set): mints single-use `fetch` + `update` grants
// (owner `LIT_API_KEY` required), and the Lit Action fetches `wrappedSeed` from
// `lit-payments`, re-wraps the exact same 32-byte X-Wing seed under the new
// PKP/mode, and atomically CAS-PUTs the replacement directly back to Railway.
//
// Crash-safe secret rotation: any new `EXTERNAL_PQ_SECRET` is persisted to `.env`
// under `PENDING_EXTERNAL_PQ_SECRET` (mode 0600) BEFORE invoking the TEE, and
// promoted to `EXTERNAL_PQ_SECRET` only after the store commits. If a network drop
// happens mid-flight, both the old and pending secrets remain on disk so you can
// check which one committed without losing access to the key.
//
// Usage:
//   npm run rewrap -- --split              # Upgrade pkp-only -> split (or rotate EXTERNAL_PQ_SECRET)
//   npm run rewrap -- --pkp-only           # Move split -> pkp-only (e.g. after future PQ KMS upgrade)
//   npm run rewrap -- --rotate-pkp         # Move wrappedSeed from VAULT_PKP_ADDRESS to ROTATION_PKP_ADDRESS
//   npm run rewrap -- --allow-classical-tls# Bypass hybrid PQ TLS check (testing only)

import fs from "node:fs";
import path from "node:path";
import { Wallet } from "ethers";
import * as env from "./_env.js";
import { runAction } from "./_lit.js";
import { assertHybridPqTls } from "./_tls.js";
import {
  generateChallenge,
  generateExternalSecret,
  mintOpGrant,
  signRewrapAuth,
  verifyKeyBinding,
} from "../client/pqCrypto.js";

async function main() {
  env.load();
  const args = new Set(process.argv.slice(2));
  const toSplit = args.has("--split");
  const toPkpOnly = args.has("--pkp-only");
  const rotatePkp = args.has("--rotate-pkp");
  const allowClassicalTls = args.has("--allow-classical-tls");

  if (toSplit && toPkpOnly) {
    throw new Error("Specify at most one of --split or --pkp-only");
  }
  if (process.env.PENDING_EXTERNAL_PQ_SECRET) {
    throw new Error(
      "PENDING_EXTERNAL_PQ_SECRET is present in .env from an interrupted earlier rewrap. " +
        "Test `npm run decrypt` (or swap PENDING_EXTERNAL_PQ_SECRET into EXTERNAL_PQ_SECRET) " +
        "and remove PENDING_EXTERNAL_PQ_SECRET before running another rewrap."
    );
  }

  const pubPath = path.join(env.DATA_DIR, "public-key.json");
  const seedPath = path.join(env.DATA_DIR, "wrapped-seed.private.json");
  if (!fs.existsSync(pubPath)) {
    throw new Error(`Missing ${pubPath} — run \`npm run keygen\` first`);
  }

  const pubBundle = JSON.parse(fs.readFileSync(pubPath, "utf8"));
  const storeUrl = process.env.PQ_STORE_URL?.trim() || pubBundle.storeUrl || null;
  const litApiBase = process.env.LIT_API_BASE || "https://api2.chipotle.litprotocol.com";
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
  const hasFetchSecret = Boolean(pubBundle.hasFetchSecret);

  const oldExternalSecret = currentMode === "split" ? process.env.EXTERNAL_PQ_SECRET : null;
  if (currentMode === "split" && !oldExternalSecret) {
    throw new Error("Current key uses split mode; EXTERNAL_PQ_SECRET must be set in .env");
  }
  const fetchSecret = hasFetchSecret ? process.env.FETCH_PQ_SECRET || null : null;
  if (hasFetchSecret && !fetchSecret) {
    throw new Error("Key requires FETCH_PQ_SECRET in .env");
  }

  const targetMode = toSplit ? "split" : toPkpOnly ? "pkp-only" : currentMode;
  const newExternalSecret = targetMode === "split" ? generateExternalSecret() : null;

  if (oldExternalSecret || newExternalSecret || fetchSecret) {
    const tlsInfo = await assertHybridPqTls(litApiBase, { allowClassical: allowClassicalTls });
    if (tlsInfo.group) {
      console.log(`✓ Verified hybrid PQ TLS to ${tlsInfo.origin} (${tlsInfo.group}, ${tlsInfo.cipher})`);
    }
  }

  const newPkpId = rotatePkp
    ? currentPkpId.toLowerCase() === process.env.VAULT_PKP_ADDRESS?.toLowerCase()
      ? process.env.ROTATION_PKP_ADDRESS
      : process.env.VAULT_PKP_ADDRESS
    : currentPkpId;
  if (!newPkpId) {
    throw new Error("Missing ROTATION_PKP_ADDRESS in .env — run `npm run setup` first");
  }

  let fetchGrant = null;
  let updateGrant = null;
  if (storeUrl) {
    const actionAddr = process.env.ACTION_WALLET_ADDRESS;
    const ownerKey = process.env.LIT_API_KEY;
    if (!actionAddr || !ownerKey) {
      throw new Error(
        "ACTION_WALLET_ADDRESS and LIT_API_KEY (account owner master key) are required to rewrap a hosted key"
      );
    }
    const fg = await mintOpGrant(storeUrl, ownerKey, {
      op: "fetch",
      actionAddress: actionAddr,
      keyId,
    });
    const ug = await mintOpGrant(storeUrl, ownerKey, {
      op: "update",
      actionAddress: actionAddr,
      keyId,
    });
    fetchGrant = fg.grant;
    updateGrant = ug.grant;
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

  // Persist the new external secret BEFORE calling the TEE so a mid-flight network
  // failure after Railway commits the CAS PUT can never permanently strand the key.
  if (newExternalSecret) {
    env.upsert("PENDING_EXTERNAL_PQ_SECRET", newExternalSecret);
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
    fetchGrant,
    updateGrant,
    fetchSecret,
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
    const verified = verifyKeyBinding(res, {
      expectedActionAddress: process.env.ACTION_WALLET_ADDRESS,
      expectedPkpId: newPkpId,
      expectedChallenge: challenge,
    });
    console.log(`✓ Verified refreshed keyBinding signature for PKP ${verified.pkpId}`);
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
        wrapSource: res.wrapSource,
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
    env.remove("PENDING_EXTERNAL_PQ_SECRET");
  }

  console.log("\n✓ Re-wrap complete (old wrappedSeed overwritten via CAS).");
  console.log("  Public X-Wing key: UNCHANGED — existing ciphertexts need ZERO re-encryption.");
  console.log(`  New mode:          ${res.mode} (${res.wrapSource})`);
  console.log(`  New PKP:           ${res.pkpId}`);
  console.log("\nRun `npm run decrypt` now to verify existing ciphertexts still open!");
}

main().catch((err) => {
  console.error("rewrap failed:", err.message);
  process.exit(1);
});
