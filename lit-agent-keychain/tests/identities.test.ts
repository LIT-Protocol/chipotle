import { test } from "node:test";
import assert from "node:assert/strict";
import { p256 } from "@noble/curves/nist.js";
import { sha256 } from "@noble/hashes/sha2.js";
import { generateKeyPair, exportJWK, SignJWT } from "jose";
import { Harness, json, pubFor, keyFor } from "./harness.ts";
import { readFile, readdir } from "node:fs/promises";
import { actionCid, actionSource } from "../protocol/actions.ts";
import {
  randomBytes,
  randomId,
  hex,
  digest,
  utf8,
  b64u,
  unhex,
  agentPublicKey,
  signAgent,
  nowSeconds,
  makeReceipt,
  signAction,
} from "../protocol/crypto.ts";
import {
  GOOGLE_APPROVAL_LIFETIME,
  DOMAIN,
  V,
  type Authority,
  type Owner,
  type Challenge,
  type GoogleSession,
} from "../protocol/schema.ts";
function objects(owner: Owner) {
  const h = new Harness();
  const now = nowSeconds();
  const authority: Authority = {
    v: V,
    network: "test",
    registry: "https://keychain.test",
    owner,
  };
  const vaultId = digest(authority);
  const document = {
    v: V,
    domain: DOMAIN,
    kind: "login" as const,
    vaultId,
    challenge: randomId(),
    expiresAt: now + 120,
  };
  const challenge: Challenge = {
    v: V,
    domain: "lit-keychain/authorize/v2",
    vaultId,
    objectHash: digest(document),
    operation: "login",
    nonce: randomId(),
    issuedAt: now,
    expiresAt: now + 120,
  };
  return { h, authority, vaultId, document, challenge, now };
}
test("WebAuthn verifies P-256, origin, RP hash, operation challenge, UP and UV inside action", async () => {
  const privateKey = p256.utils.randomSecretKey();
  const owner: Extract<Owner, { kind: "passkey" }> = {
    kind: "passkey",
    publicKey: hex(p256.getPublicKey(privateKey, false)),
    credentialId: b64u(randomBytes()),
    rpId: "keychain.test",
    origin: "https://keychain.test",
  };
  const f = objects(owner);
  function proof(overrides: any = {}) {
    const client = utf8(
      JSON.stringify({
        type: "webauthn.get",
        challenge: b64u(unhex(digest(f.challenge))),
        origin: owner.origin,
        crossOrigin: false,
        ...overrides.client,
      }),
    );
    const auth = new Uint8Array(37);
    auth.set(sha256(utf8(overrides.rp || owner.rpId)));
    auth[32] = overrides.flags ?? 5;
    const signed = new Uint8Array(auth.length + 32);
    signed.set(auth);
    signed.set(sha256(client), auth.length);
    return {
      kind: "passkey",
      owner,
      challenge: f.challenge,
      clientDataJSON: b64u(client),
      authenticatorData: b64u(auth),
      signature: b64u(p256.sign(signed, privateKey, { format: "der" })),
    };
  }
  assert.equal(
    (await f.h.run(f.authority, { document: f.document, proof: proof() })).ok,
    true,
  );
  for (const override of [
    { client: { origin: "https://evil.test" } },
    { client: { challenge: b64u(randomBytes()) } },
    { client: { type: "webauthn.create" } },
    { client: { crossOrigin: true } },
    { client: { topOrigin: "https://evil.test" } },
    { rp: "evil.test" },
    { flags: 1 },
    { flags: 4 },
    { flags: 0 },
  ]) {
    assert.equal(
      (
        await f.h.run(f.authority, {
          document: f.document,
          proof: proof(override),
        })
      ).ok,
      false,
      JSON.stringify(override),
    );
  }
});
test("Google-only login binds a locally held session key; fresh-device sessions keep the same owner", async () => {
  const { publicKey, privateKey } = await generateKeyPair("RS256", {
    modulusLength: 2048,
  });
  const jwk = {
    ...(await exportJWK(publicKey)),
    kid: "test-key",
    alg: "RS256",
    use: "sig",
  };
  const owner: Extract<Owner, { kind: "google" }> = {
    kind: "google",
    subject: "123456789",
    clientId: "test.apps.googleusercontent.com",
  };
  const f = objects(owner);
  f.h.extraFetch = async (url) => {
    assert.equal(String(url), "https://www.googleapis.com/oauth2/v3/certs");
    return json({ keys: [jwk] });
  };
  async function proof(overrides: any = {}) {
    const key = randomBytes();
    const session: GoogleSession = {
      v: V,
      domain: "lit-keychain/google-session/v2",
      network: "test",
      registry: f.authority.registry,
      publicKey: agentPublicKey(key),
      nonce: randomId(),
      issuedAt: f.now,
      expiresAt: f.now + 600,
      scope: "authorize",
      ...overrides.session,
    };
    const token = await new SignJWT({
      iss: "https://accounts.google.com",
      aud: owner.clientId,
      sub: owner.subject,
      iat: f.now,
      exp: f.now + 3600,
      nonce: b64u(unhex(digest(session))),
      ...overrides.claims,
    })
      .setProtectedHeader({ alg: "RS256", kid: "test-key" })
      .sign(privateKey);
    return {
      kind: "google",
      owner,
      challenge: f.challenge,
      token,
      session,
      signature: signAgent(f.challenge, key),
    };
  }
  for (let i = 0; i < 2; i++)
    assert.equal(
      (
        await f.h.run(f.authority, {
          document: f.document,
          proof: await proof(),
        })
      ).ok,
      true,
    );
  for (const overrides of [
    { claims: { iss: "https://evil.test" } },
    { claims: { aud: "other.apps.googleusercontent.com" } },
    { claims: { sub: "another-user" } },
    { claims: { exp: f.now - 1 } },
    { claims: { iat: f.now + 100 } },
    { claims: { nonce: "replayed-login-token" } },
    { claims: { azp: "wrong" } },
    { session: { expiresAt: f.now + 10000 } },
    { session: { network: "other" } },
    { session: { registry: "https://evil.test" } },
  ]) {
    assert.equal(
      (
        await f.h.run(f.authority, {
          document: f.document,
          proof: await proof(overrides),
        })
      ).ok,
      false,
      JSON.stringify(overrides),
    );
  }
  const stolen = await proof();
  stolen.session.publicKey = agentPublicKey(randomBytes());
  assert.equal(
    (await f.h.run(f.authority, { document: f.document, proof: stolen })).ok,
    false,
  );
  const substituted = await proof();
  substituted.signature = signAgent(f.challenge, randomBytes());
  assert.equal(
    (await f.h.run(f.authority, { document: f.document, proof: substituted }))
      .ok,
    false,
  );
});
test("credential replacement is owner-receipted; forged registry owners fail", async () => {
  const { fixture } = await import("./harness.ts");
  const f = await fixture();
  const credentials = {
    v: V,
    domain: DOMAIN,
    kind: "credentials" as const,
    vaultId: f.manifest.vaultId,
    epoch: 1,
    previousHash: null,
    owners: [{ kind: "wallet" as const, address: "0x" + "1".repeat(40) }],
    notBefore: f.now - 1,
    expiresAt: f.now + 3600,
  };
  const signed = {
    document: credentials,
    receipt: makeReceipt(credentials, keyFor(f.authorityCid), f.now),
  };
  f.h.registry.set(
    `${f.authority.registry}/api/registry/credentials/${f.manifest.vaultId}`,
    signed,
  );
  assert.equal(
    (
      await f.h.run(f.authority, {
        document: f.policy,
        proof: await f.ownerProof(f.policy),
      })
    ).ok,
    false,
  );
  // Tampered non-null credentials fail closed, even for the original owner.
  signed.document.owners = [f.authority.owner as any];
  assert.equal(
    (
      await f.h.run(f.authority, {
        document: f.policy,
        proof: await f.ownerProof(f.policy),
      })
    ).ok,
    false,
  );
  const forged = await f.ownerProof(f.policy);
  forged.owner = { kind: "wallet", address: "0x" + "1".repeat(40) };
  assert.equal(
    (await f.h.run(f.authority, { document: f.policy, proof: forged })).ok,
    false,
  );
});

test("Google device approvals survive token expiry, bind possession and stop at 30 days", async () => {
  const { publicKey, privateKey } = await generateKeyPair("RS256");
  const jwk = {
    ...(await exportJWK(publicKey)),
    kid: "device-key",
    alg: "RS256",
    use: "sig",
  };
  const owner: Extract<Owner, { kind: "google" }> = {
    kind: "google",
    subject: "device-owner",
    clientId: "test.apps.googleusercontent.com",
  };
  const f = objects(owner);
  const key = randomBytes();
  const session: GoogleSession = {
    v: V,
    domain: "lit-keychain/google-session/v2",
    network: "test",
    registry: f.authority.registry,
    publicKey: agentPublicKey(key),
    nonce: randomId(),
    issuedAt: f.now,
    expiresAt: f.now + 600,
    scope: "authorize",
  };
  const token = await new SignJWT({
    iss: "https://accounts.google.com",
    aud: owner.clientId,
    sub: owner.subject,
    iat: f.now,
    exp: f.now + 3600,
    nonce: b64u(unhex(digest(session))),
  })
    .setProtectedHeader({ alg: "RS256", kid: "device-key" })
    .sign(privateKey);
  f.h.extraFetch = async () => json({ keys: [jwk] });
  const fresh = {
    kind: "google",
    owner,
    session,
    token,
    challenge: f.challenge,
    signature: signAgent(f.challenge, key),
  };
  const login = await f.h.run(f.authority, {
    document: f.document,
    proof: fresh,
  });
  assert.equal(login.ok, true);
  const approval = login.googleApproval;
  assert.equal(
    approval.payload.session.expiresAt,
    f.now + GOOGLE_APPROVAL_LIFETIME,
  );
  // The same ten-minute proof works with every immutable legacy release.
  for (const file of await readdir(
    new URL("../actions/archive/authority/", import.meta.url),
  )) {
    const code = await readFile(
      new URL("../actions/archive/authority/" + file, import.meta.url),
      "utf8",
    );
    const cid = await actionCid(f.authority, code);
    assert.equal(
      (
        await f.h.runCode(actionSource(f.authority, code), cid, {
          document: f.document,
          proof: fresh,
        })
      ).ok,
      true,
      file,
    );
  }
  f.h.extraFetch = async () => {
    throw new Error("No Google JWKS after login");
  };
  const later = f.now + 29 * 86400;
  f.h.now = later;
  const document = { ...f.document, expiresAt: later + 120 };
  const challenge = {
    ...f.challenge,
    objectHash: digest(document),
    issuedAt: later,
    expiresAt: later + 120,
  };
  const proof = {
    ...fresh,
    token: "",
    approval,
    session: approval.payload.session,
    challenge,
    signature: signAgent(challenge, key),
  };
  const run = (p = proof) => f.h.run(f.authority, { document, proof: p });
  const resumed = await run();
  assert.equal(resumed.ok, true);
  assert.equal(
    resumed.googleApproval,
    undefined,
    "certificate cannot renew itself",
  );
  assert.equal(
    (await run({ ...proof, signature: signAgent(challenge, randomBytes()) }))
      .ok,
    false,
  );
  for (const mutate of [
    (a: any) => a.payload.session.expiresAt++,
    (a: any) => (a.payload.owner.subject = "other"),
    (a: any) => (a.payload.vaultId = randomId()),
    (a: any) => (a.payload.session.registry = "https://other.test"),
    (a: any) => (a.payload.session.network = "other"),
    (a: any) => (a.payload.session.publicKey = agentPublicKey(randomBytes())),
  ]) {
    const tampered = structuredClone(approval);
    mutate(tampered);
    assert.equal(
      (
        await run({
          ...proof,
          approval: tampered,
          session: tampered.payload.session,
        })
      ).ok,
      false,
    );
  }
  const forged = structuredClone(approval);
  forged.signature = signAction(forged.payload, randomBytes());
  assert.equal((await run({ ...proof, approval: forged })).ok, false);
  const cid = await actionCid(f.authority);
  // Even an authentic certificate must obey the protocol lifetime cap.
  const oversized = structuredClone(approval);
  oversized.payload.session.expiresAt++;
  oversized.signature = signAction(oversized.payload, keyFor(cid));
  assert.equal(
    (
      await run({
        ...proof,
        approval: oversized,
        session: oversized.payload.session,
      })
    ).ok,
    false,
  );
  const removed = {
    v: V,
    domain: DOMAIN,
    kind: "credentials",
    vaultId: f.vaultId,
    epoch: 1,
    previousHash: null,
    owners: [{ kind: "wallet", address: "0x" + "11".repeat(20) }],
    notBefore: f.now,
    expiresAt: null,
  };
  f.h.registry.set(
    `${f.authority.registry}/api/registry/credentials/${f.vaultId}`,
    { document: removed, receipt: makeReceipt(removed, keyFor(cid), f.now) },
  );
  assert.equal(
    (await run()).ok,
    false,
    "removed owners cannot use device approval",
  );
  f.h.registry.clear();
  f.h.now = approval.payload.session.expiresAt;
  const expiredDocument = {
    ...document,
    expiresAt: approval.payload.session.expiresAt + 120,
  };
  const expiredChallenge = {
    ...challenge,
    objectHash: digest(expiredDocument),
    issuedAt: f.h.now,
    expiresAt: approval.payload.session.expiresAt + 120,
  };
  assert.equal(
    (
      await f.h.run(f.authority, {
        document: expiredDocument,
        proof: {
          ...proof,
          challenge: expiredChallenge,
          signature: signAgent(expiredChallenge, key),
        },
      })
    ).ok,
    false,
  );
});

test("new authority verifies every pinned predecessor", async () => {
  const { fixture } = await import("./harness.ts");
  const f = await fixture();
  const predecessors = JSON.parse(
    await readFile(
      new URL("../actions/authority-predecessors.json", import.meta.url),
      "utf8",
    ),
  );
  const templates = new Map<string, string>();
  for (const hash of predecessors)
    templates.set(
      hash,
      await readFile(
        new URL(`../actions/archive/authority/${hash}.js`, import.meta.url),
        "utf8",
      ),
    );
  f.h.extraFetch = async (input) => {
    const code = templates.get(String(input).split("/").pop()!);
    return new Response(code ?? "missing", { status: code ? 200 : 404 });
  };
  const url = `${f.authority.registry}/api/registry/credentials/${f.manifest.vaultId}`;
  const document = {
    v: V,
    domain: DOMAIN,
    kind: "credentials" as const,
    vaultId: f.manifest.vaultId,
    epoch: 1,
    previousHash: null,
    owners: [f.authority.owner],
    notBefore: f.now - 1,
    expiresAt: null,
  };
  for (const [hash, code] of templates) {
    const cid = await actionCid(f.authority, code);
    const signed = {
      document: structuredClone(document),
      receipt: makeReceipt(document, keyFor(cid), f.now),
    };
    f.h.registry.set(url, signed);
    assert.equal(
      (
        await f.h.run(f.authority, {
          document: f.policy,
          proof: await f.ownerProof(f.policy),
        })
      ).ok,
      true,
      hash,
    );
    signed.document.owners = [
      { kind: "wallet", address: "0x" + "1".repeat(40) },
    ];
    signed.receipt = makeReceipt(signed.document, keyFor(cid), f.now);
    assert.equal(
      (
        await f.h.run(f.authority, {
          document: f.policy,
          proof: await f.ownerProof(f.policy),
        })
      ).ok,
      false,
      hash,
    );
  }
  f.h.registry.set(url, {
    document,
    receipt: makeReceipt(document, randomBytes(), f.now),
  });
  assert.equal(
    (
      await f.h.run(f.authority, {
        document: f.policy,
        proof: await f.ownerProof(f.policy),
      })
    ).ok,
    false,
  );
});
