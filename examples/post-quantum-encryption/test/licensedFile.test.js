import assert from "node:assert/strict";
import { createHash, randomBytes } from "node:crypto";
import test from "node:test";
import { Interface, Wallet, ZeroAddress, ZeroHash, toQuantity } from "ethers";
import { canonical, generateChallenge, generateExternalSecret, pqEncrypt } from "../client/pqCrypto.js";
import { buildLicensedAction, checkLicenseRpc } from "../licensed-file/build.js";
import { encryptFile, fileIdFor, requestFileKey } from "../licensed-file/client.js";
import { loadActionHarness } from "./actionHarness.js";

const abi = new Interface(["function licenses(bytes32) view returns (address, uint64)"]);
const denied = { ok: false, error: "access_denied" };

async function fixture() {
  const pkp = Wallet.createRandom();
  const actionWallet = Wallet.createRandom();
  const alice = Wallet.createRandom();
  const policy = {
    chainId: 31337,
    rpcUrl: "https://rpc.example/",
    contract: Wallet.createRandom().address,
    pkpId: pkp.address,
  };
  const state = {
    signer: alice.address, revision: 1, chainId: policy.chainId, reads: 0,
    block: { hash: "0x" + "01".repeat(32), number: "0x10", timestamp: toQuantity(Math.floor(Date.now() / 1000)) },
  };
  const calls = [];
  async function fetchImpl(url, init) {
    const { id, method, params } = JSON.parse(init.body);
    calls.push({ url, method, params });
    if (state.offline) throw new Error("private transport detail");
    let result;
    if (method === "eth_chainId") result = toQuantity(state.chainId);
    if (method === "eth_getBlockByNumber") result = state.block;
    if (method === "eth_call") {
      const [fileId] = abi.decodeFunctionData("licenses", params[0].data);
      result = state.invalidResult ?? abi.encodeFunctionResult("licenses",
        fileId === state.id ? [state.signer, state.revision] : [ZeroAddress, 0]);
    }
    return Response.json({ jsonrpc: "2.0", id, result });
  }
  const main = loadActionHarness({
    raw: buildLicensedAction(policy),
    actionWallet,
    pkps: {
      get(id) {
        state.reads++;
        state.onKeyRead?.();
        return id === pkp.address.toLowerCase() ? pkp.privateKey : undefined;
      },
    },
    fetchImpl,
  });
  const externalSecret = generateExternalSecret();
  const challenge = generateChallenge();
  const vault = await main({ op: "keygen", challenge, externalSecret });
  assert.equal(vault.ok, true);
  state.reads = 0;
  const bytes = new Uint8Array(randomBytes(4096));
  const archive = await encryptFile(bytes, vault, {
    expectedPkpId: pkp.address, expectedActionAddress: actionWallet.address, expectedChallenge: challenge,
  }, policy);
  state.id = archive.fileId;
  const issue = (wallet = alice, fileId = state.id, input = archive) =>
    requestFileKey(wallet, fileId, state.revision, input);
  const release = (request, overrides = {}) => main({
    wrappedSeed: vault.wrappedSeed, externalSecret, ciphertext: archive.ciphertext,
    ...request.params, ...overrides,
  });
  const check = () => checkLicenseRpc(policy, fetchImpl);
  return { state, issue, release, bytes, archive, policy, calls, vault, check };
}

test("signer changes and revocation leave the encrypted file and DEK intact", async () => {
  const { state, issue, release, bytes, archive, policy, calls } = await fixture();
  const original = structuredClone(archive);
  const pending = await issue();
  const first = await issue();
  const result = await release(first, { rpcUrl: "https://other.example/", contract: ZeroAddress });
  assert.equal(result.ok, true);
  assert.deepEqual(Object.keys(result).sort(), ["encryptedResponse", "ok"]);
  assert.deepEqual(await first.open(result.encryptedResponse), bytes);
  assert.equal(calls.length, 6);
  assert(calls.every(({ url }) => url === policy.rpcUrl));
  for (const offset of [0, 3]) {
    assert.deepEqual(calls[offset + 1].params, ["finalized", false]);
    assert.equal(calls[offset + 2].params[0].to, policy.contract.toLowerCase());
    assert.deepEqual(calls[offset + 2].params[1], { blockHash: state.block.hash, requireCanonical: true });
  }

  const previous = state.signer;
  const bob = Wallet.createRandom();
  state.signer = bob.address;
  state.revision++;
  assert.deepEqual(await release(pending), denied);
  assert.deepEqual(await release(await issue()), denied);
  assert.equal(state.reads, 1);
  const next = await issue(bob);
  assert.deepEqual(await next.open((await release(next)).encryptedResponse), bytes);

  state.signer = ZeroAddress;
  state.revision++;
  assert.deepEqual(await release(await issue(bob)), denied);
  state.signer = previous;
  state.revision++;
  assert.deepEqual(await release(pending), denied);
  assert.equal((await release(await issue())).ok, true);
  assert.deepEqual(archive, original);
});

test("client and Action hash exactly the same seven fields, including all context", async () => {
  const { issue, release, archive, calls, state } = await fixture();
  const { ciphertext, fileId } = archive;
  const request = await issue();
  const reordered = Object.fromEntries(Object.entries(ciphertext).reverse());
  assert.equal(fileId, "0x" + createHash("sha256").update(canonical(ciphertext)).digest("hex"));
  assert.equal(await fileIdFor(reordered), fileId);
  const { iv, ...missing } = ciphertext;
  for (const invalid of [
    { ...ciphertext, note: "display only" }, missing, { ...missing, note: iv },
    { ...ciphertext, keyId: null }, { ...ciphertext, kemCt: "AQ==" },
    { ...ciphertext, iv: "!".repeat(iv.length) }, Object.assign([], ciphertext),
    { ...ciphertext, context: Object.assign([], ciphertext.context) },
    { ...ciphertext, context: { ...ciphertext.context, contract: ZeroAddress } },
  ]) {
    await assert.rejects(fileIdFor(invalid), /envelope/);
    assert.deepEqual(await release(request, { ciphertext: invalid }), denied);
  }
  assert.equal(calls.length, 0);
  const changed = { ...ciphertext, context: { ...ciphertext.context, note: "part of the ID" } };
  assert.notEqual(await fileIdFor(changed), fileId);
  assert.deepEqual(await release(request, { ciphertext: changed }), denied);
  assert.equal(state.reads, 0);
  assert.equal((await release(request, { ciphertext: reordered })).ok, true);
});

test("only the registered DEK and signed response key are eligible", async () => {
  const { issue, release, state, archive, vault } = await fixture();
  const request = await issue();
  const other = await issue();
  const { ciphertext } = archive;
  const unregistered = await pqEncrypt(vault.publicKey, randomBytes(32), {
    keyId: ciphertext.keyId, context: ciphertext.context,
  });
  const signedOther = await issue(undefined, await fileIdFor(unregistered), {
    file: archive.file, ciphertext: unregistered,
  });
  assert.deepEqual(await release(signedOther, { ciphertext: unregistered }), denied);
  assert.deepEqual(await release(request, { responsePublicKey: other.params.responsePublicKey }), denied);
  assert.deepEqual(await release(request, { auth: null }), denied);
  assert.deepEqual(await release(request, { externalSecret: null }), denied);
  assert.deepEqual(await release(request, { op: "decrypt" }), denied);
  assert.deepEqual(await release(request, { returnMode: "plaintext", allowPlaintext: true }), denied);
  assert.deepEqual(await release(request, { returnMode: "sha256" }), denied);
  assert.equal(state.reads, 0);

  assert.equal((await release(request)).ok, true);
});

test("recovery needs the original split inputs and the licensed Action cannot rewrap", async () => {
  const { issue, release, state, calls, vault, bytes } = await fixture();
  const request = await issue();
  const { wrappedSeed } = vault;
  for (const override of [
    { op: "rewrap" }, { op: "keygen", externalSecret: null },
    { wrappedSeed: null }, { externalSecret: null },
    { wrappedSeed: { ...wrappedSeed, mode: "pkp-only" } },
    { wrappedSeed: { ...wrappedSeed, wrapSource: "unsupported/v1" } },
  ]) assert.deepEqual(await release(request, override), denied);
  assert.equal(calls.length, 0);
  assert.equal(state.reads, 0);
  assert.deepEqual(await release(request, { externalSecret: generateExternalSecret() }), denied);
  const restored = await release(request, { wrappedSeed: structuredClone(wrappedSeed) });
  assert.deepEqual(await request.open(restored.encryptedResponse), bytes);
});

test("advancing the revision with the same signer cancels older approvals", async () => {
  const { issue, release, state } = await fixture();
  const pending = await issue();
  state.revision++;
  assert.deepEqual(await release(pending), denied);
  assert.equal(state.reads, 0);
  assert.equal((await release(await issue())).ok, true);
});

test("check the archive against a trusted ID before signing and again before opening", async () => {
  const { issue, release, archive, bytes, calls } = await fixture();
  let prompts = 0;
  const wallet = { signMessage() { prompts++; } };
  const wrong = structuredClone(archive);
  wrong.file[0] ^= 1;
  await assert.rejects(issue(wallet, archive.fileId, wrong), /does not match/);
  await assert.rejects(issue(wallet, "0x" + "00".repeat(32)), /does not match/);
  assert.equal(prompts, 0);
  assert.equal(calls.length, 0);

  const request = await issue();
  const { encryptedResponse } = await release(request);
  archive.file[0] ^= 1;
  await assert.rejects(request.open(encryptedResponse), /sign a fresh request/);
  archive.file[0] ^= 1;
  await assert.rejects(request.open(encryptedResponse), /already consumed/);
  const fresh = await issue();
  assert.deepEqual(await fresh.open((await release(fresh)).encryptedResponse), bytes);
});

test("only one local open can run, even concurrently, and discarded requests stay closed", async () => {
  const { issue, release, bytes } = await fixture();
  const request = await issue();
  const { encryptedResponse } = await release(request);
  const first = request.open(encryptedResponse);
  await assert.rejects(request.open(encryptedResponse), /already consumed/);
  assert.deepEqual(await first, bytes);
  await assert.rejects(request.open(encryptedResponse), /already consumed/);
  const abandoned = await issue();
  const reply = await release(abandoned);
  abandoned.discard();
  await assert.rejects(abandoned.open(reply.encryptedResponse), /already consumed/);
  const wrongKey = await issue();
  const correct = await release(wrongKey);
  await assert.rejects(wrongKey.open(encryptedResponse), /sign a fresh request/);
  await assert.rejects(wrongKey.open(correct.encryptedResponse), /already consumed/);
});

test("expired authorization is rejected even with a valid signature", async (t) => {
  const { issue, release, state, calls } = await fixture();
  const request = await issue();
  t.mock.method(Date, "now", () => request.params.auth.expiresAt * 1000);
  assert.deepEqual(await release(request), denied);
  assert.equal(calls.length, 0);
  assert.equal(state.reads, 0);
});

test("only a separate, secret-free operator check distinguishes RPC faults from revocation", async () => {
  const { state, issue, release, check, calls, policy } = await fixture();
  const request = await issue();
  const original = structuredClone(state.block);
  for (const [fault, error] of [
    [{ offline: true }, "rpc_unavailable"],
    [{ chainId: 1 }, "wrong_network"],
    [{ block: null }, "invalid_finalized_block"],
    [{ block: { ...original, hash: "bad" } }, "invalid_finalized_block"],
    [{ block: { ...original, timestamp: "0x1" } }, "stale_block"],
    [{ block: { ...original, timestamp: "0xffffffff" } }, "stale_block"],
    [{ invalidResult: "0x" }, "invalid_license_result"],
    [{ invalidResult: ZeroHash + "ff".repeat(32) }, "invalid_license_result"],
  ]) {
    Object.assign(state, { offline: false, chainId: policy.chainId, block: original }, fault);
    assert.deepEqual(await check(), { ok: false, error });
    assert.deepEqual(await release(request, { debug: true }), denied);
  }
  state.invalidResult = null;
  state.signer = ZeroAddress;
  assert.deepEqual(await check(), { ok: true });
  assert.deepEqual(calls.at(-1).params, [
    { to: policy.contract.toLowerCase(), data: abi.encodeFunctionData("licenses", [ZeroHash]) },
    { blockHash: state.block.hash, requireCanonical: true },
  ]);
  assert.deepEqual(await release(request), denied);
  assert.equal(state.reads, 0);
});

test("an RPC fault during decryption discards the encrypted response", async () => {
  const { state, issue, release } = await fixture();
  state.onKeyRead = () => { state.offline = true; };
  assert.deepEqual(await release(await issue()), denied);
  assert.equal(state.reads, 1);
});

test("a regressing finalized head cancels the release", async () => {
  const { state, issue, release } = await fixture();
  state.onKeyRead = () => {
    state.block = { ...state.block, number: "0xf", hash: "0x" + "03".repeat(32) };
  };
  assert.deepEqual(await release(await issue()), denied);
  assert.equal(state.reads, 1);
});

test("a revocation finalized during decryption discards the encrypted response", async () => {
  const { state, issue, release } = await fixture();
  state.onKeyRead = () => {
    state.signer = ZeroAddress;
    state.revision++;
    state.block = { ...state.block, number: "0x11", hash: "0x" + "02".repeat(32) };
  };
  assert.deepEqual(await release(await issue()), denied);
  assert.equal(state.reads, 1);
});
