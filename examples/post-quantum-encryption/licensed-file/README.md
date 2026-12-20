# Open the same encrypted file after a signer change

From `examples/post-quantum-encryption/`, use Node.js 24+ and [Foundry](https://getfoundry.sh/).

```sh
npm ci
npm test                # Offline JavaScript tests, no Foundry required
npm run test:license    # Solidity tests, including factory deployment
npm run demo:license    # Disposable Anvil chain and local Action harness
```

[The demo](demo.js) uses test wallets in place of Lit's key APIs. Forge may download
Solidity 0.8.30 on first use. No Lit account, API key or funded wallet is needed.

1. Alice opens the file. The publisher replaces Alice with Bob. Both a pending
   request and a new one from Alice fail.
2. The custodian goes offline. Bob has a valid license but cannot get the file key.
3. Restoring the original factor lets Bob open the same archive. Revoking Bob
   then stops further releases, even with the restored factor.

## What stays fixed

[build.js](build.js) pins `chainId`, `contract`, `pkpId`, `rpcUrl` and
`maxFinalizedAgeSeconds` in a separate Action with only `keygen` and `release`.
Give its dedicated PKP group access only to the reviewed CID.

- **Public RPC.** Use a keyless HTTPS endpoint. The full URL is public.
  The builder accepts the root path by default. For a reviewed URL such as
  `https://rpc.example/net/main`, set `publicRpcPath: "/net/main"` separately.
  This must match the exact URL pathname. Never derive it from the supplied
  URL or approve a credential. Both the build and preflight enforce the match.
- **Finality.** Set a positive integer age limit in seconds for each deployment.
  Measure the age of finalized blocks and decide how long old license state is
  acceptable. A tight limit can interrupt reads. A loose one can delay detection
  of revocation. Only the demo selects 1,200 seconds. Requests cannot override it.

Changing the endpoint, age limit or Action code changes the CID. Review the
successor and update the trusted Action identity and PKP permissions. With the
same registry, PKP and matching inputs, test an old archive and a revoked
license before switching. Retire the old CID's permissions after handover.
For new publication under the successor, only `keygen` issues a signed binding.
It creates a fresh vault and key ID. This example cannot re-sign the old vault.

[FileLicense](FileLicense.sol) takes a nonzero publisher at deployment. Check
`publisher()` before registering files. A multisig or governance contract can
manage succession at that address. Losing a sole publisher key leaves existing
licenses in force and prevents changes. The example deploys directly. If an
application pins a proxy instead, its upgrade authority can change who gets
access. Upgrades must preserve the storage layout, `licenses(bytes32)` interface,
signers and revision history. The Action never follows a replacement registry.

## From file to release

1. **Publish.** Get the expected Action and PKP addresses from the trusted
   deployment. Generate a fresh 32-byte hex challenge before calling `keygen`.
   The Action signs the public key, `keyId`, PKP address, chain ID, registry
   and challenge. [encryptFile](client.js) checks the
   signature and deployment and keeps a snapshot of the verified key. A public
   binding suffices. If given a wrapped seed, it checks the record's metadata
   and encoding. The Action authenticates that record on release.
2. **Register.** The archive holds the AES-256-GCM file (12-byte IV, ciphertext
   and tag) and an X-Wing envelope for its 32-byte key. Call
   `setSigner(fileId, signer)` with SHA-256 of the canonical envelope. Its seven fields are `v`,
   `alg`, `keyId`, `context`, `kemCt`, `iv` and `ct`. All context fields count,
   including file hash, chain and registry. Use dense JSON arrays and keep
   display metadata separate. Store the file as bytes and the envelope as JSON.
   Restore `archive.file` as a `Uint8Array`. Every assignment advances the
   revision, even for the same signer. The zero address revokes access.
3. **Request.** Give the reader the trusted ID separately from the archive.
   Read `await registry.licenses(fileId, { blockTag: "finalized" })` and wait
   until **both signer and revision** match the intended `SignerChanged` event.
   Only then sign that finalized revision. A receipt or `latest` can be ahead
   of the Action, causing `access_denied` even for the same wallet.
   `requestFileKey(wallet, fileId, revision, archive)` checks both file and
   envelope before asking an externally owned account to sign the ID, revision,
   response key hash and 60-second expiry with EIP-191. A contract may be the
   publisher. The reader needs a recoverable wallet signature.
4. **Route.** Send only `request.params`. The custodian uses `params.fileId` to
   look up the envelope and matching vault inputs. Older readers omit this hint
   and need a file-specific route. [The Action](policy.js) recomputes the ID
   from the envelope, rejects any mismatch and verifies the signed request.
5. **Release.** The Action checks the license before requesting the PKP and
   again before returning the sealed key. Replays require a current license
   revision and an unexpired signature and target the same response key.
   `request.open(encryptedResponse)` rechecks the archive locally and consumes
   the key on the first attempt. Use `request.discard()` on denial and sign
   again to retry. Revocation cannot recall a key or plaintext already saved.

## Custody and recovery

Each release needs the configured PKP, matching wrapped seed and an independent
random 32-byte `externalSecret`. The demo backs up only that factor under a
separate X-Wing key. Both roles run in memory with disposable keys. Protect
the backup key separately, retain the seed record and rehearse restoration.
Losing all copies of the factor strands the files. The Action rejects all-zero
test placeholders, including ones accepted by older builds.

**Planned rotation.** Back up the new factor with its matching wrapped seed and
verify a real read before retiring the previous pair. Mixing generations fails.
With the same PKP, both complete pairs still work for an authorized reader until
the old inputs are retired. The [rotation test](../test/licensedFile.test.js)
checks that a finalized revocation blocks both.

**Suspected factor exposure.** Stop publishing to that vault. Use `keygen` with a
new independent factor to generate a fresh vault seed and key pair. Verify the
new binding, back up the new factor and register new files under their own IDs.
Assess existing files separately. Anyone who copied the old factor and wrapped
seed retains a copy protected only by the old PKP. Retiring that PKP can stop
live releases, but rewrapping the same seed cannot protect captured copies.

**Migration.** V2 (`lit-pq/licensed-file/v2`) omits `context.pkpId`. A separately
authorized rewrap of the same seed can preserve the archive, `keyId`, file ID,
license and pending requests. Advance the revision to cancel pending requests.
This proves continued reads. Publishing new files requires an Action signature
covering the chain and registry. Older bindings and the generic rewrap lack
those fields. Never grant the general vault Action access to a live licensed
PKP as a shortcut. Upgrade the reader and release Action before publishing v2
files. Keep the original PKP while v1 files still depend on it, or issue new
envelopes and register their new file IDs. Editing the context breaks
authenticated encryption.

## Operational limits

- Verify authenticated hybrid TLS 1.3 (e.g. X25519MLKEM768) on every remote
  connection carrying secrets, including retries. Refuse unknown or classical
  negotiation, trust each termination point and keep secrets out of logs.
- Before keygen, run `const status = await checkLicenseRpc(policy)` on the
  same configuration used for `buildLicensedAction(policy)`. Proceed
  only when `status.ok === true`. Otherwise check `status.error` or correct a
  rejected policy. This dummy lookup checks network, freshness and response
  format without secrets. It cannot diagnose a past denial. Readers only see
  `access_denied`. Both reads use an
  [EIP-1898](https://eips.ethereum.org/EIPS/eip-1898) canonical block hash.
  The Action checks the configured age before and after each contract call
  and allows at most 30 seconds of future clock skew. A trusted RPC can lag,
  and a change after the final check can race release.
