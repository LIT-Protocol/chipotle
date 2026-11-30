import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { subscribe } from "./billing-fixture.ts";
import discoverySource from "../generated/discovery.ts";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { privateKeyToAccount } from "viem/accounts";
import {
  OwnerClient,
  LitConnection,
  authorizationTypedData,
} from "../sdk/src/index.ts";
import { randomBytes, hex } from "../protocol/crypto.ts";
const api = process.env.KEYCHAIN_TEST_API;
const database = process.env.KEYCHAIN_TEST_DATABASE_URL;
const lit = process.env.KEYCHAIN_TEST_LIT || "http://127.0.0.1:55440";
test(
  "global logout and vault deletion isolate tenants and remove all local ciphertext",
  { skip: !api || !database },
  async () => {
    assert.ok(["localhost", "127.0.0.1"].includes(new URL(database!).hostname));
    assert.match(new URL(database!).pathname, /test|_ci$/);
    const original = globalThis.fetch;
    let cookie = "";
    globalThis.fetch = async (input, init) => {
      if (!String(input).startsWith(api!)) return original(input, init);
      const headers = new Headers(init?.headers);
      if (cookie) headers.set("Cookie", cookie);
      const r = await original(input, { ...init, headers });
      if (r.headers.has("set-cookie"))
        cookie = r.headers.get("set-cookie")!.split(";")[0];
      return r;
    };
    const owner = () => {
      const wallet = privateKeyToAccount(`0x${hex(randomBytes())}`);
      const descriptor = {
        kind: "wallet" as const,
        address: wallet.address.toLowerCase(),
      };
      return new OwnerClient(
        { v: 2, network: "test", registry: api!, owner: descriptor },
        async (challenge) => ({
          kind: "wallet",
          owner: descriptor,
          challenge,
          signature: await wallet.signTypedData(
            authorizationTypedData(challenge),
          ),
        }),
        new LitConnection(lit),
      );
    };
    const sql = (query: string) =>
      execFileSync(
        "psql",
        [database!, "-At", "-v", "ON_ERROR_STOP=1", "-c", query],
        { encoding: "utf8" },
      ).trim();
    const post = (body: unknown) => ({
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    try {
      const c = owner();
      await c.login();
      const first = cookie;
      await c.login();
      const second = cookie;
      await c.api("/auth/logout-everywhere", { method: "POST" });
      for (const previous of [first, second]) {
        assert.equal(
          (await original(api + "/api/me", { headers: { Cookie: previous } }))
            .status,
          401,
        );
      }
      await c.login();
      await subscribe(c);
      const subscription = sql(
        `SELECT subscription_id FROM kc_subscriptions WHERE vault_id='${c.vaultId}'`,
      );
      const secret = await c.create(
        "DELETION_TEST",
        "never-retain-this-plaintext",
      );
      const secretId = secret.manifest.document.manifest.secretId;
      const executionKey = c.lit.usageApiKey;
      // Probe an action actually granted to this key, not arbitrary ungranted code.
      const probeExecutionKey = () =>
        original(lit + "/core/v1/lit_action", {
          ...post({
            code: discoverySource,
            js_params: { cid: secret.manifest.document.actionCid },
          }),
          headers: {
            "Content-Type": "application/json",
            "X-Api-Key": executionKey!,
            "X-Privacy-Mode": "true",
          },
        });
      assert.equal((await probeExecutionKey()).status, 200);

      assert.equal(
        sql(`SELECT count(*) FROM kc_envelopes WHERE secret_id='${secretId}'`),
        "1",
      );
      // A session cookie alone cannot delete a vault: it takes a fresh owner
      // approval issued for exactly this operation and this session.
      await assert.rejects(
        c.api("/api/account/delete", post({ confirmVaultId: c.vaultId })),
      );
      const approval = (operation: string) =>
        (c as any).securityApproval(operation);
      await assert.rejects(
        c.api(
          "/api/account/delete",
          post({
            confirmVaultId: "0".repeat(64),
            authorization: await approval("delete_account"),
          }),
        ),
        /vault_confirmation_required/,
      );
      await assert.rejects(
        c.api(
          "/api/account/delete",
          post({
            confirmVaultId: c.vaultId,
            authorization: await approval("disable"),
          }),
        ),
        /approval_used_or_expired/,
      );
      // An approval captured by one session is useless to another.
      const captured = await approval("delete_account");
      const approvingSession = cookie;
      await c.login();
      await assert.rejects(
        c.api(
          "/api/account/delete",
          post({ confirmVaultId: c.vaultId, authorization: captured }),
        ),
        /approval_used_or_expired/,
      );
      cookie = approvingSession;
      assert.equal(
        sql(`SELECT count(*) FROM kc_vaults WHERE id='${c.vaultId}'`),
        "1",
      );
      await c.deleteVault();
      assert.equal(
        sql(`SELECT count(*) FROM kc_vaults WHERE id='${c.vaultId}'`),
        "0",
      );
      assert.equal(
        sql(`SELECT count(*) FROM kc_envelopes WHERE secret_id='${secretId}'`),
        "0",
      );
      assert.equal(
        sql(`SELECT count(*) FROM kc_policies WHERE vault_id='${c.vaultId}'`),
        "0",
      );
      assert.equal(
        sql(`SELECT count(*) FROM kc_sessions WHERE vault_id='${c.vaultId}'`),
        "0",
      );
      assert.equal(
        sql(
          `SELECT count(*) FROM kc_vault_deletions WHERE vault_id='${c.vaultId}'`,
        ),
        "1",
      );
      await assert.rejects(c.login(), /account_deletion_pending/);
      // A different owner can still create its independent vault.
      const other = owner();
      await other.login();
      assert.notEqual(other.vaultId, c.vaultId);
      assert.equal((await other.api("/api/me")).vaultId, other.vaultId);
      // Checkout completion racing deletion must not create orphan recurring charges.
      const lateCheckout = await other.api("/api/billing/checkout", {
        method: "POST",
      });
      await other.deleteVault();
      const lateCompleted = await original(lateCheckout.url + "/complete", {
        method: "POST",
      });
      assert.equal(lateCompleted.status, 200);
      const lateCustomer = (await lateCompleted.json()).customer;
      const pendingOwner = owner();
      await pendingOwner.login();
      const openCheckout = await pendingOwner.api("/api/billing/checkout", {
        method: "POST",
      });
      await pendingOwner.deleteVault();

      // The real service worker owns remote cleanup; do not call a test-only route.
      const deadline = Date.now() + 90000;
      while (
        sql(
          `SELECT count(*) FROM kc_vault_deletions WHERE vault_id IN ('${c.vaultId}','${other.vaultId}','${pendingOwner.vaultId}')`,
        ) !== "0"
      ) {
        assert.ok(
          Date.now() < deadline,
          "paid account remote cleanup did not finish",
        );
        await delay(250);
      }
      const state = await (
        await original("http://127.0.0.1:55442/test/state")
      ).json();
      assert.equal(
        state.subscriptions.find((s: any) => s.id === subscription)?.status,
        "canceled",
      );
      assert.equal(
        state.subscriptions.find((s: any) => s.customer === lateCustomer)
          ?.status,
        "canceled",
      );
      const openId = new URL(openCheckout.url).pathname.split("/").at(-1);
      assert.equal(
        state.checkouts.find((s: any) => s.id === openId)?.status,
        "expired",
      );
      assert.ok(
        !(await original(openCheckout.url + "/complete", { method: "POST" }))
          .ok,
      );

      const rejected = await probeExecutionKey();
      assert.equal(rejected.status, 403);

      // A vault that never changed its owners leaves nothing behind, so its
      // owner can simply start again.
      assert.equal(
        sql(
          `SELECT count(*) FROM kc_vault_tombstones WHERE vault_id='${c.vaultId}'`,
        ),
        "0",
      );
      await c.login();
      assert.equal((await c.api("/api/me")).vaultId, c.vaultId);

      // A vault whose owners changed keeps one marker after deletion: it is
      // reopened only by restoring the owner set in force at deletion.
      const recovery = () => ({
        kind: "wallet" as const,
        address: privateKeyToAccount(
          `0x${hex(randomBytes())}`,
        ).address.toLowerCase(),
      });
      const rooted = owner();
      await rooted.login();
      const root = rooted.authority.owner;
      await rooted.updateCredentials([root, recovery()]);
      await rooted.login();
      const superseded = await rooted.getCredentials();
      await rooted.updateCredentials([root, recovery()]);
      await rooted.login();
      const final = await rooted.getCredentials();
      await rooted.deleteVault();
      const settled = async (vault: string) => {
        const until = Date.now() + 90000;
        while (
          sql(
            `SELECT count(*) FROM kc_vault_deletions WHERE vault_id='${vault}'`,
          ) !== "0"
        ) {
          assert.ok(Date.now() < until, "remote cleanup did not finish");
          await delay(250);
        }
      };
      await settled(rooted.vaultId);
      assert.equal(
        sql(
          `SELECT root_owner FROM kc_vault_tombstones WHERE vault_id='${rooted.vaultId}'`,
        ),
        "t",
      );
      const restore = (credentials: unknown) =>
        original(api + "/auth/restore-credentials", {
          ...post({ authority: rooted.authority, credentials }),
        });
      const stale = await restore(superseded);
      assert.equal(stale.status, 409);
      assert.deepEqual(await stale.json(), {
        error: "account_deleted_restore_owner_backup",
      });
      const exact = await restore(final);
      assert.equal(exact.status, 200);
      assert.equal((await exact.json()).restored, true);
      assert.equal(
        sql(
          `SELECT count(*) FROM kc_registry WHERE scope='credentials:${rooted.vaultId}'`,
        ),
        "1",
      );
      // Same deletion, but the original root had been removed from the owners.
      await rooted.login();
      sql(
        `UPDATE kc_vault_tombstones SET root_owner=false WHERE vault_id='${rooted.vaultId}'`,
      );
      await rooted.deleteVault();
      await settled(rooted.vaultId);
      // Deletion recomputes the marker from the owner set actually in force.
      assert.equal(
        sql(
          `SELECT root_owner FROM kc_vault_tombstones WHERE vault_id='${rooted.vaultId}'`,
        ),
        "t",
      );
      sql(
        `UPDATE kc_vault_tombstones SET root_owner=false WHERE vault_id='${rooted.vaultId}'`,
      );
      await assert.rejects(
        rooted.login(),
        /account_deleted_restore_owner_backup/,
      );
      assert.equal(
        sql(`SELECT count(*) FROM kc_vaults WHERE id='${rooted.vaultId}'`),
        "0",
      );
    } finally {
      globalThis.fetch = original;
    }
  },
);
