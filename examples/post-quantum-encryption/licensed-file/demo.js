// Disposable Anvil chain and local test wallets. No secrets leave this process.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import { createInterface } from "node:readline";
import { ContractFactory, JsonRpcProvider, Wallet, ZeroAddress, hexlify } from "ethers";
import { generateChallenge, generateEphemeralKeypair, pqDecryptBytes, pqEncrypt } from "../client/pqCrypto.js";
import { loadActionHarness } from "../test/actionHarness.js";
import { buildLicensedAction, checkLicenseRpc } from "./build.js";
import { encryptFile, requestFileKey } from "./client.js";

const artifact = JSON.parse(readFileSync(new URL("../data/forge/FileLicense.sol/FileLicense.json", import.meta.url)));
const anvil = spawn("anvil", ["--host", "127.0.0.1", "--port", "0", "--slots-in-an-epoch", "1"], {
  stdio: ["ignore", "pipe", "inherit"], windowsHide: true, timeout: 60_000,
});

let provider, factor, recovery;
try {
  const rpcUrl = await new Promise((resolve, reject) => {
    anvil.once("error", reject);
    anvil.once("exit", () => reject(new Error("Anvil exited before startup")));
    createInterface({ input: anvil.stdout }).on("line", (line) => {
      const match = line.match(/Listening on (127\.0\.0\.1:\d+)/);
      if (match) resolve("http://" + match[1]);
    });
  });
  provider = new JsonRpcProvider(rpcUrl, undefined, { cacheTimeout: -1, pollingInterval: 100 });
  const finalize = () => provider.send("anvil_mine", ["0x2"]);
  const publisher = await provider.getSigner(1);
  const factory = new ContractFactory(artifact.abi, artifact.bytecode.object, await provider.getSigner());
  const registry = (await factory.deploy(publisher.address)).connect(publisher);
  await registry.waitForDeployment();
  await finalize();
  assert.equal(await registry.publisher(), publisher.address);

  const pkp = Wallet.createRandom();
  const actionWallet = Wallet.createRandom();
  const policy = {
    rpcUrl, chainId: 31337, contract: await registry.getAddress(), pkpId: pkp.address,
    maxFinalizedAgeSeconds: 20 * 60, // Demo only. Choose a limit per deployment.
  };
  assert.deepEqual(await checkLicenseRpc(policy), { ok: true });
  const main = loadActionHarness({
    raw: buildLicensedAction(policy), actionWallet,
    pkps: new Map([[pkp.address.toLowerCase(), pkp.privateKey]]),
  });

  factor = randomBytes(32);
  const challenge = generateChallenge();
  const vault = await main({ op: "keygen", externalSecret: hexlify(factor), challenge });
  assert.equal(vault.ok, true);
  // Simulate a separate backup holder. Only the factor is backed up here.
  recovery = generateEphemeralKeypair();
  const backup = await pqEncrypt(recovery.publicKeyB64, factor, { keyId: vault.keyId });
  const data = new TextEncoder().encode("The same archive after a signer change.");
  const archive = await encryptFile(data, vault, {
    expectedActionAddress: actionWallet.address, expectedPkpId: pkp.address, expectedChallenge: challenge,
  }, policy);
  const { fileId } = archive;
  const records = new Map([[fileId, { ciphertext: archive.ciphertext, wrappedSeed: vault.wrappedSeed }]]);

  async function assign(address) {
    const receipt = await (await registry.setSigner(fileId, address)).wait();
    await finalize();
    // Wait for the intended assignment before starting the reader's 60-second clock.
    const { signer, revision } = await registry.licenses(fileId, { blockTag: "finalized" });
    assert.equal(signer, address);
    const assignment = receipt.logs.find((log) => log.eventName === "SignerChanged");
    assert.equal(revision, assignment.args.revision);
    return revision;
  }
  const issue = (reader, revision) => requestFileKey(reader, fileId, revision, archive);
  async function read(request) {
    try {
      const record = records.get(request.params.fileId);
      if (!record) return null;
      const reply = await main({
        ...request.params, ...record, externalSecret: factor && hexlify(factor),
      });
      if (reply.ok) return await request.open(reply.encryptedResponse);
      assert.deepEqual(reply, { ok: false, error: "access_denied" });
      return null;
    } finally {
      request.discard();
    }
  }

  const alice = Wallet.createRandom();
  const bob = Wallet.createRandom();
  const first = await assign(alice.address);
  assert.deepEqual(await read(await issue(alice, first)), data);
  console.log("1. The licensed reader opened the file.");
  const pending = await issue(alice, first);
  const second = await assign(bob.address);
  assert.equal(await read(pending), null);
  assert.equal(await read(await issue(alice, second)), null);
  console.log("2. Both pending and new requests from the previous signer were denied.");

  factor.fill(0);
  factor = undefined;
  assert.equal(await read(await issue(bob, second)), null);
  console.log("3. The replacement signer had a valid license but no release was possible without the factor.");
  factor = await pqDecryptBytes(recovery.secretKey, backup);
  assert.deepEqual(await read(await issue(bob, second)), data);
  console.log("4. Restoring the factor let the replacement signer open the original file.");
  const revoked = await assign(ZeroAddress);
  assert.equal(await read(await issue(bob, revoked)), null);
  console.log("5. Revocation stopped further releases even with the restored factor.");
} finally {
  factor?.fill(0);
  recovery?.secretKey.fill(0);
  provider?.destroy();
  anvil.kill();
}
