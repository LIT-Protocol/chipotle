use crate::utils::generate_lit_action_derivation_path;
use alloy::primitives::keccak256;
use tracing::instrument;
pub mod amd_collateral;
pub mod attestation_v2;
pub mod attestation_v3;
mod dstack;
pub mod endpoints;

/// Get the client key for a given derivation path.
pub async fn get_client_key(derivation_path: &str) -> Result<[u8; 32], String> {
    let path = format!("v1/{}", derivation_path);
    let purpose = "client";
    get_key(path.as_str(), purpose).await
}

pub async fn get_lit_action_key(ipfs_id: &str) -> Result<[u8; 32], String> {
    let ipfs_with_prefix = format!("lit_action_{}", ipfs_id);
    let derivation_path = generate_lit_action_derivation_path(ipfs_with_prefix.as_str());
    let path = format!("v1/{}", derivation_path);
    let purpose = "lit_action";
    get_key(path.as_str(), purpose).await
}

pub use dstack::GetSecretError;

/// The dstack socket this build talks to, for tests that run only when a
/// TEE or a simulator is present.
#[cfg(test)]
pub(crate) fn dstack_socket_path() -> String {
    dstack::resolve_socket_path()
}

/// The dstack `GetSecret` domain reserved for `Lit.Actions.deriveSecret`.
/// Nothing else may ask dstack for a secret under this domain: every derived
/// secret of every action descends from it.
const DERIVE_SECRET_DOMAIN: &str = "lit/deriveSecret/v1";

/// The root `Lit.Actions.deriveSecret` expands from, and the dstack key
/// epochs it belongs to.
pub struct DeriveSecretRoot {
    pub root: zeroize::Zeroizing<[u8; 32]>,
    pub root_epoch: u32,
    pub app_epoch: u32,
}

/// Get the `deriveSecret` root under the given dstack key epochs, or the
/// current ones when unset.
///
/// Unlike the keys above this is not a `GetKey` key. It has no public key and
/// no signature chain, and dstack refuses to derive it unless the key root is
/// key format v2.
// `err` is omitted: the caller reports the failure back to the action.
#[instrument(name = "dstack::v1::get_derive_secret_root", level = "debug", skip_all)]
pub async fn get_derive_secret_root(
    root_epoch: Option<u32>,
    app_epoch: Option<u32>,
) -> Result<DeriveSecretRoot, GetSecretError> {
    derive_secret_root(dstack::get_secret(DERIVE_SECRET_DOMAIN, 32, root_epoch, app_epoch).await?)
}

/// `get_derive_secret_root` against the dstack agent at `socket_path`, for
/// tests that start their own simulators.
#[cfg(test)]
pub(crate) async fn get_derive_secret_root_at(
    socket_path: &str,
    root_epoch: Option<u32>,
    app_epoch: Option<u32>,
) -> Result<DeriveSecretRoot, GetSecretError> {
    derive_secret_root(
        dstack::secret_at(socket_path, DERIVE_SECRET_DOMAIN, 32, root_epoch, app_epoch).await?,
    )
}

fn derive_secret_root(secret: dstack::DstackSecret) -> Result<DeriveSecretRoot, GetSecretError> {
    let root: [u8; 32] = secret.secret.as_slice().try_into().map_err(|_| {
        GetSecretError::Failed("the deriveSecret root has the wrong length".to_string())
    })?;
    Ok(DeriveSecretRoot {
        root: zeroize::Zeroizing::new(root),
        root_epoch: secret.root_epoch,
        app_epoch: secret.app_epoch,
    })
}

/// Get the client key for a given payer number.
pub async fn get_lit_payer_key(payer_number: u16) -> Result<[u8; 32], String> {
    let path = format!("v1/payer_{}", payer_number);
    let purpose = "lit_payer";
    get_key(path.as_str(), purpose).await
}

pub async fn get_admin_api_payer_key() -> Result<[u8; 32], String> {
    let path = "v1/admin_api_payer".to_string();
    let purpose = "lit_payer";
    get_key(path.as_str(), purpose).await
}

#[instrument(name = "dstack::v1::get_key", level = "debug", err, skip_all)]
async fn get_key(path: &str, purpose: &str) -> Result<[u8; 32], String> {
    let key_response = dstack::get_key(path, purpose)
        .await
        .map_err(|e| format!("failed to get key: {e}"))?;
    let secret = key_response
        .decode_key()
        .map_err(|e| format!("failed to decode key: {e}"))?;

    if secret.len() != 32 {
        return Err(format!("secret wrong length: {}", secret.len()));
    }

    // While this looks a bit redundant, it's necessary to ensure that more than 1 secret can be exported
    // without compromising the security of the master key(s) used to derive them.
    let secret = keccak256(&secret).0;
    Ok(secret)
}
