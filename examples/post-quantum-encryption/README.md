# Post-Quantum Hybrid Encryption Vault

**Protect data against "Harvest Now, Decrypt Later" (HNDL) on Lit Chipotle today —
with zero changes to Chipotle. A Lit Action imports NIST FIPS 203 post-quantum
hybrid encryption (`X-Wing` = `X25519 + ML-KEM-768`) from jsDelivr, generates a
truly random PQ keypair inside the TEE, wraps its 32-byte seed with a unified
two-tier envelope (PKP-wrapped by default, plus an optional independent non-EC
secret for zero-gap HNDL), POSTs `wrappedSeed` directly from the TEE to Lit's
private key-envelope store on `lit-payments` (`/pq/v1/*`), encrypts 100%
client-side, and re-seals decrypt responses to an ephemeral PQ key.**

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
authenticated AES-256-GCM envelope, and stores `wrappedSeed` directly in Lit's
private Railway key-envelope store (`lit-payments` `/pq/v1/*`, encrypted a
second time at rest under Railway's pure-symmetric `PQ_STORE_ENCRYPTION_KEY`).

## Two unified wrapping tiers (Mode 1 + optional Mode 2)

| Mode | Wrapping key inside TEE | Where `wrappedSeed` (~260 B) lives | HNDL posture |
| --- | --- | --- | --- |
| **`pkp-only`** *(default)* | `HKDF-SHA256(pkpKey)` | Lit's `lit-payments` `/pq/v1/*` Postgres on Railway (double-encrypted at rest under pure-symmetric `PQ_STORE_ENCRYPTION_KEY`; fetched directly by the allowlisted Lit Action CID over `X25519MLKEM768` TLS). Or your own private DB if `PQ_STORE_URL` is unset. | Breaking Lit's EC root alone yields **nothing** without `wrappedSeed`; dumping Postgres alone yields **nothing** without `PQ_STORE_ENCRYPTION_KEY`; compromising Railway alone yields **nothing** today without the TEE PKP. |
| **`split`** *(`--split`, paranoid / zero-gap)* | `HKDF-SHA256(pkpKey \|\| externalSecret)` | Same (or even if `wrappedSeed` itself leaks publicly) | **Zero-gap HNDL:** `externalSecret` is 256 bits of pure symmetric entropy (HSM/KMS, Argon2id passphrase, WebAuthn PRF, or Shamir share) that never touches elliptic curves. Even a simultaneous Railway compromise + Q-Day EC break cannot unwrap the seed. |

Both modes run in the **same action** and bind `mode`, `pkpId`, `keyId`, and
optional `authorizedDecryptor` into AES-256-GCM AAD — so a `split` key can never
be downgraded to `pkp-only`.

## How it works (Direct TEE Store Mode)

```
  1. Keygen (once, inside TEE -> Direct TEE POST to Railway)
     client ──(BillingAuth)──► POST /pq/v1/upload_grant  (single-use grant pinned to action CID)
     client ──(uploadGrant)──► pqVault (op:"keygen") inside TEE:
       ├─ seed = crypto.getRandomValues(32)              (independent of all EC keys)
       ├─ { publicKey } = X-Wing.keygen(seed)            (1216 B: ML-KEM-768 + X25519)
       ├─ wrappedSeed = AES-256-GCM(HKDF(pkpKey [|| externalSecret]), seed, AAD)
       ├─ POST /pq/v1/keys (signed by action CID over X25519MLKEM768 + AES-256-GCM TLS)
       │    └─► lit-payments double-encrypts with PQ_STORE_ENCRYPTION_KEY -> Postgres
       └─ returns { keyId, publicKey, keyBinding, stored: true }  (wrappedSeed never touches client!)

  2. Encrypt (100% OFFLINE client-side — zero call to Lit or Railway)
     client/pqCrypto.js :: pqEncrypt(publicKey, plaintext)
       ├─ { kemCt, sharedSecret } = X-Wing.encapsulate(publicKey)
       ├─ dek = HKDF-SHA256(sharedSecret, salt=kemCt, info)
       └─ ct  = AES-256-GCM(dek, iv, aad, plaintext)
             └──► data/ciphertext.json                   (publish on IPFS / chain / S3)

  3. Decrypt (inside TEE, over X25519MLKEM768 TLS)
     client generates ephemeral X-Wing keypair (ephPk, ephSk)
       └──► pqVault (op:"decrypt", keyId, storeUrl, ciphertext, [externalSecret], ephPk, [auth])
              ├─ POST /pq/v1/keys/<keyId>/fetch (signed by action CID; rogue CIDs get 403)
              ├─ enforce access policy BEFORE requesting Vault PKP
              ├─ unwrap seed (AAD checks mode, pkpId, keyId, authorizedDecryptor)
              ├─ decapsulate + decrypt inside TEE
              └─ re-encrypt plaintext to ephPk (plaintext never crosses the wire)
     client opens encryptedResponse with ephSk locally
```

*(Leave `PQ_STORE_URL` blank to fall back to storing `wrappedSeed` locally at
`data/wrapped-seed.private.json` or in your own private database.)*

## Files

| Path | Purpose |
| --- | --- |
| `action/pqVault.js` | The Lit Action (`keygen`, `decrypt`, `rewrap`, `delete`). Imports `@noble/post-quantum@0.7.1/hybrid.js/+esm` (`ml_kem768_x25519` / X-Wing) + native WebCrypto HKDF-SHA256 & AES-256-GCM. Talks directly to `lit-payments` `/pq/v1/*` via CID-signed requests. |
| `client/pqCrypto.js` | Offline client-side X-Wing + AES-256-GCM encryption, ephemeral response decryption, key-binding verification, upload-grant minting, and EIP-191 decrypt/rewrap/delete auth signing. |
| `test/pqVault.test.js` | Offline end-to-end test suite exercising `action/pqVault.js` (Mode 1, Mode 2, downgrade/tamper/replay rejection, TEE-only `sha256` mode, zero-re-encryption `rewrap`, and full direct-TEE `/pq/v1/*` HTTP lifecycle including rogue-CID 403 rejection and forward-secrecy delete). |
| `scripts/setup.js` | Mints Vault PKPs, pins the exact `pqVault.js` CID in a group (no wildcard), mints a scoped usage key, and records the action's identity address. |
| `scripts/keygen.js` | Mints an upload grant (when `PQ_STORE_URL` is set) and generates a random X-Wing keypair in the TEE (`--split` for Mode 2, `--gated` to bind an authorized decryptor). |
| `scripts/encrypt.js` | Encrypts a message 100% offline to `data/public-key.json`. |
| `scripts/decrypt.js` | Requests gated TEE decryption with ephemeral PQ response re-encryption (`--sha256` for TEE-only consumption). |
| `scripts/rewrap.js` | Migrates `wrappedSeed` across modes (`--split`, `--pkp-only`) or PKPs (`--rotate-pkp`) directly on Railway with zero ciphertext re-encryption. |
| `scripts/delete.js` | Hard-deletes `wrappedSeed` from Railway directly from inside the TEE (PQ forward secrecy). |

## Run the offline test suite (no API key required)

```bash
npm install
npm test
```

## Run live against Lit Chipotle + `lit-payments` (`/pq/v1/*`)

```bash
cp .env.example .env
# Fill in:
#   LIT_API_KEY   account-level key from https://dashboard.chipotle.litprotocol.com
#   PQ_STORE_URL  your lit-payments URL (with PQ_STORE_ENCRYPTION_KEY set on Railway)
npm install
npm run setup
```

### Mode 1 (default — PKP-wrapped random X-Wing key stored directly by TEE on Railway)

```bash
npm run keygen
npm run encrypt -- "Secret encrypted in 2026, safe in 2036"
npm run decrypt
```

### Mode 2 (hardened — add an independent 256-bit non-EC secret)

```bash
npm run keygen -- --split --gated
npm run encrypt -- "Zero-gap HNDL secret with external 256-bit pepper"
npm run decrypt
```

### Zero-re-encryption migration (`rewrap`) & forward secrecy (`delete`)

```bash
npm run rewrap -- --split --rotate-pkp
npm run decrypt      # existing ciphertext.json still opens with zero re-encryption!
npm run delete       # permanently erase wrappedSeed from Railway Postgres
```

## Further reading

- [Post-Quantum Encryption docs](../../docs/lit-actions/post-quantum-encryption.mdx) — full threat model, root-of-trust comparison, `/pq/v1/*` private envelope store design, and alignment with Ethereum's `SLH-DSA` / `leanSPHINCS` roadmap.
- [`lit-payments` `/pq/v1/*` service](../../lit-payments/README.md#post-quantum-key-envelope-store) — Railway Postgres backend, env vars, and API routes.
