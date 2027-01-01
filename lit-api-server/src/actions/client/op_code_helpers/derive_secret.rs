//! `Lit.Actions.deriveSecret`: a secret bound to the executing action and a
//! caller-supplied context.
//!
//! ```text
//! root   = dstack GetSecret("lit/deriveSecret/v1", 32 bytes, key epochs)
//! secret = HKDF-SHA256(ikm = root, salt = "lit/deriveSecret/v1",
//!                      info = LP(cid) || LP(context) || U32BE(length), L = length)
//! ```
//!
//! `LP(x)` is the byte length of `x` as a 4-byte big-endian integer, then `x`.
//! The construction is versioned by its salt. Changing any part of it changes
//! every secret a deployed action has derived, so a change needs a new version,
//! not an edit.

use crate::dstack::v1::{DeriveSecretRoot, GetSecretError, get_derive_secret_root};
use anyhow::{Result, anyhow, bail};
use hkdf::Hkdf;
use lit_actions_grpc::proto::{
    DERIVE_SECRET_MAX_CONTEXT_LENGTH, DERIVE_SECRET_MAX_LENGTH, DERIVE_SECRET_MIN_LENGTH,
};
use sha2::Sha256;
use tracing::instrument;
use zeroize::Zeroizing;

/// HKDF salt, and the version of the construction.
const SALT: &[u8] = b"lit/deriveSecret/v1";

/// A derived secret and the dstack key epochs it belongs to.
///
/// The root and the secret are wiped when dropped. That is best effort: the
/// copy that travels back to the action in the op response is not.
pub struct DerivedSecret {
    pub secret: Zeroizing<Vec<u8>>,
    pub root_epoch: u32,
    pub app_epoch: u32,
}

/// Derive the secret of `(ipfs_id, context, length)`.
///
/// `ipfs_id` must be the CID of the action that is executing, taken from the
/// execution and never from the action's arguments: it is what keeps one
/// action from deriving another's secrets. `context` separates secrets within
/// one action and authorizes nothing.
// NOTE: `context` is chosen by the action and may itself be sensitive, so it
// is not recorded; `ipfs_id` is the action's own CID. `err` is omitted because
// the caller reports the failure back to the action.
#[instrument(name = "op::derive_secret", level = "debug", skip_all, fields(ipfs_id = ipfs_id))]
pub async fn derive_secret(
    ipfs_id: &str,
    context: &[u8],
    length: u32,
    root_epoch: Option<u32>,
    app_epoch: Option<u32>,
) -> Result<DerivedSecret> {
    validate(ipfs_id, context, length)?;
    let root = get_derive_secret_root(root_epoch, app_epoch).await;
    from_root(root, ipfs_id, context, length)
}

/// `derive_secret` against the dstack agent at `socket_path`, for tests that
/// start their own simulators. Everything but the socket lookup is shared.
#[cfg(test)]
async fn derive_secret_at(
    socket_path: &str,
    ipfs_id: &str,
    context: &[u8],
    length: u32,
    root_epoch: Option<u32>,
    app_epoch: Option<u32>,
) -> Result<DerivedSecret> {
    validate(ipfs_id, context, length)?;
    let root =
        crate::dstack::v1::get_derive_secret_root_at(socket_path, root_epoch, app_epoch).await;
    from_root(root, ipfs_id, context, length)
}

/// Turn dstack's answer into the action's secret, or into an error the action
/// can act on: "not available" means stop, on this deployment or under the
/// epochs it named, and anything else may be retried.
fn from_root(
    root: Result<DeriveSecretRoot, GetSecretError>,
    ipfs_id: &str,
    context: &[u8],
    length: u32,
) -> Result<DerivedSecret> {
    let root = root.map_err(|e| match e {
        GetSecretError::Unavailable(reason) => {
            anyhow!("deriveSecret is not available on this deployment: {reason}")
        }
        GetSecretError::UnavailableAtEpoch(reason) => {
            anyhow!("deriveSecret is not available under the requested key epochs: {reason}")
        }
        GetSecretError::Failed(reason) => anyhow!("Unable to derive secret: {reason}"),
    })?;
    Ok(DerivedSecret {
        secret: expand(&root.root, ipfs_id, context, length)?,
        root_epoch: root.root_epoch,
        app_epoch: root.app_epoch,
    })
}

/// Reject, never truncate or coerce. The runtime checks the same limits
/// before the op is sent; this is the check that counts.
fn validate(ipfs_id: &str, context: &[u8], length: u32) -> Result<()> {
    if ipfs_id.is_empty() {
        bail!("deriveSecret needs the CID of the executing action");
    }
    if !(DERIVE_SECRET_MIN_LENGTH..=DERIVE_SECRET_MAX_LENGTH).contains(&length) {
        bail!(
            "length must be between {DERIVE_SECRET_MIN_LENGTH} and {DERIVE_SECRET_MAX_LENGTH} bytes"
        );
    }
    if context.len() > DERIVE_SECRET_MAX_CONTEXT_LENGTH {
        bail!("context must be at most {DERIVE_SECRET_MAX_CONTEXT_LENGTH} bytes");
    }
    Ok(())
}

/// The HKDF step. `length` is part of `info` because HKDF output is a stream:
/// without it a shorter secret would be the beginning of a longer one.
fn expand(
    root: &[u8; 32],
    ipfs_id: &str,
    context: &[u8],
    length: u32,
) -> Result<Zeroizing<Vec<u8>>> {
    let mut info = Vec::with_capacity(12 + ipfs_id.len() + context.len());
    for field in [ipfs_id.as_bytes(), context] {
        let field_length =
            u32::try_from(field.len()).map_err(|_| anyhow!("field is too long to encode"))?;
        info.extend_from_slice(&field_length.to_be_bytes());
        info.extend_from_slice(field);
    }
    info.extend_from_slice(&length.to_be_bytes());

    let mut secret = Zeroizing::new(vec![0u8; length as usize]);
    Hkdf::<Sha256>::new(Some(SALT), root)
        .expand(&info, &mut secret)
        .map_err(|_| anyhow!("Unable to derive secret"))?;
    Ok(secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: [u8; 32] = [
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
        25, 26, 27, 28, 29, 30, 31,
    ];
    const CID_A: &str = "QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG";
    const CID_B: &str = "QmT78zSuBmuS4z925WZfrqQ1qHaJ56DQaTfyMUF7F8ff5o";

    fn derive(cid: &str, context: &[u8], length: u32) -> String {
        hex::encode(expand(&ROOT, cid, context, length).unwrap().as_slice())
    }

    /// Committed vectors, recomputed with an independent HKDF implementation.
    /// These bytes are what deployed actions derive: fix the derivation, do
    /// not update a vector.
    #[test]
    fn derives_the_committed_vectors() {
        let vectors: [(&str, &[u8], u32, &str); 6] = [
            (
                CID_A,
                b"vault-wrap/v1",
                32,
                "ce861365b46f5c95f67c12f2456a89e9101c015ca9e574a256c83afbba2ae793",
            ),
            (
                CID_A,
                b"vault-wrap/v1",
                16,
                "a79669c2c1be547bd918a92bd802c144",
            ),
            (
                CID_A,
                b"vault-wrap/v1",
                64,
                "562e226bba184567adc4691464125090a744a089b1c64f6891a9535ce3414278\
                 f755ff2e155878271a5ed4f99ed69c8de8355254f305a3fc38eefbf6f34ce508",
            ),
            (
                CID_A,
                b"",
                32,
                "e4a56fce9ad87f6b128f08ee145eae04e5f845761bac320e8522febae54345d7",
            ),
            (
                CID_A,
                b"vault-wrap/v2",
                32,
                "91fb80960450ea9d3c07e291c0a54d1a93f4a725ae09baa28ff32d3f792641ab",
            ),
            (
                CID_B,
                b"vault-wrap/v1",
                32,
                "0d30b70c68232b708f1eb72aebe6391beb58d4dea546956e62b16d006fdce281",
            ),
        ];
        for (cid, context, length, expected) in vectors {
            assert_eq!(
                derive(cid, context, length),
                expected,
                "({cid}, {context:?}, {length})"
            );
        }
    }

    #[test]
    fn a_shorter_secret_is_not_a_prefix_of_a_longer_one() {
        let short = derive(CID_A, b"vault-wrap/v1", 16);
        let long = derive(CID_A, b"vault-wrap/v1", 32);
        assert!(!long.starts_with(&short));
    }

    /// Without length prefixes, moving a byte from the CID to the context
    /// would give the same `info`, and one action could derive another's
    /// secret.
    #[test]
    fn the_cid_and_the_context_cannot_trade_bytes() {
        assert_ne!(derive("Qmab", b"c", 32), derive("Qma", b"bc", 32));
        assert_ne!(derive("Qmab", b"", 32), derive("Qma", b"b", 32));
    }

    /// The three ways dstack gives no secret reach the action in words that
    /// tell it what to do: stop, stop for these epochs, or try again.
    #[test]
    fn each_refusal_tells_the_action_what_to_do() {
        let message = |error| {
            from_root(Err(error), CID_A, b"c", 32)
                .err()
                .unwrap()
                .to_string()
        };
        assert_eq!(
            message(GetSecretError::Unavailable("no seed".to_string())),
            "deriveSecret is not available on this deployment: no seed"
        );
        assert_eq!(
            message(GetSecretError::UnavailableAtEpoch("no seed".to_string())),
            "deriveSecret is not available under the requested key epochs: no seed"
        );
        assert_eq!(
            message(GetSecretError::Failed("no answer".to_string())),
            "Unable to derive secret: no answer"
        );
    }

    #[test]
    fn rejects_what_the_runtime_would_reject() {
        let ok = vec![0u8; DERIVE_SECRET_MAX_CONTEXT_LENGTH];
        assert!(validate(CID_A, &ok, 16).is_ok());
        assert!(validate(CID_A, &ok, 64).is_ok());
        for length in [0, 15, 65, u32::MAX] {
            let err = validate(CID_A, b"c", length).unwrap_err();
            assert_eq!(err.to_string(), "length must be between 16 and 64 bytes");
        }
        let too_long = vec![0u8; DERIVE_SECRET_MAX_CONTEXT_LENGTH + 1];
        assert_eq!(
            validate(CID_A, &too_long, 32).unwrap_err().to_string(),
            "context must be at most 1024 bytes"
        );
    }

    /// The whole path against a dstack socket when one is present (TEE or
    /// simulator); a no-op otherwise. An agent with an app key seed serves a
    /// stable secret per `(cid, context)`; one without refuses, and the action
    /// must be told so in words it can act on.
    #[tokio::test]
    async fn derives_against_dstack_when_a_socket_is_available() {
        if !std::path::Path::new(&crate::dstack::v1::dstack_socket_path()).exists() {
            return;
        }
        match derive_secret(CID_A, b"vault-wrap/v1", 32, None, None).await {
            Ok(first) => {
                println!(
                    "derived under epochs {}/{}",
                    first.root_epoch, first.app_epoch
                );
                assert_eq!(first.secret.len(), 32);
                let epochs = (Some(first.root_epoch), Some(first.app_epoch));
                let again = derive_secret(CID_A, b"vault-wrap/v1", 32, epochs.0, epochs.1)
                    .await
                    .unwrap();
                assert_eq!(again.secret, first.secret);
                for (cid, context) in [(CID_B, &b"vault-wrap/v1"[..]), (CID_A, b"vault-wrap/v2")] {
                    let other = derive_secret(cid, context, 32, None, None).await.unwrap();
                    assert_ne!(other.secret, first.secret);
                }
            }
            Err(e) => {
                println!("{e}");
                assert!(
                    e.to_string()
                        .starts_with("deriveSecret is not available on this deployment: "),
                    "{e}"
                );
            }
        }
    }

    /// Held by every test that starts simulators: they share the simulator
    /// directory and its socket names, so two of them cannot run at once.
    static SIMULATORS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// One dstack simulator process, started from a config in the simulator
    /// directory and killed when dropped.
    struct Simulator {
        child: std::process::Child,
        sockets: Vec<std::path::PathBuf>,
        socket: String,
    }

    impl Simulator {
        /// `suffix` is "" for the default simulator, whose keys have no app
        /// key seed, and "-v2" for the one that has a seed.
        async fn start(dir: &std::path::Path, suffix: &str) -> Self {
            let sockets: Vec<_> = ["dstack", "tappd", "guest", "external"]
                .iter()
                .map(|name| dir.join(format!("{name}{suffix}.sock")))
                .collect();
            for socket in &sockets {
                let _ = std::fs::remove_file(socket);
            }
            let child = std::process::Command::new(dir.join("dstack-simulator"))
                .args(["-c", &format!("dstack{suffix}.toml")])
                .current_dir(dir)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("DSTACK_SIMULATOR_DIR must hold a built dstack-simulator");
            let simulator = Self {
                child,
                socket: sockets[0].to_string_lossy().into_owned(),
                sockets,
            };
            for _ in 0..200 {
                if std::os::unix::net::UnixStream::connect(&simulator.socket).is_ok() {
                    return simulator;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            panic!("the simulator did not open {}", simulator.socket);
        }
    }

    impl Drop for Simulator {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            for socket in &self.sockets {
                let _ = std::fs::remove_file(socket);
            }
        }
    }

    /// The whole path against real dstack simulators, with nothing skipped
    /// and no outcome but the expected one accepted. It starts the simulators
    /// itself, so it must not run next to another user of the same directory.
    ///
    /// ```text
    /// DSTACK_SIMULATOR_DIR=<dstack checkout>/sdk/simulator \
    ///     cargo test --lib -- --ignored derive_secret_end_to_end
    /// ```
    ///
    /// The simulator has no KMS, so it cannot serve an older epoch. That an
    /// explicit old epoch returns the old secret is tested in dstack, where it
    /// is implemented; that this server forwards the epochs and checks the
    /// ones in the answer is tested in `dstack::v1`.
    #[tokio::test]
    #[ignore = "needs DSTACK_SIMULATOR_DIR with a dstack simulator that serves GetSecret"]
    async fn derive_secret_end_to_end_against_dstack_simulators() {
        let _simulators = SIMULATORS.lock().await;
        let dir = std::path::PathBuf::from(
            std::env::var("DSTACK_SIMULATOR_DIR")
                .expect("set DSTACK_SIMULATOR_DIR to <dstack checkout>/sdk/simulator"),
        );
        const CONTEXT: &[u8] = b"vault-wrap/v1";

        // A root of key format v2: the simulator with an app key seed.
        let seeded = Simulator::start(&dir, "-v2").await;
        let first = derive_secret_at(&seeded.socket, CID_A, CONTEXT, 32, None, None)
            .await
            .unwrap();
        assert_eq!(first.secret.len(), 32);
        let epochs = (Some(first.root_epoch), Some(first.app_epoch));

        // Same CID, context and epochs: the same secret, pinned or not.
        for (root, app) in [(None, None), epochs] {
            let again = derive_secret_at(&seeded.socket, CID_A, CONTEXT, 32, root, app)
                .await
                .unwrap();
            assert_eq!(again.secret, first.secret);
            assert_eq!((Some(again.root_epoch), Some(again.app_epoch)), epochs);
        }
        // Another CID, another context, another length: unrelated secrets.
        let other_cid = derive_secret_at(&seeded.socket, CID_B, CONTEXT, 32, None, None)
            .await
            .unwrap();
        assert_ne!(other_cid.secret, first.secret);
        let other_context =
            derive_secret_at(&seeded.socket, CID_A, b"vault-wrap/v2", 32, None, None)
                .await
                .unwrap();
        assert_ne!(other_context.secret, first.secret);
        let shorter = derive_secret_at(&seeded.socket, CID_A, CONTEXT, 16, None, None)
            .await
            .unwrap();
        assert!(!first.secret.starts_with(&shorter.secret));
        // The simulator is at epoch zero, so pinning its epochs names zero
        // explicitly: zero is an epoch, not "unset".
        assert_eq!(epochs, (Some(0), Some(0)));
        // An epoch the agent does not have is an error, never another
        // epoch's secret.
        for (root, app) in [
            (Some(first.root_epoch + 1), None),
            (None, Some(first.app_epoch + 1)),
        ] {
            let err = derive_secret_at(&seeded.socket, CID_A, CONTEXT, 32, root, app)
                .await
                .err()
                .expect("a future epoch must be refused");
            assert!(
                err.to_string().starts_with("Unable to derive secret: "),
                "{err}"
            );
        }

        // After a restart: the same secret.
        drop(seeded);
        let seeded = Simulator::start(&dir, "-v2").await;
        let restarted = derive_secret_at(&seeded.socket, CID_A, CONTEXT, 32, epochs.0, epochs.1)
            .await
            .unwrap();
        assert_eq!(restarted.secret, first.secret);
        drop(seeded);

        // A root without an app key seed: refused, and said so.
        let unseeded = Simulator::start(&dir, "").await;
        let err = derive_secret_at(&unseeded.socket, CID_A, CONTEXT, 32, None, None)
            .await
            .err()
            .expect("a root without a seed must be refused");
        assert!(
            err.to_string()
                .starts_with("deriveSecret is not available on this deployment: "),
            "{err}"
        );
    }

    /// A child process that is killed when dropped.
    struct Killed(std::process::Child);

    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Point `link` at `target`, replacing what it pointed at before.
    fn point_at(link: &std::path::Path, target: &str) {
        let _ = std::fs::remove_file(link);
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    /// The ways a secret could show up in a log line: as hex in either case,
    /// as base64, as the list of numbers that `{:?}` prints for a `Vec<u8>`,
    /// and as the escaped byte string that `{:?}` prints for `bytes::Bytes`.
    /// The last two are checked by their first eight bytes.
    ///
    /// This is a list of encodings, not a proof: a secret inside a larger
    /// encoded message, say a base64 of the whole gRPC frame, is not found.
    fn renderings(secret: &[u8]) -> [String; 5] {
        let start = &secret[..8];
        let numbers: Vec<String> = start.iter().map(u8::to_string).collect();
        let escaped: String = start
            .iter()
            .map(|&byte| match byte {
                b'\n' => "\\n".to_string(),
                b'\r' => "\\r".to_string(),
                b'\t' => "\\t".to_string(),
                b'\\' => "\\\\".to_string(),
                b'"' => "\\\"".to_string(),
                0 => "\\0".to_string(),
                0x20..=0x7e => char::from(byte).to_string(),
                _ => format!("\\x{byte:02x}"),
            })
            .collect();
        [
            hex::encode(secret),
            hex::encode_upper(secret),
            base64_light::base64_encode_bytes(secret)
                .trim_end_matches('=')
                .to_string(),
            numbers.join(", "),
            escaped,
        ]
    }

    /// The renderings are what the log checks stand on, so they are pinned.
    #[test]
    fn renderings_cover_the_usual_encodings_of_bytes() {
        let secret = [0xab, 0x00, b'a', b'"', b'\\', b'\n', 0x7f, 0xff, 0x01];
        assert_eq!(
            renderings(&secret),
            [
                "ab0061225c0a7fff01",
                "AB0061225C0A7FFF01",
                "qwBhIlwKf/8B",
                "171, 0, 97, 34, 92, 10, 127, 255",
                r#"\xab\0a\"\\\n\x7f\xff"#,
            ]
        );
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::Digest as _;
        hex::encode(Sha256::digest(bytes))
    }

    /// Derives in every way the test compares, and reports SHA-256 digests,
    /// never a secret: the response is the action's own output, and it must be
    /// safe to find in a log.
    const DERIVING_ACTION: &str = r#"
        async function main() {
            const enc = (text) => new TextEncoder().encode(text);
            const digest = async (bytes) => Array.from(
                new Uint8Array(await crypto.subtle.digest("SHA-256", bytes)),
                (byte) => byte.toString(16).padStart(2, "0"),
            ).join("");
            const context = enc("vault-wrap/v1");

            const first = await Lit.Actions.deriveSecret({ context, length: 32 });
            const pinned = await Lit.Actions.deriveSecret({
                context, length: 32, rootEpoch: first.rootEpoch, appEpoch: first.appEpoch,
            });
            const otherContext = await Lit.Actions.deriveSecret({
                context: enc("vault-wrap/v2"), length: 32,
            });
            const shorter = await Lit.Actions.deriveSecret({ context, length: 16 });
            // The API takes no CID. One that is passed anyway changes nothing.
            const smuggledCid = await Lit.Actions.deriveSecret({
                context, length: 32, ipfsId: OTHER_CID, cid: OTHER_CID,
            });
            let unavailableEpoch = "derived";
            try {
                await Lit.Actions.deriveSecret({
                    context, length: 32, rootEpoch: first.rootEpoch + 1,
                });
            } catch (e) {
                unavailableEpoch = String(e);
            }
            Lit.Actions.setResponse({ response: {
                isBytes: first.secret instanceof Uint8Array,
                rootEpoch: first.rootEpoch,
                appEpoch: first.appEpoch,
                first: await digest(first.secret),
                pinned: await digest(pinned.secret),
                otherContext: await digest(otherContext.secret),
                shorter: await digest(shorter.secret),
                shorterIsAPrefix: shorter.secret.every((byte, i) => byte === first.secret[i]),
                smuggledCid: await digest(smuggledCid.secret),
                unavailableEpoch,
            }});
        }
    "#;

    /// Calls `deriveSecret` three times and reports how the third one ended.
    const THREE_CALLS_ACTION: &str = r#"
        async function main() {
            const context = new TextEncoder().encode("vault-wrap/v1");
            await Lit.Actions.deriveSecret({ context, length: 32 });
            await Lit.Actions.deriveSecret({ context, length: 32 });
            let third = "derived";
            try {
                await Lit.Actions.deriveSecret({ context, length: 32 });
            } catch (e) {
                third = String(e);
            }
            Lit.Actions.setResponse({ response: { third } });
        }
    "#;

    /// Reports how one call ended, and whether anything came back.
    const ONE_CALL_ACTION: &str = r#"
        async function main() {
            let outcome = "derived";
            let gotSomething = false;
            try {
                const derived = await Lit.Actions.deriveSecret({
                    context: new TextEncoder().encode("vault-wrap/v1"), length: 32,
                });
                gotSomething = derived !== undefined;
            } catch (e) {
                outcome = String(e);
            }
            Lit.Actions.setResponse({ response: { outcome, gotSomething } });
        }
    "#;

    /// A real action, run by the real lit-actions server, deriving through
    /// this server's op handler from a real dstack simulator: the JS API, the
    /// op binding, gRPC in both directions, `handle_op`, the HKDF step and
    /// dstack `GetSecret`. Nothing is mocked and nothing is skipped.
    ///
    /// ```text
    /// cargo build -p lit_actions --manifest-path ../lit-actions/Cargo.toml
    /// DSTACK_SIMULATOR_DIR=<dstack checkout>/sdk/simulator \
    /// LIT_ACTIONS_SERVER_BIN=<this checkout>/lit-actions/target/debug/lit_actions \
    /// DSTACK_SOCKET=/tmp/lit-derive-secret-e2e.sock \
    ///     cargo test --lib -- --ignored lit_action_derives_secrets_through_the_runtime
    /// ```
    ///
    /// The op handler finds dstack through `DSTACK_SOCKET`, as a deployment
    /// does. The variable must name a path where no socket is: the test makes
    /// it a symlink to the simulator it is testing against.
    ///
    /// Run it filtered, as above, and not with `--include-ignored`. It
    /// repoints `DSTACK_SOCKET` and restarts simulators as it goes, and the
    /// tests that use a dstack socket when one is present read the same path:
    /// run next to this one they would see the agent change or vanish.
    #[tokio::test]
    #[ignore = "needs DSTACK_SIMULATOR_DIR, LIT_ACTIONS_SERVER_BIN and DSTACK_SOCKET"]
    async fn lit_action_derives_secrets_through_the_runtime() {
        use crate::actions::client::ClientBuilder;
        use crate::observability::log_capture::CapturedLogs;

        let _simulators = SIMULATORS.lock().await;
        let dir = std::path::PathBuf::from(
            std::env::var("DSTACK_SIMULATOR_DIR")
                .expect("set DSTACK_SIMULATOR_DIR to <dstack checkout>/sdk/simulator"),
        );
        let server_bin = std::env::var("LIT_ACTIONS_SERVER_BIN")
            .expect("set LIT_ACTIONS_SERVER_BIN to a built lit_actions binary");
        let link = std::path::PathBuf::from(
            std::env::var("DSTACK_SOCKET").expect("set DSTACK_SOCKET to a path that is free"),
        );
        assert_eq!(
            crate::dstack::v1::dstack_socket_path(),
            link.to_string_lossy(),
            "this build does not take its dstack socket from DSTACK_SOCKET"
        );
        match std::fs::symlink_metadata(&link) {
            Ok(leftover) if leftover.file_type().is_symlink() => {}
            Ok(_) => panic!("DSTACK_SOCKET must not name an existing socket or file"),
            Err(_) => {}
        }

        // The runtime: the real server binary, logging everything it can.
        let runtime_socket =
            std::env::temp_dir().join(format!("la-e2e-{}.sock", std::process::id()));
        let runtime_log = std::env::temp_dir().join(format!("la-e2e-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&runtime_socket);
        let log_file = std::fs::File::create(&runtime_log).unwrap();
        let _runtime = Killed(
            std::process::Command::new(&server_bin)
                .arg("--socket")
                .arg(&runtime_socket)
                .env("RUST_LOG", "trace")
                .stdout(log_file.try_clone().unwrap())
                .stderr(log_file)
                .spawn()
                .expect("LIT_ACTIONS_SERVER_BIN must be a built lit_actions binary"),
        );
        for attempt in 0.. {
            if std::os::unix::net::UnixStream::connect(&runtime_socket).is_ok() {
                break;
            }
            assert!(attempt < 300, "lit_actions did not open its socket");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let client = |cid: &str, key_limit: u32| {
            ClientBuilder::default()
                .socket_path(runtime_socket.clone())
                .ipfs_id(cid)
                .max_get_keys_count(key_limit)
                .max_retries(0)
                .build()
                .unwrap()
        };
        let run = async |cid: &str, key_limit: u32, code: &str| -> serde_json::Value {
            let state = client(cid, key_limit)
                .execute_js(code.replace("OTHER_CID", &format!("{CID_B:?}")).as_str())
                .await
                .unwrap();
            serde_json::from_str(&state.response).unwrap()
        };

        // A root of key format v2: the simulator with an app key seed.
        let seeded = Simulator::start(&dir, "-v2").await;
        point_at(&link, &seeded.socket);
        // What the action must get, derived without the runtime.
        const CONTEXT: &[u8] = b"vault-wrap/v1";
        let expect = async |cid: &str, context: &[u8], length: u32| {
            derive_secret_at(&seeded.socket, cid, context, length, None, None)
                .await
                .unwrap()
        };
        let first = expect(CID_A, CONTEXT, 32).await;
        let other_context = expect(CID_A, b"vault-wrap/v2", 32).await;
        let shorter = expect(CID_A, CONTEXT, 16).await;
        let other_cid = expect(CID_B, CONTEXT, 32).await;

        let (server_logs, guard) = CapturedLogs::start();
        let action = run(CID_A, 10, DERIVING_ACTION).await;
        assert_eq!(action["isBytes"], true, "{action}");
        // The bytes are the ones the derivation defines for this CID, so the
        // CID reached it from the execution and not from the action.
        assert_eq!(action["first"], sha256_hex(&first.secret), "{action}");
        assert_eq!(action["smuggledCid"], action["first"], "{action}");
        // Same CID, context, length and epochs: the same secret. The
        // simulator is at epoch zero, so the pinned call names zero.
        assert_eq!(action["pinned"], action["first"], "{action}");
        assert_eq!((first.root_epoch, first.app_epoch), (0, 0));
        assert_eq!(action["rootEpoch"], 0, "{action}");
        assert_eq!(action["appEpoch"], 0, "{action}");
        // Another context, another length: unrelated secrets.
        assert_eq!(
            action["otherContext"],
            sha256_hex(&other_context.secret),
            "{action}"
        );
        assert_ne!(action["otherContext"], action["first"], "{action}");
        assert_eq!(action["shorter"], sha256_hex(&shorter.secret), "{action}");
        assert_eq!(action["shorterIsAPrefix"], false, "{action}");
        // An epoch the agent does not have: an error the action can catch.
        let unavailable = action["unavailableEpoch"].as_str().unwrap();
        assert!(
            unavailable.contains("Unable to derive secret: "),
            "{unavailable}"
        );

        // Another action, the same code and context: another secret.
        let other_action = run(CID_B, 10, DERIVING_ACTION).await;
        assert_eq!(
            other_action["first"],
            sha256_hex(&other_cid.secret),
            "{other_action}"
        );
        assert_ne!(other_action["first"], action["first"]);

        // The key-operation limit counts `deriveSecret`.
        let limited = run(CID_A, 2, THREE_CALLS_ACTION).await;
        let third = limited["third"].as_str().unwrap();
        assert!(
            third.contains("more than 2 key operations per session"),
            "{third}"
        );

        // After the agent restarts: the same secret.
        drop(seeded);
        let seeded = Simulator::start(&dir, "-v2").await;
        point_at(&link, &seeded.socket);
        let restarted = run(CID_A, 10, DERIVING_ACTION).await;
        assert_eq!(restarted["first"], action["first"], "{restarted}");
        drop(seeded);

        // A root without an app key seed: the action is told so, and gets
        // nothing, from an EC key or otherwise.
        let unseeded = Simulator::start(&dir, "").await;
        point_at(&link, &unseeded.socket);
        let refused = run(CID_A, 10, ONE_CALL_ACTION).await;
        let outcome = refused["outcome"].as_str().unwrap();
        assert!(
            outcome.contains("deriveSecret is not available on this deployment: "),
            "{outcome}"
        );
        assert_eq!(refused["gotSomething"], false, "{refused}");
        drop(unseeded);
        drop(guard);
        let _ = std::fs::remove_file(&link);

        // Neither side logged a secret, at any level. Both logs did see the
        // runs, so an empty capture cannot pass for a clean one.
        let server_logs = server_logs.text();
        let runtime_logs = std::fs::read_to_string(&runtime_log).unwrap();
        assert!(server_logs.contains("op::derive_secret"), "{server_logs}");
        assert!(
            runtime_logs.contains("ExecutionRequest") && runtime_logs.contains(CID_A),
            "the runtime log does not show the runs: {runtime_log:?}"
        );
        for secret in [&first, &other_context, &shorter, &other_cid] {
            for rendering in renderings(&secret.secret) {
                assert!(
                    !server_logs.contains(&rendering),
                    "a secret is in the server's logs"
                );
                assert!(
                    !runtime_logs.contains(&rendering),
                    "a secret is in the runtime's logs: {runtime_log:?}"
                );
            }
        }
        let _ = std::fs::remove_file(&runtime_log);
        let _ = std::fs::remove_file(&runtime_socket);
    }

    /// The identity is the CID of the code that runs (see issue 600). An
    /// execution without one has no identity to bind a secret to, so it gets
    /// none, whatever else it supplies.
    #[test]
    fn refuses_an_execution_without_a_cid() {
        assert_eq!(
            validate("", b"vault-wrap/v1", 32).unwrap_err().to_string(),
            "deriveSecret needs the CID of the executing action"
        );
    }
}
