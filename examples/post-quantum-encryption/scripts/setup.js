// One-shot setup for the post-quantum-encryption example.
//
// Provide in .env before running:
//   LIT_API_KEY   Account-level (master) Lit API key
//
// What this script does, in order:
//   1. Compute the pqVault action's IPFS CID (plus a tiny address-deriver helper)
//   2. Mint two dedicated encrypt-only Vault PKPs (primary + rotation target)
//   3. Create a permission group pinning ONLY these exact CIDs (no wildcard!) and
//      both Vault PKPs, then mint a scoped execute-only usage API key
//   4. Derive the pqVault action's CID-bound EVM address so clients can verify
//      real-time `keyBinding` signatures on generated X-Wing public keys

import fs from "node:fs";
import * as env from "./_env.js";
import { ACTION_FILE, runAction } from "./_lit.js";

const ADDRESS_DERIVER_CODE = `
async function main({ ipfsId }) {
  const walletAddress = await Lit.Actions.getLitActionWalletAddress({ ipfsId });
  return { walletAddress };
}
`;

async function main() {
  env.load();
  const {
    LIT_API_BASE = "https://api2.chipotle.litprotocol.com",
    LIT_API_KEY,
  } = process.env;

  if (!LIT_API_KEY) {
    throw new Error("LIT_API_KEY is required in .env. Copy .env.example to .env and fill it in.");
  }

  const vaultCode = fs.readFileSync(ACTION_FILE, "utf8");

  console.log("Step 1/5: Computing action CIDs...");
  const vaultCid = await getActionCid(LIT_API_BASE, LIT_API_KEY, vaultCode);
  const deriverCid = await getActionCid(LIT_API_BASE, LIT_API_KEY, ADDRESS_DERIVER_CODE);
  env.upsert("ACTION_IPFS_CID", vaultCid);
  console.log(`  ACTION_IPFS_CID=${vaultCid}`);

  console.log("Step 2/5: Minting dedicated encrypt-only Vault PKPs...");
  const vaultPkp = (await call(LIT_API_BASE, LIT_API_KEY, "create_wallet", { method: "POST" }))
    .wallet_address;
  const rotationPkp = (await call(LIT_API_BASE, LIT_API_KEY, "create_wallet", { method: "POST" }))
    .wallet_address;
  env.upsert("VAULT_PKP_ADDRESS", vaultPkp);
  env.upsert("ROTATION_PKP_ADDRESS", rotationPkp);
  console.log(`  VAULT_PKP_ADDRESS=${vaultPkp}`);
  console.log(`  ROTATION_PKP_ADDRESS=${rotationPkp}`);

  console.log("Step 3/5: Creating pinned group (no wildcard) and adding PKPs + CIDs...");
  const groupId = await addGroup(LIT_API_BASE, LIT_API_KEY);
  env.upsert("GROUP_ID", String(groupId));
  await addPkpToGroup(LIT_API_BASE, LIT_API_KEY, groupId, vaultPkp);
  await addPkpToGroup(LIT_API_BASE, LIT_API_KEY, groupId, rotationPkp);
  await addAction(
    LIT_API_BASE,
    LIT_API_KEY,
    vaultCid,
    "pqVault",
    "Post-quantum hybrid encryption vault (X-Wing + AES-256-GCM)"
  );
  await addActionToGroup(LIT_API_BASE, LIT_API_KEY, groupId, vaultCid);
  await addActionToGroup(LIT_API_BASE, LIT_API_KEY, groupId, deriverCid);
  console.log(`  GROUP_ID=${groupId}`);

  console.log("Step 4/5: Minting scoped execute-only usage API key...");
  const usageKey = await createUsageApiKey(LIT_API_BASE, LIT_API_KEY, groupId);
  env.upsert("LIT_USAGE_API_KEY", usageKey);
  console.log(`  LIT_USAGE_API_KEY=${usageKey.slice(0, 12)}... (written to .env)`);

  console.log("Step 5/5: Deriving pqVault action identity address (for keyBinding verification)...");
  const { walletAddress } = await runAction(
    { ipfsId: vaultCid },
    { retries: 10, delayMs: 3000, codeOverride: ADDRESS_DERIVER_CODE }
  );
  if (!walletAddress) throw new Error("failed to derive action wallet address");
  env.upsert("ACTION_WALLET_ADDRESS", walletAddress);
  console.log(`  ACTION_WALLET_ADDRESS=${walletAddress}`);

  console.log("\n✓ Setup complete.\n");
  console.log("  Vault PKP:       ", process.env.VAULT_PKP_ADDRESS);
  console.log("  Rotation PKP:    ", process.env.ROTATION_PKP_ADDRESS);
  console.log("  Action CID:      ", process.env.ACTION_IPFS_CID);
  console.log("  Action Address:  ", process.env.ACTION_WALLET_ADDRESS);
  console.log("  Group ID:        ", process.env.GROUP_ID);
  console.log("\nNext steps:");
  console.log("  npm run keygen                         # Mode 1: PKP-wrapped random X-Wing key");
  console.log("  npm run keygen -- --split              # Mode 2: PKP + independent non-EC secret");
  console.log("  npm run encrypt -- \"Top secret text\"   # 100% offline client-side X-Wing encrypt");
  console.log("  npm run decrypt                        # Gated TEE decrypt + ephemeral PQ response");
  console.log("  npm run rewrap -- --split              # Upgrade key in-place (zero re-encryption!)");
}

async function call(base, apiKey, endpoint, init = {}) {
  const res = await fetch(`${base}/core/v1/${endpoint}`, {
    ...init,
    headers: {
      "X-Api-Key": apiKey,
      "Content-Type": "application/json",
      ...(init.headers || {}),
    },
  });
  const body = await res.json();
  if (!res.ok) {
    const msg = body.message || body.error || JSON.stringify(body);
    const err = new Error(`${endpoint} -> ${res.status}: ${msg}`);
    err.body = body;
    throw err;
  }
  return body;
}

async function getActionCid(base, apiKey, code) {
  return call(base, apiKey, "get_lit_action_ipfs_id", {
    method: "POST",
    body: JSON.stringify(code),
  });
}

async function addGroup(base, apiKey) {
  const body = await call(base, apiKey, "add_group", {
    method: "POST",
    body: JSON.stringify({
      group_name: "post-quantum-encryption",
      group_description: "Pinned group for X-Wing post-quantum encryption vault",
      pkp_ids_permitted: [],
      cid_hashes_permitted: [],
    }),
  });
  return body.group_id;
}

async function addPkpToGroup(base, apiKey, groupId, pkpId) {
  return call(base, apiKey, "add_pkp_to_group", {
    method: "POST",
    body: JSON.stringify({ group_id: Number(groupId), pkp_id: pkpId }),
  });
}

async function addAction(base, apiKey, cid, name, description) {
  return call(base, apiKey, "add_action", {
    method: "POST",
    body: JSON.stringify({ action_ipfs_cid: cid, name, description }),
  });
}

async function addActionToGroup(base, apiKey, groupId, cid) {
  return call(base, apiKey, "add_action_to_group", {
    method: "POST",
    body: JSON.stringify({ group_id: Number(groupId), action_ipfs_cid: cid }),
  });
}

async function createUsageApiKey(base, apiKey, groupId) {
  const body = await call(base, apiKey, "add_usage_api_key", {
    method: "POST",
    body: JSON.stringify({
      name: "pq-vault-executor",
      description: "Scoped execute-only key for pqVault example",
      can_create_groups: false,
      can_delete_groups: false,
      can_create_pkps: false,
      manage_ipfs_ids_in_groups: [],
      add_pkp_to_groups: [],
      remove_pkp_from_groups: [],
      execute_in_groups: [Number(groupId)],
    }),
  });
  if (!body.usage_api_key) {
    throw new Error(`add_usage_api_key returned no key: ${JSON.stringify(body)}`);
  }
  return body.usage_api_key;
}

main().catch((err) => {
  console.error("\nSetup failed:", err.message);
  if (err.body) console.error("Server said:", err.body);
  process.exit(1);
});
