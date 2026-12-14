# Agent Context: Backend Services (Rust)

## Purpose
Ops-facing billing service, deployed outside the TEE (Railway). Provides magic-link
auth, the admin credit portal, the LITKEY payment gateway, auto top-up (off-session
card charges when a customer's balance drops below a threshold), enterprise billing,
a gas funder, dashboard password-login auth, and the post-quantum key-envelope store
(`/pq/v1/*`). Source is organized by domain: `auth/`, `auto_topup/`, `billing/`,
`dashboard_auth/`, `enterprise/`, `gas_funder/`, `internal/`, `portal/`, `pq_store/`.
See `plans/lit-payments-app.md` and `plans/auto-top-up.md` for design.

## Stack & Tooling
- Toolchain: Rust 1.91 (required by alloy)
- Key Libraries: Tokio (async), Rocket 0.5 (web), Alloy (Web3 interaction)
- Linting: `cargo clippy`

## Coding Rules
- Error Handling: Do not use `.unwrap()` or `.expect()` in production paths. Use `Result` and propagate errors with `?`.
- Async: Keep blocking operations outside of the Tokio executor threads using `tokio::task::spawn_blocking`.
- Types: Match Solidity types exactly when decoding events (e.g., `U256` mapping).

## Definition of Done
1. Run `cargo clippy --all-targets -- -D warnings` and fix all warnings.
2. Run `cargo fmt --check`.
3. All tests must pass via `cargo test`.
