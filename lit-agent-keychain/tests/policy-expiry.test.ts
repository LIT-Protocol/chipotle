import { test } from "node:test";
import assert from "node:assert/strict";
import { OwnerClient } from "../sdk/src/index.ts";
import { fixture } from "./harness.ts";
import { nowSeconds } from "../protocol/crypto.ts";

test("grant and disabled edits preserve expiry; lapsed policies never silently renew", async () => {
  const f = await fixture("export");
  let signed = 0;
  const client = {
    policyLifetimeCapDays: async () => null,
    authorize: async (document: unknown) => {
      signed++;
      return { document };
    },
    api: async () => ({}),
  } as unknown as OwnerClient;
  const bundle = {
    manifest: f.sign({
      v: 2,
      domain: "lit-keychain/v2",
      kind: "manifest",
      vaultId: f.manifest.vaultId,
      manifest: f.manifest,
      actionCid: f.cid,
    }),
    envelope: f.sign(f.envelope),
    policy: f.sign(f.policy),
  };
  for (const expiry of [null, nowSeconds() + 10 * 86400]) {
    bundle.policy.document.expiresAt = expiry;
    for (const changes of [
      { grants: [] },
      { disabled: true },
      { disabled: false },
    ]) {
      const updated = await OwnerClient.prototype.setPolicy.call(
        client,
        bundle as any,
        changes,
      );
      assert.equal(updated.policy.document.expiresAt, expiry);
    }
  }
  bundle.policy.document.expiresAt = nowSeconds() - 10;
  bundle.policy.document.disabled = false;
  const granted = bundle.policy.document.grants;
  assert.ok(granted.length > 0);
  const before = signed;
  // Anything that could switch access back on needs an explicit renewal.
  for (const changes of [
    { disabled: false },
    { grants: [...granted, { ...granted[0], agentPublicKey: "f".repeat(64) }] },
  ])
    await assert.rejects(
      OwnerClient.prototype.setPolicy.call(client, bundle as any, changes),
      /explicit expiry renewal/,
    );
  assert.equal(
    signed,
    before,
    "lapsed edit must not request approval for a renewed policy",
  );
  // Revoking or disabling still works on a lapsed policy, and never revives
  // the agents that remain: the signed revision is disabled.
  for (const changes of [
    { grants: [] },
    { grants: granted },
    { disabled: true },
  ]) {
    const revised = await OwnerClient.prototype.setPolicy.call(
      client,
      bundle as any,
      changes,
    );
    assert.equal(revised.policy.document.disabled, true);
    assert.ok(revised.policy.document.expiresAt! <= nowSeconds() + 3600);
    assert.ok(revised.policy.document.expiresAt! > nowSeconds());
  }
  const renewed = await OwnerClient.prototype.setPolicy.call(
    client,
    bundle as any,
    { days: 1, grants: [] },
  );
  assert.ok(renewed.policy.document.expiresAt! > nowSeconds());
  assert.deepEqual(renewed.policy.document.grants, []);
});
