# ref-swap 0.1.3 Rust 1.91 compatibility backport

Upstream: https://github.com/Nitrokey/ref-swap/releases/tag/v0.1.3
Commit: `07d60c73508a1a6d6a89aeaf9e9197f98a36d78c`
Package: https://static.crates.io/crates/ref-swap/ref-swap-0.1.3.crate
Package SHA-256: `2bae17046b1c8a87f555f61804da1775a44b4449c7de6bca0e7485e68e5a145b`
The cached package bytes were checked against the crates.io Cargo index checksum.
Licenses and upstream tests are retained; unrelated upstream GitHub workflows
and CODEOWNERS are omitted.

This replaces vulnerable 0.1.2, addressing
[RUSTSEC-2026-0528](https://rustsec.org/advisories/RUSTSEC-2026-0528.html).
Both reference wrappers retain upstream's invariant
`PhantomData<UnsafeCell<&'a T>>`, and `OptionRefSwap::into_inner` retains its
null check and `Option<&T>` return type. No safety fix was reverted.

The only production-code changes are the two underlying `AtomicPtr::try_update`
calls to `AtomicPtr::fetch_update`; accompanying rustdoc links use the same name.
The public wrapper API is unchanged. `fetch_update` is the existing stable name
for the same compare-exchange retry operation (stable since Rust 1.53); upstream's
new name requires Rust 1.95. This avoids changing the service's Rust 1.91 toolchain.
See [Rust's atomic implementation](https://github.com/rust-lang/rust/blob/1.95.0/library/core/src/sync/atomic.rs).
`rust-1.91.patch` records the complete source diff from the published package,
including an additional compile-fail doctest for optional-reference invariance.

`tests/security.rs` adds null/nonnull extraction and successful/aborted atomic
updates (including transitions to/from null). Its test target is the only manifest
addition. The standalone and application lockfiles select generator 0.8.11 for
Loom tests because 0.8.12 requires Rust 1.95. Run `cargo test --manifest-path vendor/ref-swap/Cargo.toml --locked`
from the repository root with Rust 1.91; this includes upstream compile-fail tests.
Upstream Loom models can also run with `RUSTFLAGS='--cfg loom'` and `--tests`.

Cargo audit does not audit local path package contents against registry advisories.
Therefore a clean audit is **not** evidence that this local patch is safe: review
this narrow diff and upstream security fixes, and run the regression tests in CI.
Reviewed `src/lib.rs` SHA-256:
`ee96d12720b5ee63b53b7add499fe2dd3b68ac20a7a896bdc042dc55a7a12d6c`.
Recompare the published archive and patch whenever updating this vendor directory;
remove the override once the supported toolchain can compile an upstream release.

Validation on Rust 1.91 (2026-11-13): 2 runtime regressions, 5 doctests
(including 3 compile-fail tests), and 3 upstream Loom model tests passed.
The complete Keychain Rust suite, including real PostgreSQL integration tests,
and `cargo clippy --locked --all-targets -- -D warnings` passed. The enabled-graph
advisory check passed; its existing uncompiled optional SQLite/RSA exclusions
are unchanged. This is local-source review and testing, not a registry audit of
the vendored crate or a claim of exhaustive absence of undefined behavior.
