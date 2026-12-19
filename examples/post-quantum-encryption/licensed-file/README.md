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

[build.js](build.js) pins the chain, registry address, RPC URL and PKP in a
separate Action with only `keygen` and `release`. Keep credentials out of its
public source, including the URL path. A deployment needs a dedicated PKP group
permitting only the reviewed CID. Changing the endpoint changes that CID.

[FileLicense](FileLicense.sol) takes a nonzero publisher at deployment. Check
`publisher()` before registering files. A multisig or governance contract can
manage succession at that address. Losing a sole publisher key leaves existing
licenses in force and prevents changes. The example deploys directly. If an
application pins a proxy instead, its upgrade authority can change who gets
access. Upgrades must preserve the storage layout, `licenses(bytes32)` interface,
signers and revision history. The Action never follows a replacement registry.

## From file to release

1. **Publish.** At keygen the Action signs the public key, `keyId`, PKP address,
   chain ID, registry and a fresh 32-byte hex challenge. The client accepts
   either hex case with or without `0x`. [encryptFile](client.js) checks the
   signature and deployment and keeps a snapshot of the verified key. A public
   binding suffices. If given a wrapped seed, it checks the record's metadata
   and encoding. The Action authenticates that record on release.
2. **Register.** The archive holds the AES-256-GCM file (12-byte IV, ciphertext
   and tag) and an X-Wing envelope for its 32-byte key. Call
   `setSigner(fileId, signer)` with SHA-256 of the canonical envelope. Its seven fields are `v`,
   `alg`, `keyId`, `context`, `kemCt`, `iv` and `ct`. All context fields count,
   including file hash, chain and registry. Use dense JSON arrays and keep
   display metadata separate. Every assignment advances the revision, even for
   the same signer. The zero address revokes access.
3. **Request.** Give the reader the trusted ID separately from the archive.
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

**Rotation.** Back up the new factor with its corresponding wrapped seed and
verify a real read before retiring the previous pair. Mixing generations fails.
With the same PKP, both complete pairs still work for an authorized reader until
the old inputs are retired. The [rotation test](../test/licensedFile.test.js)
checks that a finalized revocation blocks both.

**Migration.** V2 (`lit-pq/licensed-file/v2`) omits `context.pkpId`. A separately
authorized rewrap of the same seed can preserve the archive, `keyId`, file ID,
license and pending requests. Advance the revision to cancel pending requests.
This proves continued reads. Publishing new files requires an Action signature
covering the chain and registry. Older bindings and the generic rewrap lack
those fields. Never grant the general vault Action access to a live licensed
PKP as a shortcut. V1 requires its original PKP or a new envelope and registration.
Editing the context breaks authenticated encryption.

## Operational limits

- Verify authenticated hybrid TLS 1.3 (e.g. X25519MLKEM768) on every remote
  connection carrying secrets, including retries. Refuse unknown or classical
  negotiation, trust each termination point and keep secrets out of logs.
- Run `await checkLicenseRpc(policy)` before keygen. A dummy ID checks current
  network, freshness and response format without secrets. It cannot diagnose
  a past denial. Readers only see `access_denied`. Both reads use an
  [EIP-1898](https://eips.ethereum.org/EIPS/eip-1898) canonical block hash and a
  finalized head at most 20 minutes old (30 seconds of future skew). A trusted
  RPC can lag, and a change after the final check can race release.
