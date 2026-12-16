// Run with npm run demo:license. Only the disposable Anvil chain is used.
// The local Action harness substitutes test wallets for Chipotle's key APIs.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { createInterface } from "node:readline";
import { ContractFactory, JsonRpcProvider, Wallet, ZeroAddress } from "ethers";
import { generateChallenge, generateExternalSecret } from "../client/pqCrypto.js";
import { loadActionHarness } from "../test/actionHarness.js";
import { buildLicensedAction, checkLicenseRpc } from "./build.js";
import { encryptFile, requestFileKey } from "./client.js";

const artifactUrl = new URL("../data/forge/FileLicense.sol/FileLicense.json", import.meta.url);
const artifact = JSON.parse(readFileSync(artifactUrl, "utf8"));
const anvil = spawn("anvil", ["--host", "127.0.0.1", "--port", "0", "--slots-in-an-epoch", "1"], {
  stdio: ["ignore", "pipe", "inherit"],
  windowsHide: true,
});

async function demo(rpcUrl) {
  const provider = new JsonRpcProvider(rpcUrl, undefined, { cacheTimeout: -1, pollingInterval: 100 });
  try {
    const deployer = await provider.getSigner();
    const publisher = await provider.getSigner(1);
    const factory = new ContractFactory(artifact.abi, artifact.bytecode.object, deployer);
    const deployed = await factory.deploy(await publisher.getAddress());
    await deployed.waitForDeployment();
    const registry = deployed.connect(publisher);
    assert.equal(await registry.publisher(), await publisher.getAddress());

    const pkp = Wallet.createRandom();
    const actionWallet = Wallet.createRandom();
    const policy = {
      rpcUrl, chainId: 31337, contract: await registry.getAddress(), pkpId: pkp.address,
    };
    await provider.send("anvil_mine", ["0x2"]); // Finalize the registry deployment.
    const health = await checkLicenseRpc(policy);
    if (!health.ok) throw new Error(`License setup failed: ${health.error}`);
    const main = loadActionHarness({
      raw: buildLicensedAction(policy),
      pkps: new Map([[pkp.address.toLowerCase(), pkp.privateKey]]),
      actionWallet,
    });
    const externalSecret = generateExternalSecret();
    const challenge = generateChallenge();
    const vault = await main({ op: "keygen", externalSecret, challenge });
    const data = new TextEncoder().encode("The same archive after a signer change.");
    const archive = await encryptFile(data, vault, {
      expectedActionAddress: actionWallet.address,
      expectedPkpId: pkp.address,
      expectedChallenge: challenge,
    }, policy);

    const { fileId, ciphertext } = archive;
    const issue = (signer, revision) => requestFileKey(signer, fileId, revision, archive);
    const release = (request) => main({
      ...request.params, ciphertext, wrappedSeed: vault.wrappedSeed, externalSecret,
    });
    async function assign(address) {
      await (await registry.setSigner(fileId, address)).wait();
      // Advance the disposable chain so the update reaches its finalized head.
      await provider.send("anvil_mine", ["0x2"]);
      return (await registry.licenses(fileId, { blockTag: "finalized" })).revision;
    }
    async function read(signer, revision) {
      const request = await issue(signer, revision);
      try {
        const result = await release(request);
        assert.equal(result.ok, true);
        assert.deepEqual(await request.open(result.encryptedResponse), data);
      } finally {
        request.discard();
      }
    }
    async function expectDenied(request) {
      try {
        assert.equal((await release(request)).error, "access_denied");
      } finally {
        request.discard();
      }
    }

    const alice = Wallet.createRandom();
    const replacement = Wallet.createRandom();
    // Even the deployer cannot assign a signer on the publisher's behalf.
    await assert.rejects(
      registry.connect(deployer).setSigner.staticCall(fileId, await deployer.getAddress()),
      /publisher only/
    );
    const first = await assign(alice.address);
    await read(alice, first);
    console.log("1. The licensed signer opened the file.");
    const pending = await issue(alice, first);

    const second = await assign(replacement.address);
    await expectDenied(pending);
    await expectDenied(await issue(alice, second));
    console.log("2. Both the pending request and a new request from the retired signer were denied.");
    await read(replacement, second);
    console.log("3. The replacement signer opened the same file with the original encrypted DEK.");

    const revoked = await assign(ZeroAddress);
    await expectDenied(await issue(replacement, revoked));
    console.log("4. Revocation stopped further key releases.");
  } finally {
    provider.destroy();
  }
}

try {
  const rpcUrl = await new Promise((resolve, reject) => {
    const lines = createInterface({ input: anvil.stdout });
    const timeout = setTimeout(() => reject(new Error("Anvil startup timed out")), 15_000);
    timeout.unref();
    anvil.once("error", reject);
    anvil.once("exit", () => reject(new Error("Anvil exited before startup")));
    lines.on("line", (line) => {
      const match = line.match(/Listening on 127\.0\.0\.1:(\d+)/);
      if (match) {
        clearTimeout(timeout);
        resolve(`http://127.0.0.1:${match[1]}`);
      }
    });
  });
  await demo(rpcUrl);
} finally {
  anvil.kill();
}
