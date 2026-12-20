import assert from "node:assert/strict";
import { createHash, randomBytes } from "node:crypto";
import test from "node:test";
import { Interface, Signature, Wallet, ZeroAddress, ZeroHash, getBytes, hexlify, toQuantity } from "ethers";
import {
  canonical, generateChallenge, generateEphemeralKeypair, generateExternalSecret, pqDecryptBytes, pqEncrypt,
} from "../client/pqCrypto.js";
import { buildLicensedAction, checkLicenseRpc } from "../licensed-file/build.js";
import { encryptFile, fileIdFor, requestFileKey } from "../licensed-file/client.js";
import { loadActionHarness } from "./actionHarness.js";

const abi = new Interface(["function licenses(bytes32) view returns (address, uint64)"]);
const wallet = () => new Wallet(hexlify(randomBytes(32)));
const hash = (bytes) => createHash("sha256").update(bytes).digest("hex");
const denied = { ok: false, error: "access_denied" };
const noPrompt = { signMessage() { assert.fail("must reject before signing"); } };

async function fixture(keygenOverrides = {}, policyOverrides = {}) {
  const pkp = wallet(), actionWallet = wallet(), alice = wallet();
  const policy = {
    chainId: 31337, rpcUrl: "https://rpc.example/", contract: wallet().address, pkpId: pkp.address,
    maxFinalizedAgeSeconds: 90, ...policyOverrides,
  };
  const calls = [];
  const state = {
    signer: alice.address, revision: 1, chainId: policy.chainId, reads: 0,
    block: { hash: hexlify(randomBytes(32)), number: "0x10", timestamp: toQuantity(Math.floor(Date.now() / 1000)) },
  };
  async function fetchImpl(url, init) {
    const { id, method, params } = JSON.parse(init.body);
    calls.push({ url, method, params, signal: init.signal, redirect: init.redirect });
    if (state.offline) throw new Error("private transport detail");
    let result;
    if (method === "eth_chainId") result = toQuantity(state.chainId);
    if (method === "eth_getBlockByNumber") result = state.block;
    if (method === "eth_call") {
      const [fileId] = abi.decodeFunctionData("licenses", params[0].data);
      const license = fileId === state.id ? [state.signer, state.revision] : [ZeroAddress, 0];
      result = state.invalidResult ?? abi.encodeFunctionResult("licenses", license);
      state.onCall?.();
    }
    return Response.json({ jsonrpc: "2.0", id, result, ...state.rpc });
  }
  function start(key = pkp) {
    return loadActionHarness({
      raw: buildLicensedAction({ ...policy, pkpId: key.address }), fetchImpl,
      actionWallet: key === pkp ? actionWallet : wallet(),
      pkps: { get(id) {
        state.reads++;
        state.onKeyRead?.();
        return id === key.address.toLowerCase() ? key.privateKey : undefined;
      } },
    });
  }
  const main = start();
  const externalSecret = generateExternalSecret();
  const challenge = keygenOverrides.challenge ?? generateChallenge();
  const vault = await main({ op: "keygen", challenge, externalSecret, ...keygenOverrides });
  assert.equal(vault.ok, true);
  state.reads = 0;
  const bytes = new Uint8Array(randomBytes(4096));
  const verification = {
    expectedPkpId: pkp.address, expectedActionAddress: actionWallet.address, expectedChallenge: challenge,
  };
  const archive = await encryptFile(bytes, vault, verification, policy);
  state.id = archive.fileId;
  const issue = (reader = alice) => requestFileKey(reader, archive.fileId, state.revision, archive);
  const release = (request, overrides = {}, run = main) => run({
    ...request.params, wrappedSeed: vault.wrappedSeed, externalSecret, ciphertext: archive.ciphertext, ...overrides,
  });
  const deny = async (...args) => assert.deepEqual(await release(...args), denied);
  async function open(request, ...args) {
    const reply = await release(request, ...args);
    assert.deepEqual(Object.keys(reply).sort(), ["encryptedResponse", "ok"]);
    assert.equal(reply.ok, true);
    assert.deepEqual(await request.open(reply.encryptedResponse), bytes);
  }
  return { state, calls, policy, pkp, alice, actionWallet, vault, externalSecret, verification, archive, bytes,
    issue, release, deny, open, main, start, check: () => checkLicenseRpc(policy, fetchImpl) };
}

test("preflight and build require a reviewed RPC path and an explicit finality budget", async () => {
  const path = "/net/main";
  const route = { rpcUrl: "https://rpc.example" + path, publicRpcPath: path };
  const { policy, calls, check, open, issue } = await fixture({}, route);
  assert.deepEqual(await check(), { ok: true });
  await open(await issue());
  assert(calls.every((call) => call.url === route.rpcUrl));

  const token = "a".repeat(32);
  async function reject(change, reason) {
    const config = { ...policy, ...change };
    const safeError = (e) => reason.test(e.message) && !e.message.includes(token) && !e.input;
    assert.throws(() => buildLicensedAction(config), safeError);
    await assert.rejects(checkLicenseRpc(config, assert.fail), safeError);
  }
  for (const rpcUrl of ["http://rpc.example", "https://a:b@example.org", "https://rpc.example/?key", "https://rpc.example/#"]) {
    await reject({ rpcUrl }, /HTTPS/);
  }
  await reject({ rpcUrl: "invalid " + token }, /Invalid RPC URL/);
  await reject({ rpcUrl: "https://rpc.example/v2/" + token, publicRpcPath: undefined }, /publicRpcPath/);
  await reject({ rpcUrl: route.rpcUrl + "/" + token }, /publicRpcPath/);
  await reject({ publicRpcPath: undefined }, /publicRpcPath/);
  for (const maxFinalizedAgeSeconds of [undefined, null, 0, -1, 1.5, "90", Infinity, 2 ** 53]) {
    await reject({ maxFinalizedAgeSeconds }, /maxFinalizedAgeSeconds/);
  }
});

test("only a fresh binding and a valid pinned policy can publish a file", async () => {
  const { bytes, vault, verification, policy, main, state, externalSecret } = await fixture();
  for (const change of [{ chainId: 0 }, { chainId: 1.5 }, { contract: ZeroAddress }, { pkpId: ZeroAddress }]) {
    assert.throws(() => buildLicensedAction({ ...policy, ...change }));
    await assert.rejects(encryptFile(bytes, vault, verification, { ...policy, ...change }));
  }
  for (const change of [{ expectedChallenge: null }, { expectedChallenge: generateChallenge() }, { expectedPkpId: wallet().address }]) {
    await assert.rejects(encryptFile(bytes, vault, { ...verification, ...change }, policy), /challenge|pkpId mismatch/);
  }
  for (const change of [{ challenge: null }, { challenge: "bad" }, { externalSecret: null }, { externalSecret: ZeroHash }]) {
    assert.deepEqual(await main({ op: "keygen", challenge: generateChallenge(), externalSecret, ...change }), denied);
  }
  assert.equal(state.reads, 0);
});

test("keygen signs the pinned registry and publication rejects a different chain or contract", async () => {
  const other = { chainId: 1, contract: wallet().address.toLowerCase() };
  const { vault, policy, verification, bytes, actionWallet } = await fixture(other);
  const { payload } = vault.keyBinding;
  assert.equal(payload.chainId, policy.chainId);
  assert.equal(payload.contract, policy.contract.toLowerCase());
  for (const change of [{ chainId: other.chainId }, { contract: other.contract }]) {
    const wrongPolicy = { ...policy, ...change };
    await assert.rejects(encryptFile(bytes, vault, verification, wrongPolicy), /registry mismatch/);
    const tampered = { ...vault.keyBinding, payload: { ...payload, ...change } };
    await assert.rejects(encryptFile(bytes, tampered, verification, wrongPolicy), /signer mismatch/);
  }
  // A valid signature over the original, unscoped payload cannot authorize new publication.
  const { chainId, contract, ...legacy } = payload;
  const unscoped = { payload: legacy, signature: await actionWallet.signMessage(canonical(legacy)) };
  await assert.rejects(encryptFile(bytes, unscoped, verification, policy), /registry mismatch/);
});

test("an in-flight publication keeps the verified key across a bundle refresh", async () => {
  const { vault, verification, main, externalSecret, policy, bytes, state, alice, open } = await fixture();
  const fresh = await main({ op: "keygen", externalSecret, challenge: generateChallenge() });
  const input = structuredClone(vault);
  const pending = encryptFile(bytes, input, verification, policy);
  Object.assign(input.keyBinding.payload, fresh.keyBinding.payload);
  const archive = await pending;
  assert.equal(archive.ciphertext.keyId, vault.keyId);
  state.id = archive.fileId;
  await open(await requestFileKey(alice, state.id, 1, archive), { ciphertext: archive.ciphertext });
});

test("check a supplied wrapped seed without requiring private material to publish", async () => {
  const { vault, verification, main, externalSecret, policy, bytes } = await fixture();
  const other = await main({ op: "keygen", externalSecret, challenge: generateChallenge() });
  const { wrappedSeed, ...publicBundle } = vault;
  for (const record of [
    other.wrappedSeed, { ...wrappedSeed, pkpId: wallet().address }, { ...wrappedSeed, mode: "pkp-only" },
    { ...wrappedSeed, wrapSource: "other" }, { ...wrappedSeed, ct: "" },
  ]) {
    await assert.rejects(encryptFile(bytes, { ...vault, wrappedSeed: record }, verification, policy), /wrappedSeed/);
  }
  for (const input of [publicBundle, vault.keyBinding]) {
    assert.equal((await encryptFile(bytes, input, verification, policy)).ciphertext.keyId, vault.keyId);
  }
});

test("equivalent 32-byte hex challenges match and malformed challenges fail", async () => {
  for (const challenge of [hexlify(randomBytes(32)), generateChallenge().toUpperCase()]) {
    const { vault, verification, policy, bytes } = await fixture({ challenge });
    assert.equal(vault.keyBinding.payload.challenge, challenge.replace(/^0x/, "").toLowerCase());
    await assert.rejects(encryptFile(bytes, vault, { ...verification, expectedChallenge: "0x01" }, policy), /challenge/i);
  }
});

test("file IDs survive JSON transport and reject sparse context arrays on both sides", async () => {
  const { archive, issue, deny, calls } = await fixture();
  const withTags = (tags) => ({ ...archive.ciphertext, context: { ...archive.ciphertext.context, tags } });
  const dense = withTags([[], [1, null, "a"]]);
  assert.equal(await fileIdFor(dense), await fileIdFor(JSON.parse(JSON.stringify(dense))));
  const sparse = withTags([new Array(1)]);
  await assert.rejects(fileIdFor(sparse), /canonical JSON/);
  await deny(await issue(), { ciphertext: sparse });
  assert.equal(calls.length, 0);
});

test("exactly seven fields, complete context, and distinct v1 and v2 bindings", async () => {
  const { archive, issue, deny, open, pkp, calls, state } = await fixture();
  const { ciphertext, fileId } = archive;
  const { context, iv, ...rest } = ciphertext;
  const legacy = { domain: "lit-pq/licensed-file/v1" };
  assert.equal(context.domain, "lit-pq/licensed-file/v2");
  assert.equal("pkpId" in context, false);
  const request = await issue();
  const invalidContexts = [
    { domain: undefined }, { domain: "unknown" }, legacy, { ...legacy, pkpId: ZeroAddress },
    { pkpId: pkp.address.toLowerCase() }, { pkpId: null }, { contract: ZeroAddress }, { chainId: -1 },
  ];
  for (const bad of [
    { ...ciphertext, note: "extra" }, { ...rest, context }, { ...rest, context, note: iv },
    { ...ciphertext, keyId: null }, { ...ciphertext, kemCt: "AQ==" }, { ...ciphertext, iv: "!".repeat(iv.length) },
    Object.assign([], ciphertext), { ...ciphertext, context: Object.assign([], context) },
    ...invalidContexts.map((change) => ({ ...ciphertext, context: { ...context, ...change } })),
  ]) {
    await assert.rejects(fileIdFor(bad), /envelope/);
    await assert.rejects(requestFileKey(noPrompt, fileId, 1, { ...archive, ciphertext: bad }), /envelope/);
    await deny(request, { ciphertext: bad });
  }
  assert.equal(calls.length, 0);
  const changed = { ...ciphertext, context: { ...context, note: "part of the ID" } };
  assert.notEqual(await fileIdFor(changed), fileId);
  await deny(request, { ciphertext: changed });
  assert.equal(state.reads, 0);
  const reordered = Object.fromEntries(Object.entries(ciphertext).reverse());
  assert.equal(fileId, "0x" + hash(canonical(ciphertext)));
  assert.equal(await fileIdFor(reordered), fileId);
  await open(request, { ciphertext: reordered });
});

test("a v1 file keeps its original digest and requires its original PKP", async () => {
  const { state, alice, deny, open, bytes, archive, vault, pkp, calls } = await fixture();
  // Reproduce a legacy archive without adding a legacy write mode.
  const dek = randomBytes(32), iv = randomBytes(12);
  const key = await crypto.subtle.importKey("raw", dek, "AES-GCM", false, ["encrypt"]);
  const encrypted = await crypto.subtle.encrypt({ name: "AES-GCM", iv }, key, bytes);
  const file = Buffer.concat([iv, new Uint8Array(encrypted)]);
  const context = {
    ...archive.ciphertext.context, domain: "lit-pq/licensed-file/v1", fileHash: hash(file), pkpId: pkp.address.toLowerCase(),
  };
  const ciphertext = await pqEncrypt(vault.publicKey, dek, { keyId: vault.keyId, context });
  state.id = "0x" + hash(canonical(ciphertext));
  const request = await requestFileKey(alice, state.id, 1, { file, ciphertext });
  await deny(request, { ciphertext: { ...ciphertext, context: { ...context, pkpId: wallet().address.toLowerCase() } } });
  assert.equal(calls.length, 0);
  await open(request, { ciphertext });
});

test("a PKP rewrap preserves v2 reads without authorizing new publication", async () => {
  const { pkp, vault, state, archive, issue, start, deny, open, externalSecret, bytes, policy } = await fixture();
  const original = structuredClone(archive);
  const pending = await issue();
  const next = wallet(), newExternalSecret = generateExternalSecret();
  // Only the isolated migration helper has both wallets.
  const pkps = new Map([pkp, next].map((key) => [key.address.toLowerCase(), key.privateKey]));
  const actionWallet = wallet(), challenge = generateChallenge();
  const migrate = loadActionHarness({ pkps, actionWallet });
  const moved = await migrate({
    op: "rewrap", pkpId: pkp.address, newPkpId: next.address, wrappedSeed: vault.wrappedSeed,
    externalSecret, newExternalSecret, challenge,
  });
  assert.equal(moved.ok, true);
  assert.equal(moved.keyId, vault.keyId);
  assert.equal(moved.publicKey, vault.publicKey);
  assert.equal(moved.wrappedSeed.pkpId, next.address.toLowerCase());
  await assert.rejects(encryptFile(bytes, moved, {
    expectedActionAddress: actionWallet.address, expectedPkpId: next.address, expectedChallenge: challenge,
  }, { ...policy, pkpId: next.address }), /Signed registry mismatch/);
  const successor = start(next);
  await deny(pending, {}, successor);
  await deny(pending, { wrappedSeed: moved.wrappedSeed }, successor);
  await open(pending, { wrappedSeed: moved.wrappedSeed, externalSecret: newExternalSecret }, successor);
  assert.deepEqual(archive, original);
  assert.equal(await fileIdFor(archive.ciphertext), state.id);
  assert.equal(state.revision, 1);
});

test("rotating just the factor requires a refreshed backup and still respects revocation", async (t) => {
  const { pkp, vault, state, issue, deny, open, start, externalSecret } = await fixture();
  const recovery = generateEphemeralKeypair();
  const old = getBytes(externalSecret), next = randomBytes(32);
  t.after(() => {
    for (const key of [old, next, recovery.secretKey]) key.fill(0);
  });
  const backup = (factor) => pqEncrypt(recovery.publicKeyB64, factor, { keyId: vault.keyId });
  const original = await backup(old);
  const pending = await issue();
  // Only this isolated test helper can rewrap. The licensed Action still has two operations.
  const pkps = new Map([[pkp.address.toLowerCase(), pkp.privateKey]]);
  const migrate = loadActionHarness({ pkps, actionWallet: wallet() });
  const rotated = await migrate({
    op: "rewrap", pkpId: pkp.address, wrappedSeed: vault.wrappedSeed, externalSecret, newExternalSecret: hexlify(next),
  });
  assert.equal(rotated.ok, true);
  assert.equal(rotated.keyId, vault.keyId);
  const refreshed = await backup(next);
  next.fill(0);
  const restarted = start();
  async function restore(record, wrappedSeed) {
    const factor = await pqDecryptBytes(recovery.secretKey, record);
    try {
      return { wrappedSeed, externalSecret: hexlify(factor) };
    } finally {
      factor.fill(0);
    }
  }
  const previous = await restore(original, vault.wrappedSeed);
  const restored = await restore(refreshed, rotated.wrappedSeed);
  await deny(pending, { ...previous, wrappedSeed: rotated.wrappedSeed }, restarted);
  await deny(pending, { ...restored, wrappedSeed: vault.wrappedSeed }, restarted);
  // Retained matching inputs remain usable until the license changes.
  await open(await issue(), previous, restarted);
  await open(pending, restored, restarted);
  state.signer = ZeroAddress;
  state.revision++;
  await deny(await issue(), previous, restarted);
  await deny(await issue(), restored, restarted);
});

test("a fresh vault after suspected exposure needs its own factor and file registration", async () => {
  const { main, policy, verification, bytes, vault, state, alice, deny, open } = await fixture();
  const challenge = generateChallenge(), externalSecret = generateExternalSecret();
  const fresh = await main({ op: "keygen", challenge, externalSecret });
  assert.notEqual(fresh.publicKey, vault.publicKey);
  assert.notEqual(fresh.keyId, vault.keyId);
  const archive = await encryptFile(bytes, fresh, { ...verification, expectedChallenge: challenge }, policy);
  const sign = () => requestFileKey(alice, archive.fileId, 1, archive);
  async function refuse(record) {
    const request = await sign();
    await deny(request, record);
    request.discard();
  }
  const inputs = { ciphertext: archive.ciphertext, wrappedSeed: fresh.wrappedSeed, externalSecret };
  await refuse(inputs); // Only the previous file is registered.
  state.id = archive.fileId;
  await refuse({ ciphertext: archive.ciphertext }); // Old pair.
  await refuse({ ciphertext: archive.ciphertext, wrappedSeed: fresh.wrappedSeed }); // Old factor.
  await open(await sign(), inputs);
});

test("fileId is a routing hint and the Action always verifies the selected envelope", async () => {
  const { issue, deny, open, archive, calls } = await fixture();
  const request = await issue();
  assert.equal(request.params.fileId, archive.fileId);
  await deny(request, { fileId: ZeroHash });
  assert.equal(calls.length, 0);
  // Older readers send a signed request without a separate lookup field.
  delete request.params.fileId;
  await open(request);
});

test("reject malformed signatures before RPC and verify compact wallet signatures", async () => {
  const { calls, issue, deny, open } = await fixture();
  const request = await issue();
  const { auth } = request.params;
  for (const signature of ["bad", auth.signature.slice(0, -1), "0x" + "gg".repeat(65)]) {
    await deny(request, { auth: { ...auth, signature } });
  }
  assert.equal(calls.length, 0);
  const signature = Signature.from(auth.signature).compactSerialized;
  await open(request, { auth: { ...auth, signature } });
});

test("both reads use the pinned RPC, registry and canonical finalized hash", async () => {
  const { state, issue, open, calls, policy } = await fixture();
  await open(await issue(), { rpcUrl: "https://other.example/", contract: ZeroAddress, pkpId: ZeroAddress });
  assert.equal(calls.length, 6);
  assert(calls.every(({ url, redirect }) => url === policy.rpcUrl && redirect === "error"));
  for (const offset of [0, 3]) {
    const [network, head, call] = calls.slice(offset);
    assert.equal(network.method, "eth_chainId");
    assert.deepEqual(head.params, ["finalized", false]);
    assert.equal(call.signal, network.signal);
    assert.deepEqual(call.params, [
      { to: policy.contract.toLowerCase(), data: abi.encodeFunctionData("licenses", [state.id]) },
      { blockHash: state.block.hash, requireCanonical: true },
    ]);
  }
});

test("both reads and preflight enforce the pinned age, including time spent on eth_call", async (t) => {
  const now = Math.floor(Date.now() / 1000);
  let clock = now;
  t.mock.method(Date, "now", () => clock * 1000);
  for (const limit of [90, 1800]) {
    clock = now;
    const { state, issue, open, deny, check } = await fixture({}, { maxFinalizedAgeSeconds: limit });
    state.block.timestamp = toQuantity(now - limit);
    assert.deepEqual(await check(), { ok: true });
    await open(await issue());
    const request = await issue();
    clock++;
    assert.deepEqual(await check(), { ok: false, error: "stale_block" });
    await deny(request, { maxFinalizedAgeSeconds: limit + 1 });
    clock = now;
    state.onCall = () => clock++;
    await deny(request);
    assert.equal(state.reads, 1); // Only the initial successful release read the PKP.
    clock = now;
    state.onCall = undefined;
    state.onKeyRead = () => { state.onCall = () => clock++; };
    await deny(request);
    assert.equal(state.reads, 2);
  }
});

test("a reader signing the latest revision must wait for finality even with the same signer", async () => {
  const { state, alice, archive, deny, open } = await fixture();
  const latest = 2;
  const sign = (revision) => requestFileKey(alice, archive.fileId, revision, archive);
  const early = await sign(latest);
  await deny(early); // The Action still sees finalized revision 1.
  assert.equal(state.reads, 0);
  early.discard();
  state.revision = latest;
  await open(await sign(state.revision));
});

test("replacement, revocation and reinstatement invalidate old approvals without changing the archive", async () => {
  const { state, issue, deny, open, alice, archive } = await fixture();
  const original = structuredClone(archive);
  const pending = await issue(), bob = wallet();
  for (const signer of [alice.address, bob.address, ZeroAddress, alice.address]) {
    state.signer = signer;
    state.revision++;
    await deny(pending);
    if (signer === bob.address) {
      await deny(await issue());
      await open(await issue(bob));
    } else if (signer === ZeroAddress) await deny(await issue(bob));
    else await open(await issue());
  }
  assert.equal(state.reads, 3);
  assert.deepEqual(archive, original);
});

test("restarting the Action still requires the split inputs, a registered envelope and the signed key", async () => {
  const { issue, state, vault, archive, alice, deny, open, calls, start } = await fixture();
  const { wrappedSeed } = vault;
  const { ciphertext, file } = archive;
  const request = await issue();
  for (const change of [
    { op: "rewrap" }, { op: "decrypt" }, { returnMode: "plaintext", allowPlaintext: true }, { returnMode: "sha256" },
    { auth: null }, { externalSecret: null }, { externalSecret: ZeroHash }, { externalSecret: "bad" },
    { wrappedSeed: null }, { responsePublicKey: "bad" },
    ...[{ mode: "pkp-only" }, { wrapSource: "unknown" }, { pkpId: ZeroAddress }, { keyId: "00".repeat(16) }, { ct: "" }]
      .map((fields) => ({ wrappedSeed: { ...wrappedSeed, ...fields } })),
    ...[{ chainId: 1 }, { contract: wallet().address.toLowerCase() }]
      .map((fields) => ({ ciphertext: { ...ciphertext, context: { ...ciphertext.context, ...fields } } })),
  ]) await deny(request, change);
  assert.equal(calls.length, 0);
  const { keyId, context } = ciphertext;
  const other = await pqEncrypt(vault.publicKey, randomBytes(32), { keyId, context });
  const signed = await requestFileKey(alice, await fileIdFor(other), 1, { file, ciphertext: other });
  await deny(signed, { ciphertext: other });
  await deny(request, { responsePublicKey: signed.params.responsePublicKey });
  assert.equal(state.reads, 0);
  const restarted = start();
  await deny(request, { externalSecret: generateExternalSecret() }, restarted);
  await open(request, { wrappedSeed: structuredClone(wrappedSeed) }, restarted);
});

test("validate the file, ID and uint64 revision before prompting and check the file again before opening", async () => {
  const { archive, release, issue, open, state } = await fixture();
  const { fileId } = archive;
  for (const bad of [0, -1, 1.5, Number.MAX_SAFE_INTEGER + 1, 2n ** 64n, null, "invalid"]) {
    await assert.rejects(requestFileKey(noPrompt, fileId, bad, archive), /revision/);
  }
  await assert.rejects(requestFileKey(noPrompt, ZeroHash, 1, archive), /does not match/);
  const request = await issue();
  const { encryptedResponse } = await release(request);
  archive.file[0] ^= 1;
  await assert.rejects(requestFileKey(noPrompt, fileId, 1, archive), /does not match/);
  await assert.rejects(request.open(encryptedResponse), /sign a fresh request/);
  archive.file[0] ^= 1;
  await assert.rejects(request.open(encryptedResponse), /already consumed/);
  state.revision = 2n ** 64n - 1n;
  await open(await issue());
});

test("one local open attempt per response key, including concurrent, abandoned and failed requests", async () => {
  const { issue, release, bytes } = await fixture();
  const request = await issue();
  const { encryptedResponse } = await release(request);
  const first = request.open(encryptedResponse);
  await assert.rejects(request.open(encryptedResponse), /already consumed/);
  assert.deepEqual(await first, bytes);
  await assert.rejects(request.open(encryptedResponse), /already consumed/);
  const abandoned = await issue();
  abandoned.discard();
  await assert.rejects(abandoned.open(encryptedResponse), /already consumed/);
  const wrong = await issue();
  const correct = await release(wrong);
  await assert.rejects(wrong.open(encryptedResponse), /sign a fresh request/);
  await assert.rejects(wrong.open(correct.encryptedResponse), /already consumed/);
});

test("expiry while signing, reading or decrypting fails closed", async (t) => {
  const { issue, state, calls, deny } = await fixture();
  const request = await issue();
  const expired = request.params.auth.expiresAt * 1000;
  const now = expired - 60_000;
  let clock = now;
  t.mock.method(Date, "now", () => clock);
  const expire = () => { clock = expired; };
  await assert.rejects(issue({ signMessage: expire }), /expired while signing/);
  await deny(request);
  assert.equal(calls.length, 0);
  clock = now;
  state.onCall = expire;
  await deny(request);
  assert.equal(state.reads, 0);
  clock = now;
  state.onCall = undefined;
  state.onKeyRead = expire;
  await deny(request);
  assert.equal(state.reads, 1);
  clock = now;
  state.onKeyRead = () => { state.onCall = expire; };
  await deny(request);
  assert.equal(state.reads, 2);
});

test("only a secret-free preflight distinguishes malformed or unavailable RPC from revocation", async () => {
  const { state, issue, deny, check, calls } = await fixture();
  const request = await issue();
  const { block } = state;
  const initial = { chainId: state.chainId, block, offline: false, invalidResult: null, rpc: undefined };
  for (const [error, faults] of [
    ["rpc_unavailable", [{ offline: true }, { rpc: { id: 2 } }, { rpc: { error: null } }]],
    ["wrong_network", [{ chainId: 1 }]],
    ["invalid_finalized_block", [{ block: null }, { block: { ...block, hash: "bad" } }, { block: { ...block, number: "0x00" } }]],
    ["stale_block", [{ block: { ...block, timestamp: "0x1" } }, { block: { ...block, timestamp: "0xffffffff" } }]],
    ["invalid_license_result", ["0x", ZeroHash + "ff".repeat(32), abi.encodeFunctionResult("licenses", [state.signer, 0])]
      .map((invalidResult) => ({ invalidResult }))],
  ]) {
    for (const fault of faults) {
      Object.assign(state, initial, fault);
      assert.deepEqual(await check(), { ok: false, error });
      await deny(request, { debug: true });
      assert.equal(state.reads, 0, `Unexpected PKP read during ${error}`);
      if (error !== "invalid_license_result") assert.notEqual(calls.at(-1).method, "eth_call");
    }
  }
  Object.assign(state, initial, { signer: ZeroAddress });
  assert.deepEqual(await check(), { ok: true });
  assert.equal(calls.at(-1).params[0].data, abi.encodeFunctionData("licenses", [ZeroHash]));
  await deny(request);
  assert.equal(state.reads, 0);
});

test("the second read must preserve the license and agree with the finalized history", async () => {
  const { state, issue, deny, open } = await fixture();
  const { block, signer } = state;
  const next = { ...block, number: "0x11", hash: hexlify(randomBytes(32)) };
  const request = await issue();
  for (const change of [
    { offline: true }, { signer: ZeroAddress, revision: 2, block: next }, { signer: wallet().address }, { revision: 2 },
    { block: { ...next, number: "0xf" } }, { block: { ...next, number: block.number } }, { block: { ...block, number: "0x11" } },
  ]) {
    const reads = state.reads;
    state.onKeyRead = () => Object.assign(state, change);
    await deny(request);
    assert.equal(state.reads, reads + 1);
    Object.assign(state, { offline: false, signer, revision: 1, block });
  }
  state.onKeyRead = () => { state.block = next; };
  await open(request);
});
