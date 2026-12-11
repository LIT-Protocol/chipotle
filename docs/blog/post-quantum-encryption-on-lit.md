# Post-Quantum Encryption on Lit Today (Without Waiting for Quantum-Safe Blockchains)

If you encrypt sensitive data and publish the ciphertext to IPFS, Arweave, a database, or a blockchain today, you face an asymmetric threat: **Harvest Now, Decrypt Later (HNDL)**. An adversary doesn't need a quantum computer today. They only need cheap hard drives today and a cryptographically relevant quantum computer (CRQC) years from now. Once Shor's algorithm runs at scale, any ciphertext whose security rests on elliptic-curve key exchange — X25519, secp256k1, P-256, BLS — can be retroactively decrypted offline.

That puts Web3 builders in an awkward spot. Ethereum is actively converging on hash-based post-quantum signatures (derived from NIST FIPS 205 **SLH-DSA / SPHINCS+**, such as the **`leanSPHINCS`** specification), but full execution- and consensus-layer migration is still underway. Should applications wait until blockchains finish migrating before protecting long-lived encrypted data?

**No.** Confidentiality and authentication live on completely different timelines:

- **Encryption is retroactive.** Data encrypted with classical elliptic curves today can be broken years from now. You need post-quantum encryption **now**.
- **Signatures are real-time.** A future quantum computer cannot retroactively forge an ECDSA signature that was verified in 2026. On-chain permissions, Safe multisig approvals, TLS certificates, and TEE attestations only need to upgrade to post-quantum signatures **before** a CRQC exists.

That's why modern TLS already pairs hybrid post-quantum key exchange (`X25519MLKEM768`) with classical ECDSA certificates — including Lit Chipotle's own production endpoint (`api2.chipotle.litprotocol.com`), which already negotiates **`X25519MLKEM768`** over TLS 1.3 today.

Using Lit Actions' [version-pinned, SHA-384-verified jsDelivr imports](/lit-actions/imports), you can deploy **hybrid post-quantum encryption (`X-Wing` = `X25519 + ML-KEM-768` + `AES-256-GCM`)** on Lit Chipotle **today — with zero modifications to Chipotle** — and migrate smoothly when Lit upgrades its native signature scheme in lockstep with Ethereum.

---

## The Trap Almost Everyone Misses: Do Not Derive PQ Keys From EC Keys

Before writing code, we audited Chipotle's full key hierarchy — all the way down to the TEE's dstack KMS. That audit caught a subtle trap that silently breaks naive post-quantum designs.

The obvious first instinct in a Lit Action is deterministic key derivation:

```javascript
// ⚠️ DO NOT DO THIS FOR HNDL PROTECTION
const pkpSecret = await Lit.Actions.getPrivateKey({ pkpId });
const pqSeed = hkdf(sha512, pkpSecret, "pq", "ml-kem", 64);
const { publicKey, secretKey } = ml_kem768.keygen(pqSeed);
```

At a glance, this looks quantum-safe: the ciphertext on IPFS uses ML-KEM-768 + AES-256-GCM, and the secret key never leaves the TEE.

**It is completely broken against Harvest Now, Decrypt Later.** Here is why:

1. **If you derive from `Lit.Actions.getLitActionPrivateKey()`:** `Lit.Actions.getLitActionPublicKey({ ipfsId })` is unauthenticated and returns the action's secp256k1 public key for *any* CID. An attacker records that public key today, runs Shor's algorithm on Q-Day to recover the 32-byte scalar offline, recomputes `pqSeed`, and decrypts every ciphertext ever created for that action.
2. **If you derive from `Lit.Actions.getPrivateKey({ pkpId })`:** Even if your vault PKP never signs a single message or transaction (so its leaf secp256k1 public key stays hidden behind its 20-byte Ethereum address), Chipotle currently derives PKP keys from dstack's `GetKey` (`keccak256(dstack.get_key("v1/" + derivation_path, "client"))`). Inside dstack KMS today, child keys are derived via HKDF from `k256_app_key` and `kms_root` — secp256k1 keys whose public keys are public on Base (`DstackKms.kmsInfo()`) and via `GET /attestation/v2` — and each PKP's `derivation_path` is public on Base (`AccountConfig`). On Q-Day, breaking that exposed EC ancestor offline lets an attacker re-derive `pkpSecret` → `pqSeed` → every ML-KEM secret key (and every built-in `Lit.Actions.Encrypt` AES key).

Putting ML-KEM on top of a key deterministically derived from an exposed elliptic-curve tree gives you **zero** offline HNDL protection.

---

## The Fix: Random PQ Keys in the TEE + Unified Two-Tier Wrapping

The fix requires zero changes to Chipotle: **stop deriving the PQ secret key from Lit's EC hierarchy.**

Instead, generate a **fresh, truly random 32-byte X-Wing seed** inside the TEE with `crypto.getRandomValues()`. It has zero mathematical relationship to any secp256k1 key — not the action identity key, not the PKP, not dstack's `k256_app_key`, and not `kms_root`.

Then wrap that tiny 32-byte seed inside the TEE with **AES-256-GCM** (`wrappedSeed`, ~260 bytes) and keep `wrappedSeed` separate from your public ciphertexts. One Lit Action (`pqVault.js`) supports **two security tiers** through the exact same interface:

### Tier 1 (Default): PKP-Wrapped Random Key Stored Directly by the TEE (`mode: "pkp-only"`)
- Inside the TEE, the random 32-byte X-Wing seed is wrapped under `HKDF-SHA256(pkpKey)`.
- You publish `publicKey` (1,216 bytes) and all gigabytes/terabytes of **X-Wing + AES-256-GCM ciphertexts** anywhere — IPFS, Arweave, on-chain, public S3.
- The Lit Action **POSTs `wrappedSeed` (~260 bytes) directly from inside the TEE** to Lit's private key-envelope store (`/pq/v1/*` on `lit-payments`, backed by Postgres on Railway) over **`X25519MLKEM768` + `TLS_AES_256_GCM_SHA384` TLS 1.3** using a single-use upload grant pinned to the action's CID identity. `wrappedSeed` never touches the client's machine, is encrypted a **second time** at rest under Railway's pure-symmetric `PQ_STORE_ENCRYPTION_KEY`, and can only ever be fetched back by an allowlisted Lit Action CID proving its identity with a fresh EIP-191 signature. (Or self-host it in your own private DB.)
- **Why this stops public ciphertext HNDL:** Breaking Lit's EC root alone yields **nothing** because the X-Wing seed is random and `wrappedSeed` lives behind CID auth on Railway. A leaked Postgres dump yields **nothing** because `PQ_STORE_ENCRYPTION_KEY` is a pure 256-bit symmetric env var (zero EC). Compromising Railway alone yields **nothing** today because `wrappedSeed` is still wrapped by the Lit TEE PKP.

### Tier 2 (Optional Hardened / Paranoid): Add Your Own Independent Non-EC Secret (`mode: "split"`)
- Want **zero-gap HNDL** — safe even if Railway is completely breached (both Postgres *and* env vars stolen) *and* every EC key in Lit, dstack, Base, and AMD is broken on Q-Day?
- Pass an optional 32-byte independent non-EC symmetric secret (`externalSecret`) — for example from an HSM/KMS, a user passphrase stretched via Argon2id, a WebAuthn PRF output, or a Shamir share. `externalSecret` stays strictly inside the TEE and is never sent to Railway.
- Inside the TEE, the action derives the wrapping key from **both** secrets:
  ```javascript
  const ikm = concatBytes(pkpBytes, externalSecret); // 64 bytes -> HKDF-SHA256 -> AES-256-GCM
  ```
- The action binds `mode`, `pkpId`, `keyId`, and an optional `authorizedDecryptor` EVM address into AES-256-GCM **AAD (Additional Authenticated Data)**. An attacker cannot flip `mode` from `"split"` to `"pkp-only"` or strip `authorizedDecryptor` without breaking GCM authentication.

Start with Tier 1 (zero infrastructure to run — Lit hosts the private envelope store for you), or pass `externalSecret` to turn on Tier 2 whenever you want zero-gap HNDL. You can even **upgrade a live Tier 1 key to Tier 2 later in-place without re-encrypting a single ciphertext**.

---

## Closing Every Hop: Encrypt Offline, Decrypt Into an Ephemeral PQ Key

A post-quantum ciphertext at rest isn't enough if plaintext crosses a classical network link on the way in or out. Our example closes all three hops:

1. **Keygen (once, in TEE):** `pqVault.js` imports **`ml_kem768_x25519`** (X-Wing: NIST FIPS 203 `ML-KEM-768` + `X25519` combined with SHA3-256) from `@noble/post-quantum@0.7.1/hybrid.js/+esm`, generates the random 32-byte seed, wraps it, and signs a real-time `keyBinding` with its CID-derived action identity key so clients can verify authenticity today.
2. **Encrypt (100% offline, client-side):** Any browser, server, or mobile app encrypts directly to `publicKey` using X-Wing + HKDF-SHA256 + AES-256-GCM. **No call to Lit; plaintext never leaves the client.**
3. **Decrypt (inside the TEE):** The client generates a single-use **ephemeral X-Wing keypair** locally and calls `pqVault.js` over `api2.chipotle.litprotocol.com` (which already negotiates `X25519MLKEM768` TLS 1.3). Inside the TEE, the action checks your access policy *before* touching key material, unwraps the seed, decrypts the payload, and either:
   - **Consumes the plaintext inside the enclave** (making an authenticated API call, matching dark-pool orders, signing an attestation), or
   - **Re-encrypts the plaintext to the caller's ephemeral X-Wing `responsePublicKey`** — so plaintext never crosses the wire on decrypt either, even through legacy clients or proxies.

And for ephemeral confidential compute (like batch dark-pool auctions or sealed-bid voting), generating a fresh random X-Wing keypair per epoch and deleting `wrappedSeed` after settlement gives you **post-quantum forward secrecy** on unmodified Chipotle today.

---

## Upgrading Cleanly in Line With Ethereum (`SLH-DSA` / `leanSPHINCS`)

Because Lit's permissioning (`AccountConfig`), release governance (`DstackApp`), and PKP accounts are native to Ethereum and Base, inventing a custom non-Ethereum post-quantum signature scheme today would fragment wallets, Safe multisigs, and verifier contracts.

Instead, Lit's roadmap tracks Ethereum's post-quantum signature transition directly:

1. **Today (no Chipotle changes):** Protect long-lived confidentiality against HNDL right now using X-Wing + AES-256-GCM inside Lit Actions with random TEE-generated keys (and optional independent non-EC split secrets).
2. **Before Q-Day (in lockstep with Ethereum + dstack):**
   - Upgrade Lit's native signing, PKP accounts, and Base governance to Ethereum's standardized hash-based signature scheme (**SLH-DSA / `leanSPHINCS`**).
   - Move KMS root key derivation off exposed secp256k1 scalars onto a PQ/symmetric root.
3. **Zero-re-encryption migration (`rewrap`):** Because your X-Wing seed was generated independently of the wrapping PKP, migrating an existing vault onto Lit's future PQ-rooted KMS takes **one `rewrap` call inside the TEE**. Unwrap the 32-byte seed from the old PKP, re-wrap it under the new PQ-rooted key, and delete the old `wrappedSeed`. **Terabytes of previously published ciphertexts keep decrypting without re-encrypting a single byte.**

(And if you want to prototype hash-based signatures inside a Lit Action today, `@noble/post-quantum@0.7.1/slh-dsa.js/+esm` — NIST FIPS 205 SPHINCS+ — already runs out of the box in Chipotle's Deno runtime.)

---

## Try It Now

Everything is live on Lit Chipotle today with zero protocol changes:

- **Documentation:** [Post-Quantum Encryption on Lit](/lit-actions/post-quantum-encryption) — full threat model, root-of-trust comparison, and operational checklist.
- **Runnable Example:** [`examples/post-quantum-encryption/`](https://github.com/LIT-Protocol/chipotle/tree/main/examples/post-quantum-encryption) — includes `action/pqVault.js` (unified `pkp-only` + optional `split` mode, `keygen` / `decrypt` / `rewrap`), offline client-side X-Wing encryption (`client/pqCrypto.js`), an offline test suite (`npm test`, no API key required), and live Chipotle scripts.
