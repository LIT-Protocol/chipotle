# Examples

Full, runnable examples that show Lit Actions wired up to the surrounding
pieces — smart contracts, deploy scripts, off-chain clients — that the
single-snippet examples in [`docs/lit-actions/examples.mdx`](../docs/lit-actions/examples.mdx)
don't cover.

## Lit Actions (direct call)

These call the Lit Action endpoint directly — a caller submits the request and
gets back a signed result.

| Example | What it shows |
| --- | --- |
| [`compliance-transfer-gate`](./compliance-transfer-gate) | An ERC-20 whose every transfer is gated on the Chainalysis on-chain sanctions oracle. The action reads the oracle on Ethereum mainnet and signs an authorization the token contract — on any chain — verifies. Keyless. |
| [`cross-chain-token`](./cross-chain-token) | Burn/mint cross-chain ERC-20. The action observes burn events on one chain (Base Sepolia) and signs the matching mint on another (Arbitrum Sepolia) — permissionless bridging, any chain. Keyless. |
| [`multi-source-price-oracle`](./multi-source-price-oracle) | Spot-price oracle. Fetches from Coinbase, Kraken, and Bitstamp in parallel, takes the median, rejects if the spread is too wide, signs the result for any EVM chain. Keyless. |
| [`prediction-market-oracle`](./prediction-market-oracle) | AI consensus for prediction-market resolution. Polls Perplexity (required, web-grounded) plus OpenAI and Anthropic (optional second opinions); only signs when every configured model agrees. |
| [`private-stablecoin`](./private-stablecoin) | A compliant private stablecoin. Balances and transfers are hidden on-chain (commitment/nullifier notes + encrypted blobs); the Lit Action is the prover that replaces a ZK circuit, with OFAC baked in, KYC at the dollar edge, provable reserves, and warrant-gated selective disclosure. |
| [`lit-solver-vault`](./lit-solver-vault) | Policy-gated key custody for intent-system solvers/fillers. Inventory lives in a vault; the only key that releases a fill is a Lit Action that screens recipient binding, notional cap, allowlist, and a kill switch. The bot can request fills but can't drain the vault, and `exit` always recovers inventory without Lit. Ships a zero-dependency mock demo plus a live **Across** testnet relayer that fills a real Sepolia→Base-Sepolia intent. Keyless. |
| [`lit-solver-vault-cowswap`](./lit-solver-vault-cowswap) | CoW Protocol version of the solver vault. The vault is the allowlisted solver, the Lit Action verifies a trader-signed CoW order and builds the whole `settle()` batch, then signs only that settlement. Runs against a self-deployed real GPv2Settlement on Base Sepolia; measured policy authorization latency is **~361 ms median warm** before the solver submits `settle()`. Keyless. |
| [`action-bound-wallet`](./action-bound-wallet) | A unique, immutable wallet per user — bound to a Lit Action's code with no PKP to mint or contract to deploy. Stamp the user's address into the action template and the CID-derived key gives each user their own wallet; the action gates withdrawals on the owner's signature. Demo: deposit an ERC-20, then withdraw by authing in; a wrong-user attack is refused. Keyless. |
| [`solana-signer`](./solana-signer) | A keyless **Solana** wallet bound to a Lit Action. The action derives an ed25519 Solana keypair from its own CID-bound identity key (the bridge from Lit's secp256k1 identity to Solana's ed25519), inspects the transaction it's asked to sign, and signs only capped `SystemProgram` transfers — fee payer must be its own address. Demo: airdrop devnet SOL, send a transfer, watch an over-cap transfer get refused. Keyless. |
| [`zcash-signer`](./zcash-signer) | A keyless **Zcash** transparent (`t1`) wallet bound to a Lit Action. Zcash transparent addresses are secp256k1/P2PKH — the same curve as Lit's identity key, so no bridge — but signing uses Zcash's **BLAKE2b sighash personalized by the consensus branch ID** (ZIP-243), unlike Bitcoin or EVM. The action builds every output itself (recipient capped, change only ever back to itself), signs, and returns the raw tx. Runs on mainnet (testnet REST infra is dead) via Blockchair; watch an over-cap transfer get refused. Keyless. |
| [`dark-pool`](./dark-pool) | Confidential sealed-bid batch auction. Trader-signed orders are submitted encrypted, stored as ciphertext in Postgres, matched blind inside the TEE at a single uniform clearing price, and settled on-chain — order contents never exist in plaintext outside the enclave. The first example to use encryption + confidential state, not just compute + signing. |
| [`mpc-signing-ecdsa`](./mpc-signing-ecdsa) | A threshold-ECDSA key split between a Lit Action and the user (DKLs23 MPC in WASM): **2-of-3 by default** — Lit + your hot share + a cold recovery share. Lit literally cannot sign without you co-signing, the full key never exists anywhere, and because you hold 2 of 3 you can always recover without Lit. Output is a standard ECDSA signature any EVM contract verifies with `ecrecover`. Covers the **secp256k1-ECDSA** family: every EVM chain, Bitcoin legacy/SegWit, Tron, Cosmos secp256k1. |
| [`mpc-signing-frost`](./mpc-signing-frost) | The **Schnorr/EdDSA** sibling: the same **2-of-3** non-custodial split, but via threshold **FROST** (Lit's Kudelski-audited `lit-frost` + `frost-dkg`, real distributed key generation in WASM). This build signs **Ed25519**, so the group key *is* a **Solana** address — no on-chain program, just sign a transfer. Flip the FROST ciphersuite + rebuild the wasm and the same flow covers **Bitcoin Taproot** (BIP-340), **Zcash** (Sapling/Orchard), **Polkadot/Substrate**, and other Schnorr/EdDSA chains. Atomic single-call signing (no reusable nonce), CID-locked + hash-pinned action, no-Lit hot+cold recovery. Verified on Solana devnet. |
| [`post-quantum-encryption`](./post-quantum-encryption) | **Harvest Now, Decrypt Later (HNDL)**-resistant hybrid encryption (`X-Wing` = `X25519 + ML-KEM-768` + `AES-256-GCM`) with zero Chipotle TEE modifications. Generates a truly random PQ keypair inside the TEE (independent of Lit's EC key hierarchy), wraps its 32-byte seed under a Vault PKP + optional independent 256-bit non-EC secret, POSTs/fetches `wrappedSeed` directly from inside the TEE to `lit-payments` `/pq/v1/*` on Railway (with CID-pinned store origin, single-use tenant grants, optional `fetchSecret`, and locked keys) or local fallback, encrypts 100% client-side, re-seals decrypt responses to an ephemeral PQ key, and supports zero-re-encryption `rewrap`, `rotate_actions`, and `delete`. |

## Lit Triggers (event-driven)

These add the [Lit Triggers](https://triggers.litprotocol.com) service: a
webhook, cron schedule, or EVM chain event fires the action automatically —
no caller. See [`lit-triggers/`](./lit-triggers).

| Example | Trigger | What it shows |
| --- | --- | --- |
| [`lit-triggers/release-attestation`](./lit-triggers/release-attestation) | webhook | Verify a GitHub release webhook (HMAC over the raw body) and anchor the release on-chain via a keyless signer. |
| [`lit-triggers/uptime-insurance`](./lit-triggers/uptime-insurance) | schedule | Parametric insurance: an autonomous ETH payout from a keyless pool when a monitored service is down. |
| [`lit-triggers/chainlink-feed-mirror`](./lit-triggers/chainlink-feed-mirror) | chain_event | Relay a Chainlink price feed to a chain Chainlink doesn't support, with no trusted relayer. |

If you're looking for a one-file recipe (sign a message, decrypt a secret,
fetch a price and sign it), start with the docs page. Examples here are for
flows that need more than one file to actually run.
