import { test } from "node:test";
import { readFile } from "node:fs/promises";
import { actionCid } from "../protocol/actions.ts";
import { keyFor } from "./harness.ts";
import assert from "node:assert/strict";
import { privateKeyToAccount } from "viem/accounts";
import {
  OwnerClient,
  LitConnection,
  authorizationTypedData,
  type Authority,
} from "../sdk/src/index.ts";
import {
  hex,
  randomBytes,
  makeReceipt,
  nowSeconds,
  digest,
} from "../protocol/crypto.ts";
const api = process.env.KEYCHAIN_TEST_API;
const lit = process.env.KEYCHAIN_TEST_LIT || "http://127.0.0.1:55440";
const predecessor =
  "409e3ba6eae721c8e2a0a654b846eb8df33986f1fcc869595020f63725f1f4a2";

test(
  "authority cutover preserves approved owners and rejects legacy root recovery",
  { skip: !api },
  async () => {
    assert.ok(["localhost", "127.0.0.1"].includes(new URL(api!).hostname));
    const root = privateKeyToAccount(`0x${hex(randomBytes())}`);
    const recovery = privateKeyToAccount(`0x${hex(randomBytes())}`);
    const owner = {
      kind: "wallet" as const,
      address: root.address.toLowerCase(),
    };
    const backup = {
      kind: "wallet" as const,
      address: recovery.address.toLowerCase(),
    };
    const authority: Authority = {
      v: 2,
      network: "test",
      registry: api!,
      owner,
    };
    const make = (account: typeof root, authorityRelease?: string) =>
      new OwnerClient(
        authority,
        async (challenge) => ({
          kind: "wallet",
          owner: { kind: "wallet", address: account.address.toLowerCase() },
          challenge,
          signature: await account.signTypedData(
            authorizationTypedData(challenge),
          ),
        }),
        new LitConnection(lit),
        120000,
        { authorityRelease },
      );
    let cookie = "";
    const original = globalThis.fetch;
    globalThis.fetch = async (input, init) => {
      if (!String(input).startsWith(api!)) return original(input, init);
      const headers = new Headers(init?.headers);
      if (cookie) headers.set("Cookie", cookie);
      const response = await original(input, { ...init, headers });
      const set = response.headers.get("set-cookie");
      if (set) cookie = set.split(";")[0];
      return response;
    };
    try {
      const initial = make(root);
      await initial.login();
      const before = (await initial.api("/api/me")).authorities;
      const code = await readFile(
        new URL(
          `../actions/archive/authority/${predecessor}.js`,
          import.meta.url,
        ),
        "utf8",
      );
      const document = {
        v: 2 as const,
        domain: "lit-keychain/v2" as const,
        kind: "credentials" as const,
        vaultId: initial.vaultId,
        epoch: 1,
        previousHash: null,
        owners: [owner],
        notBefore: nowSeconds(),
        expiresAt: null,
      };
      const credentials = {
        document,
        receipt: makeReceipt(
          document,
          keyFor(await actionCid(authority, code)),
          nowSeconds(),
        ),
      };
      await OwnerClient.restoreCredentials(
        { authority, credentials },
        new LitConnection(lit),
      );
      assert.deepEqual(
        (await initial.api("/api/me")).authorities,
        before,
        "restore must not enroll a legacy authority on an existing vault",
      );
      const old = make(root, predecessor);
      await old.login();
      const secret = await old.create("MIGRATION_TEST", "test-only");
      // A root-only legacy vault has no credential receipt yet. The current SDK
      // chooses the existing secret's signer, not the upgraded login release.
      await initial.updateCredentials([owner, backup]);
      await old.login();
      const upgraded = make(recovery);
      await upgraded.login(); // new release authenticates predecessor receipt
      const current = (await upgraded.getCredentials())!;
      const incompatible = await upgraded.authorize({
        ...current.document,
        epoch: current.document.epoch + 1,
        previousHash: digest(current.document),
      });
      await assert.rejects(
        upgraded.api("/api/credentials", {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(incompatible),
        }),
        /credential_release_migration_required/,
      );
      const extra = privateKeyToAccount(`0x${hex(randomBytes())}`);
      await upgraded.updateCredentials([
        owner,
        backup,
        { kind: "wallet", address: extra.address.toLowerCase() },
      ]);
      await upgraded.login();
      const disabled = await upgraded.setPolicy(secret, { disabled: true });
      assert.equal(
        disabled.policy.document.disabled,
        true,
        "adding a recovery owner must preserve legacy secret management",
      );

      await assert.rejects(
        upgraded.updateCredentials([backup]),
        /root_owner_removal_requires_migration/,
      );
      await upgraded.deleteSecret(secret.manifest.document.manifest.secretId);
      const { authorityCid: _recorded, ...savedLogin } = await initial.api(
        "/auth/challenge",
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(authority),
        },
      );
      const savedReceipt = await initial.authorize(savedLogin);
      await upgraded.updateCredentials([backup]);
      await assert.rejects(
        initial.api("/auth/login", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ authority, authorization: savedReceipt }),
        }),
        /challenge_used_or_expired|authorization_denied/,
      );

      await upgraded.login();
      await assert.rejects(old.login()); // old release's fallback cannot reach API session
      const otherLegacy = make(
        root,
        "1c042eed5e526f747a7533cedb0f3b02dff8ad05143d07299717193b4f6e8e2b",
      );
      await assert.rejects(otherLegacy.login());
      await upgraded.login();
      assert.equal((await upgraded.api("/api/me")).vaultId, upgraded.vaultId);
    } finally {
      globalThis.fetch = original;
    }
  },
);
