# Agent Context: lit-agent-keychain

Rust storage/sponsorship API plus a React client, agent SDK and bundled Lit Actions.
See README.md and SECURITY.md for the protocol and its explicit trust boundary.

## Tools

- Rust 1.91: run Cargo here, never from the monorepo root.
- JS/TS: `npm ci`, `npm run build`, `npm test` here. This is its own npm workspace;
  the unrelated repo e2e suite still uses pnpm.
- Run `npm run build:actions` before Cargo: Rust includes the exact generated action
  templates. The browser and Rust must generate byte-identical sources/CIDs.

## Invariants

- No protected plaintext or owner/agent/session private keys in the DB, telemetry,
  API responses or action logs. Master/bootstrap keys never reach clients. Per-vault
  execution-only usage keys are deliberately returned to owners/agents and stored
  encrypted with a separate vault-bound AEAD key. They provide billing, not authority.
- Free is 5 stored secrets; Standard is $10/month for 1,000. Rotations consume no extra slot.
  Owners may delete a secret at any time: registry entry, policies and all ciphertext go
  in one transaction, the slot is freed and the execution grant is retired. Never
  restrict deletion to a plan or retain ciphertext the owner asked to remove.
  Custom plans require explicit operator settings. No automatic overage charges.
  Direct Chipotle usage has no hard per-user spending cap (accepted launch limit).
- Owner verification is pinned in an immutable authorization action. Receipts bind
  exact canonical objects. Secret actions pin that authority CID and release mode.
- The DB selects policy freshness. Operator rollback to old valid permissions is
  explicitly accepted; signatures/revision counters do not prevent it.
- Browser/SDK public-key bootstrap goes directly to a configured trusted Lit origin.
  Never trust a Keychain-supplied replacement public key or Lit endpoint.
- Keep all executable action dependencies in the bundle. Never fetch/import mutable
  executable code. Never expose an arbitrary signing, key-export or decryption op.
- "Use inside Lit" actions come from the pinned `@lit-protocol/agent-keychain-library`
  package (public repo LIT-Protocol/agent-keychain-library; `actions/<id>/` manifest +
  code) and have no export path, even for the owner. The harness in
  `actions/secret-common.ts` enforces the manifest: credential pattern, HTTPS host
  allowlist, input/output shapes, request budget and size caps. Action code may import
  only the library's `lib.ts`. Never reflect upstream strings/errors. Bump the pin with
  `npm run library:pin <sha>` (tarball URL + integrity in the lockfile; CI needs no git
  or npm credentials), then `--update-lock` and review that only new hashes appear.
- `actions/catalog.lock.json` pins every template's SHA-256 (authority included) and
  lists every released hash per template in release order. The archive directory
  must match that list exactly; never add, remove or reorder entries by hand.
  `npm run build:actions` fails on drift; pass `--update-lock` only for an intended,
  reviewed release. Never delete a catalog id; set `deprecated: true` instead.
- No operator grants, setup bearer authority, managed PKP vaults, or permissive
  default agents. New secrets start with an empty allowlist.
- Owner sign-in proofs expire; owner credential membership is independent and can
  be indefinite. Agent access policies carry a signed expiry the owner chooses (30
  days by default, any length, or `expiresAt: null` for none); never reintroduce a
  server- or action-side maximum.
- Every successful mutation commits its audit entry in the same transaction.
  Bootstrap execution counters are atomic and enforced before sponsored login calls.
- Preserve deployed action releases byte for byte: `actions/archive/` is append-only
  and every version is compiled into the server. Source/dependency changes alter
  CIDs/keys and are an explicit `--update-lock` release; the archive, per-vault
  authority records and selection of the credentials signing release keep existing
  vaults working. Validate current-owner authorization for every release.
  Secret mutations require sessions issued through credentials-gated login; preserve
  this invariant in every session issuance path (including 2FA). Never
  delete or edit an archived template.

- Agents receive secrets only from vaults they name (`allowedVaultIds`); never
  return grants for a vault the request did not list, and never treat a missing
  list as "all vaults". `keychain run` never overwrites a set variable and never
  fills a loader/proxy/endpoint variable from a secret's own name.
- Vault deletion requires a fresh operation-bound owner approval (plus a
  two-factor code when enabled) and leaves the tombstone that sign-in and
  restore check. Never make deletion a session-only call.
- Take a remote-work slot (`db::admit`) only after the caller's rate limit and
  request validation, and never run the worker or webhooks in the owner class.

## Required validation

`npm run build`, `npm test`, browser tests, Rust tests, `cargo fmt --check`, and
`cargo clippy --all-targets -- -D warnings`. Run Postgres integration and the actual
Deno runtime fixture when changing authorization/encryption. Document which platform
boundaries were simulated; do not claim a live TEE test from a local key fixture.
