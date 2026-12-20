# Post-Quantum Hybrid Encryption Vault

**Protect data against "Harvest Now, Decrypt Later" (HNDL) on Lit Chipotle today —
with zero changes to Chipotle's TEE runtime. A Lit Action imports post-quantum
hybrid encryption (`X-Wing` — an IETF draft combining `X25519` with NIST FIPS 203
`ML-KEM-768`) from jsDelivr, generates a truly random PQ keypair inside the TEE,
wraps its 32-byte seed with a unified two-tier envelope (PKP-wrapped by default,
plus an optional independent non-EC secret for additional protection), POSTs
`wrappedSeed` directly from the TEE to Lit's private key-envelope store on
`lit-payments` (`/pq/v1/*`), encrypts 100% client-side, and re-seals decrypt
responses to an ephemeral PQ key.**

## Why not derive the PQ key from a Lit key?

It's tempting to write `seed = HKDF(await Lit.Actions.getLitActionPrivateKey())`
or `seed = HKDF(await Lit.Actions.getPrivateKey({ pkpId }))`. **Don't do that if
you care about HNDL:**

1. `Lit.Actions.getLitActionPublicKey({ ipfsId })` publicly exposes the action's
   secp256k1 public key for *any* CID with no authentication. On Q-Day, Shor's
   algorithm recovers the private scalar offline and re-derives the PQ secret key.
2. Even for an unused PKP (whose leaf secp256k1 public key hasn't signed),
   dstack KMS currently derives child keys from `k256_app_key` / `kms_root`
   (whose secp256k1 public keys are published on Base in `DstackKms.kmsInfo()`
   and via `GET /attestation/v2`), and each PKP's `derivation_path` is public on
   Base (`AccountConfig`).

Instead, `action/pqVault.js` generates a **fresh random 32-byte X-Wing seed**
inside the TEE (`crypto.getRandomValues`) that has **zero mathematical
relationship** to any elliptic-curve key, wraps that tiny 32-byte seed in an
authenticated AES-256-GCM envelope (`wrapSource: "dstack-k256-pkp/v1"` +
`pkpMac`), and stores `wrappedSeed` directly in Lit's private Railway
key-envelope store (`lit-payments` `/pq/v1/*`, encrypted a second time at rest
under Railway's versioned pure-symmetric `PQ_STORE_ENCRYPTION_KEY`).

## Two unified wrapping tiers (Mode 1 + optional Mode 2)

| Mode | Wrapping key inside TEE | Where `wrappedSeed` (~380 B) lives | Exact HNDL posture |
| --- | --- | --- | --- |
| **`pkp-only`** *(default)* | `HKDF-SHA256(pkpKey)` | Lit's `lit-payments` `/pq/v1/*` Postgres on Railway (double-encrypted at rest under versioned pure-symmetric `PQ_STORE_ENCRYPTION_KEY`; gated by CID-pinned `ALLOWED_STORE_ORIGINS`, mandatory single-use tenant grant, CID signature, and optional non-EC `--fetch-secret`). Or your own private DB if `PQ_STORE_URL` is unset. | Protects harvested public ciphertexts offline, **provided** that before Q-Day: (1) `wrappedSeed` was never captured earlier, and (2) EC-only fetch is retired (`PQ_STORE_DISABLE_EC_FETCH` or `--fetch-secret` / PQ action creds) and keys are re-wrapped onto a non-EC root. |
| **`split`** *(`--split`)* | `HKDF-SHA256(pkpKey \|\| externalSecret)` | Same | An independent random 32-byte factor protects a captured `wrappedSeed` while the factor stays secret. Keep it separate from the store and protect it in transit with hybrid TLS. See `scripts/_tls.js`. |

Both modes run in the **same action** and bind `mode`, `wrapSource`, `pkpId`,
`keyId`, `pkpMac`, and optional `authorizedDecryptor` into AES-256-GCM AAD — so
a `split` key can never be downgraded to `pkp-only`.

## How it works (Direct TEE Store Mode)

```
  1. Keygen (once, inside TEE -> Direct TEE POST to Railway)
     owner ──(BillingOwnerAuth)──► POST /pq/v1/grants (op:"put", single-use, aud + CID + PKP pinned)
     owner ──(storeGrant)────────► pqVault (op:"keygen") inside TEE:
       ├─ seed = crypto.getRandomValues(32)              (independent of all EC keys)
       ├─ { publicKey } = X-Wing.keygen(seed)            (1216 B: ML-KEM-768 + X25519)
       ├─ wrappedSeed = AES-256-GCM(HKDF(pkpKey [|| externalSecret]), seed, AAD)
       ├─ POST /pq/v1/keys (grant + aud-bound CID sig over X25519MLKEM768 + AES-256-GCM TLS)
       │    └─► lit-payments double-encrypts with versioned PQ_STORE_ENCRYPTION_KEY -> Postgres
       └─ returns { keyId, publicKey, wrapSource, keyBinding, stored: true }

  2. Encrypt (100% OFFLINE client-side — zero call to Lit or Railway)
     verifyKeyBinding(pubBundle, { expectedActionAddress, expectedPkpId })
     client/pqCrypto.js :: pqEncrypt(verified.publicKey, plaintext)
       ├─ { kemCt, sharedSecret } = X-Wing.encapsulate(verified.publicKey)
       ├─ dek = HKDF-SHA256(sharedSecret, salt=kemCt, info)
       └─ ct  = AES-256-GCM(dek, iv, aad, plaintext)
             └──► data/ciphertext.json                   (publish on IPFS / chain / S3)

  3. Decrypt (inside TEE, over hybrid PQ TLS)
     client ──(BillingAuth)──► POST /pq/v1/grants (op:"fetch", 60s single-use, tenant + CID bound)
     client generates ephemeral X-Wing keypair (ephPk, ephSk)
       └──► pqVault (op:"decrypt", keyId, storeUrl, fetchGrant, [fetchSecret], ciphertext, [externalSecret], ephPk, [auth])
              ├─ POST /pq/v1/keys/<keyId>/fetch (redeems single-use grant + aud-bound CID sig)
              ├─ enforce access policy BEFORE requesting Vault PKP
              ├─ getPrivateKey + verify pkpMac + unwrap seed (enforces AAD)
              ├─ decapsulate + decrypt inside TEE
              └─ re-encrypt plaintext to ephPk (plaintext never crosses the wire)
     client opens encryptedResponse with ephSk locally
```

*(Leave `PQ_STORE_URL` blank to fall back to storing `wrappedSeed` locally at
`data/wrapped-seed.private.json` or in your own private database.)*

## Files

| Path | Purpose |
| --- | --- |
| `action/pqVault.js` | The Lit Action (`keygen`, `decrypt`, `rewrap`, `delete`, `rotate_actions`). Imports `@noble/post-quantum@0.7.1/hybrid.js/+esm` (`ml_kem768_x25519` / X-Wing) + native WebCrypto HKDF-SHA256, HMAC-SHA256 (`pkpMac`), and AES-256-GCM. Pins `ALLOWED_STORE_ORIGINS` into its CID and binds `aud` + single-use grants on every `/pq/v1/*` request. |
| `client/pqCrypto.js` | Offline client-side X-Wing + AES-256-GCM encryption, ephemeral response decryption, strict `verifyKeyBinding` (verifying signer, `expectedPkpId`, and all bundle fields), `/pq/v1/grants` minting, `fetchSecret` hashing, and EIP-191 decrypt/rewrap/delete/rotate_actions auth signing. |
| `scripts/_tls.js` | Probes HTTPS endpoints via `node:tls` and fails closed unless hybrid PQ key exchange (`X25519MLKEM768`) is negotiated before sending `externalSecret` or `fetchSecret`. |
| `test/pqVault.test.js` | Offline end-to-end test suite exercising `action/pqVault.js` (Mode 1, Mode 2, shared JS/Rust canonical JSON vectors, unpinned-origin rejection, cross-tenant delete blocking, `verifyKeyBinding` tampering checks, downgrade/replay rejection, TEE-only `sha256` mode, zero-re-encryption `rewrap`, locked keys + `rotate_actions`, and full hosted `/pq/v1/*` lifecycle). |
| `scripts/setup.js` | Mints Vault PKPs, pins the exact `pqVault.js` CID in a group (no wildcard), mints a scoped usage key, and records the action's identity address. |
| `scripts/keygen.js` | Mints a single-use `put` grant (owner `LIT_API_KEY`) and generates a random X-Wing keypair in the TEE (`--split`, `--fetch-secret`, `--gated`, `--lock`, `--return-wrapped-seed`). |
| `scripts/encrypt.js` | Verifies `data/public-key.json` (`verifyKeyBinding`) and encrypts 100% offline to `verified.publicKey`. |
| `scripts/decrypt.js` | Mints a 60s `fetch` grant and requests gated TEE decryption with ephemeral PQ response re-encryption (`--sha256` for TEE-only consumption). |
| `scripts/rewrap.js` | Crash-safely persists `PENDING_EXTERNAL_PQ_SECRET` before calling `rewrap`, then migrates `wrappedSeed` across modes (`--split`, `--pkp-only`) or PKPs (`--rotate-pkp`) via CAS `PUT` with zero ciphertext re-encryption. |
| `scripts/delete.js` | Permanently erases `wrappedSeed` from Railway directly from inside the TEE (`fetch` + `delete` grants, `pkpMac`, and optional `authorizedDecryptor` check). |

## Run the offline test suite (no API key required)

```bash
npm install
npm test
```

## Contract-gated file keys

With [Foundry](https://getfoundry.sh/) installed, run `npm run demo:license`.
The [local example](licensed-file/README.md) uses Anvil to exercise reader
replacement, loss and restoration of the split secret, and revocation on one
encrypted file. It needs no Lit account and leaves the base Action and CID unchanged.
The licensed Action pins a public, keyless RPC and a deployment-specific
finality limit. Readers sign the revision at `finalized`.

## Run live against Lit Chipotle + `lit-payments` (`/pq/v1/*`)

> **Node version note:** Use **Node 24+ (OpenSSL 3.5+)** whenever running `--split` or `--fetch-secret` so your client negotiates `X25519MLKEM768` hybrid PQ TLS. (`scripts/_tls.js` verifies this and fails closed on classical-only clients unless `--allow-classical-tls` is explicitly passed for testing.)

```bash
cp .env.example .env
# Fill in:
#   LIT_API_KEY   account owner master key from https://dashboard.chipotle.litprotocol.com
#   PQ_STORE_URL  https://payments.litprotocol.com (once deployed with PQ_STORE_ENCRYPTION_KEY),
#                 or leave empty for local fallback mode
npm install
npm run setup
```

### Mode 1 (default — PKP-wrapped random X-Wing key stored directly by TEE on Railway)

```bash
npm run keygen
npm run encrypt -- "Secret encrypted in 2026, safe in 2036"
npm run decrypt
```

### Mode 2 (hardened — independent 256-bit non-EC secret + optional fetch secret & locks)

```bash
npm run keygen -- --split --fetch-secret --gated --lock
npm run encrypt -- "Example with an independent 32-byte factor"
npm run decrypt
```

### Zero-re-encryption migration (`rewrap`) & key erasure (`delete`)

Use rewrap for planned migration. If a factor may have leaked, start a fresh
vault with a new independent factor for future files. Rewrapping the same seed
cannot protect a previously captured copy of the old wrap and factor.

```bash
npm run rewrap -- --split --rotate-pkp
npm run decrypt      # existing ciphertext.json still opens with zero re-encryption!
npm run delete       # erase wrappedSeed from live Railway Postgres
```

## Further reading

- [Post-Quantum Encryption docs](../../docs/lit-actions/post-quantum-encryption.mdx) — full threat model, root-of-trust comparison, `/pq/v1/*` private envelope store design, and alignment with Ethereum's `SLH-DSA` / `leanSPHINCS` roadmap.
- [`lit-payments` `/pq/v1/*` service](../../lit-payments/README.md#post-quantum-key-envelope-store) — Railway Postgres backend, env vars, keyring rotation, and API routes.
