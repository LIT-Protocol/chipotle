# Open the same encrypted file after a signer change

A publisher grants one signer access to an encrypted file, replaces that signer
and then revokes access. Only the license changes. The encrypted file, encrypted
data encryption key (DEK), vault public key and wrapped seed stay the same.

## Try it locally

From `examples/post-quantum-encryption/` with Node.js 24+ and
[Foundry](https://getfoundry.sh/) (`forge` and `anvil`) on your path, run

```sh
npm ci
npm test
npm run test:license
npm run demo:license
```

`npm test` uses mock RPC responses and needs no Foundry installation.
`npm run test:license` checks the contract with direct and factory deployments.
Pass the intended nonzero publisher to the constructor and verify `publisher()`
before registering any files. That address is permanent. The demo
compiles [FileLicense.sol](FileLicense.sol) with Solidity 0.8.30, starts its own
loopback Anvil instance on a free port and deploys the contract there. Forge may
download the compiler on the first run. The [local harness](../test/actionHarness.js)
runs the assembled Action with disposable test wallets in place of Chipotle's key
APIs. No Lit account, hosted store or funded wallet is needed.

[demo.js](demo.js) asserts each result before printing it.

```text
1. The licensed signer opened the file.
2. Both the pending request and a new request from the retired signer were denied.
3. The replacement signer opened the same file with the original encrypted DEK.
4. Revocation stopped further key releases.
```

## How the pieces fit

1. **Publish.** [client.js](client.js) verifies the vault's signed public key
   against the expected Action, PKP and challenge. It generates a random 32-byte
   DEK and encrypts the file locally with AES-256-GCM. The public file contains
   the 12-byte IV followed by the ciphertext and tag. Only the DEK goes into
   the X-Wing envelope. Its authenticated context includes the encrypted file's
   SHA-256 digest, chain ID, contract address and file format. The envelope's
   authenticated `keyId` identifies the vault. Its wrapping PKP can change.
2. **Register.** The publisher calls `setSigner(fileId, signer)` with the SHA-256
   digest of the canonical DEK envelope. The client and Action both require
   exactly `v`, `alg`, `keyId`, `context`, `kemCt`, `iv` and `ct`. Key order
   is irrelevant. Every context field counts. Keep display metadata outside the
   envelope. The encrypted file and envelope can be public. Give readers the
   expected file ID through an authenticated channel. Each assignment increments
   a revision, including when the publisher restores a previously retired signer.
3. **Request.** Call `requestFileKey(wallet, trustedFileId, revision, archive)`
   with the ID from the publisher. The client checks the envelope and file
   against it before asking the wallet to sign. The EIP-191 message binds
   the ID, revision, temporary X-Wing response-key hash and 60-second expiry.
   Send only `request.params`. The response private key stays with the reader.
4. **Release.** [policy.js](policy.js) reads the license at a recent finalized
   block and verifies the signer before requesting the PKP. It reuses the split
   vault to open the DEK and seal it to the reader. It checks the license again
   before returning that encrypted response. `request.open(encryptedResponse)`
   checks the same archive again and opens it locally. One attempt consumes
   the response key even on failure. Check the archive and sign a fresh
   request to retry. Call `request.discard()` on denial or cancellation.

## Check the RPC without sending secrets

The demo runs `await checkLicenseRpc(policy)` from [build.js](build.js) before
key generation. It reads a dummy license with the same network, finality and
contract checks as release. A healthy registry can have no signer. The local
check reports `rpc_unavailable`, `wrong_network`, `invalid_finalized_block`,
`stale_block` or `invalid_license_result`. It checks current connectivity and
response format. It cannot prove the RPC is honest or explain a past failure.
The Action still returns `access_denied` on failed releases. There is no
caller-controlled debug mode.

## Custody and transport

The demo passes `wrappedSeed` and the independent `externalSecret` to a local
function in memory. Only public registry queries go to the RPC during release.
The reader never needs either private input.

For remote execution, require authenticated TLS 1.3 with a hybrid exchange
such as [X25519MLKEM768](https://www.rfc-editor.org/rfc/rfc10024.html) on
every connection carrying these secrets, including key generation, release
and retries. Verify the actual connection before sending data and refuse
classical or unknown negotiation. A separate probe cannot guarantee the next
connection. Trust and verify every TLS termination point. Keep secrets out of
request logs. The encrypted reply does nothing to protect the incoming request.

A publisher could keep a random 32-byte factor per vault in a restricted key
service. Release it only to the approved workload. Back it up separately from
the encrypted seed record and rehearse restoring both with access to the
original PKP. An outage stops new releases. Losing every usable copy of a
required input can strand all files in that vault. This example implements
neither a backup service nor remote secret delivery.

## Changing the vault

Changing a reader only updates the license. This Action accepts the split
`dstack-k256-pkp/v1` wrapper and exposes no `rewrap`. Rotating the independent
factor requires a separately authorized way to wrap the same seed while the
old inputs still work. Never drop the factor or enable the general vault
Action on the same PKP as a shortcut.

The file format is identified by `context.domain`. The underlying vault and
reader signature formats are unchanged.

| File domain | Wallet binding | Effect of moving the same vault seed to another PKP |
| --- | --- | --- |
| `lit-pq/licensed-file/v1` | `context.pkpId` is required and must match the pinned PKP. | The new wallet cannot open the old envelope. Keep the original route or issue a new envelope and registration. |
| `lit-pq/licensed-file/v2` | New files omit `context.pkpId`. The validator rejects it even when null. | The same public key and `keyId` let the file, envelope, ID and registration stay unchanged. |

Never remove a field from an existing file. Its context is authenticated and
contributes to the registered digest. Upgrade readers and the licensed Action
before publishing v2 files. Changing the Action source changes its CID.

The [local test](../test/licensedFile.test.js) uses disposable wallets and a
separate base vault helper to simulate a move. The publisher still verifies
the expected PKP in the signed key binding. Each licensed Action pins one PKP,
and the private seed record must authenticate under that wallet and the
independent factor. A matching `keyId` alone grants no access.

This format change does not authorize a migration or retire the previous
Action. Review the new CID and wallet permissions, verify the new binding
and withdraw access to the old inputs separately. An unexpired reader
request still targets the same response key after a move. To invalidate
pending requests for a file, advance its license revision. Neither operation
can recall previously copied keys.

## Scope and trust assumptions

- [build.js](build.js) pins the RPC URL, chain ID, contract and PKP in a separate
  Action with just `keygen` and `release`. Its source is public. Never put RPC
  credentials in it. A real deployment would need a dedicated PKP group allowing
  only that exact CID. Other admitted code could access the PKP. It would
  still need the matching wrapped seed and independent factor.
- The RPC must support `finalized` and [EIP-1898](https://eips.ethereum.org/EIPS/eip-1898).
  Each `eth_call` uses the checked block hash with `requireCanonical: true`. The
  example trusts the RPC and allows a 20-minute block age, including finality
  delay. It rejects a missing or stale head and a rollback between reads. A
  lagging RPC can delay revocation. The two reads cannot make release atomic
  with a chain update.
- The publisher controls the registry. The public signer uses conventional
  EIP-191 wallet signatures. A signed request can be retried until expiry
  while the license stays current.
  It always targets the same signed response key. There is no durable replay
  cache. Assigning the same signer again invalidates old-revision requests.
  Revoking a license cannot recall a DEK someone already saved.
