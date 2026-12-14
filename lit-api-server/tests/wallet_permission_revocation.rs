//! Exercise the real operation dispatcher and shared permission cache without
//! a chain or TEE. Grants reach the (deliberately uninitialized) derivation
//! client; denials must stop at authorization instead. No key is released.
use alloy::primitives::{Address, U256};
use lit_actions_grpc::proto::{
    AesDecryptRequest, AesEncryptRequest, GetPrivateKeyRequest, UnionResponse,
};
use lit_api_server::accounts::blockchain_cache::{
    self, CachedMeta, CachedPermission, GrantDeadline, UseWalletKey,
};
use lit_api_server::actions::client::{Client, ClientBuilder};
use lit_api_server::utils::parse_with_hash::{api_key_hash, ipfs_cid_to_u256};

const CID: &str = "QmYRKz97sdQ2DwG4w3uoTKSzycX2DDGQvuUQJuZN1UFdDR";
const WALLET: &str = "0x0000000000000000000000000000000000000104";
const DENIED: &str = "API key cannot use selected wallet in selected action";
const NO_CLIENT: &str = "Read-only client not initialised — call init_chain_clients() at startup";

fn client(api_key: &str) -> Client {
    blockchain_cache::init();
    ClientBuilder::default()
        .api_key(api_key)
        .ipfs_id(CID)
        .build()
        .unwrap()
}

fn cache_key(api_key: &str) -> UseWalletKey {
    blockchain_cache::get().unwrap().use_wallet_key(
        api_key_hash(api_key),
        ipfs_cid_to_u256(CID).unwrap(),
        WALLET.parse::<Address>().unwrap(),
    )
}

async fn store(api_key: &str, permitted: bool) {
    let key_hash = api_key_hash(api_key);
    store_for_master(api_key, key_hash, permitted).await;
}

async fn store_for_master(api_key: &str, master_hash: U256, permitted: bool) {
    let cache = blockchain_cache::get().unwrap();
    let key = cache_key(api_key);
    let master_gen = if master_hash == key.api_key_hash {
        key.key_gen
    } else {
        key.master_gen
    };
    cache
        .use_wallet_cache()
        .insert(
            key,
            CachedPermission::with_meta(
                permitted,
                GrantDeadline::Never,
                CachedMeta {
                    key_gen: key.key_gen,
                    master_hash,
                    master_gen,
                    global_epoch: key.global_epoch,
                },
            ),
        )
        .await;
}

fn key_op() -> UnionResponse {
    UnionResponse::GetPrivateKey(GetPrivateKeyRequest {
        pkp_id: WALLET.into(),
    })
}

async fn op_error(client: &mut Client, op: UnionResponse) -> String {
    client.handle_op(op, 0).await.unwrap_err().to_string()
}

async fn assert_reaches_derivation(client: &mut Client, op: UnionResponse) {
    let err = op_error(client, op).await;
    assert!(
        err.contains(NO_CLIENT),
        "expected derivation failure: {err}"
    );
    assert_ne!(err, NO_CLIENT, "permission lookup must hit the warm cache");
}

async fn revocation_stops_op(api_key: &str, op: impl Fn() -> UnionResponse) {
    let mut execution = client(api_key);
    store(api_key, true).await;
    assert_reaches_derivation(&mut execution, op()).await;

    // This is the same selective invalidation entry point used by the existing
    // account-event listener. Another request has fetched the revoked result.
    blockchain_cache::invalidate_for_hash(api_key_hash(api_key));
    store(api_key, false).await;
    assert_eq!(op_error(&mut execution, op()).await, DENIED);
}

#[tokio::test]
async fn in_flight_private_key_observes_revocation() {
    revocation_stops_op("issue-104-private-key", key_op).await;
}

#[tokio::test]
async fn in_flight_aes_encrypt_observes_revocation() {
    revocation_stops_op("issue-104-encrypt", || {
        UnionResponse::AesEncrypt(AesEncryptRequest {
            pkp_id: WALLET.into(),
            message: "test".into(),
        })
    })
    .await;
}

#[tokio::test]
async fn in_flight_aes_decrypt_observes_revocation() {
    revocation_stops_op("issue-104-decrypt", || {
        UnionResponse::AesDecrypt(AesDecryptRequest {
            pkp_id: WALLET.into(),
            ciphertext: "unused".into(),
        })
    })
    .await;
}

#[tokio::test]
async fn failed_refetch_does_not_reuse_execution_grant() {
    let api_key = "issue-104-failed-refetch";
    let mut execution = client(api_key);
    store(api_key, true).await;
    assert_reaches_derivation(&mut execution, key_op()).await;
    blockchain_cache::invalidate_for_key(api_key);

    // A miss must fail at authorization, not reuse the old execution grant and
    // proceed to derivation. Failed lookups must not be cached either.
    for _ in 0..2 {
        assert_eq!(op_error(&mut execution, key_op()).await, NO_CLIENT);
        assert_eq!(
            blockchain_cache::get()
                .unwrap()
                .use_wallet_cache()
                .get(&cache_key(api_key))
                .await,
            None
        );
    }
}

#[tokio::test]
async fn shared_cache_eviction_is_not_hidden_by_execution_grant() {
    let api_key = "issue-104-eviction";
    let mut execution = client(api_key);
    store(api_key, true).await;
    assert_reaches_derivation(&mut execution, key_op()).await;
    // Model the cache miss after expiry/eviction without a five-minute sleep.
    blockchain_cache::get()
        .unwrap()
        .use_wallet_cache()
        .invalidate(&cache_key(api_key))
        .await;
    assert_eq!(op_error(&mut execution, key_op()).await, NO_CLIENT);
}

#[tokio::test]
async fn in_flight_denial_does_not_hide_new_grant() {
    let api_key = "issue-104-new-grant";
    let mut execution = client(api_key);
    store(api_key, false).await;
    assert_eq!(op_error(&mut execution, key_op()).await, DENIED);
    blockchain_cache::invalidate_for_hash(api_key_hash(api_key));
    store(api_key, true).await;
    assert_reaches_derivation(&mut execution, key_op()).await;
}

#[tokio::test]
async fn late_old_generation_fill_cannot_authorize_next_operation() {
    let api_key = "issue-104-late-fill";
    let unrelated = "issue-104-unrelated";
    let mut execution = client(api_key);
    let mut other_execution = client(unrelated);
    store(api_key, true).await;
    store(unrelated, true).await;
    assert_reaches_derivation(&mut execution, key_op()).await;
    let old_key = cache_key(api_key);
    blockchain_cache::invalidate_for_hash(api_key_hash(api_key));
    store(api_key, false).await;
    // An RPC begun before invalidation may finish afterward. It only fills the
    // old generation; subsequent operations must use the new generation.
    blockchain_cache::get()
        .unwrap()
        .use_wallet_cache()
        .insert(
            old_key,
            CachedPermission::with_meta(
                true,
                GrantDeadline::Never,
                CachedMeta {
                    key_gen: old_key.key_gen,
                    master_hash: api_key_hash(api_key),
                    master_gen: old_key.master_gen,
                    global_epoch: old_key.global_epoch,
                },
            ),
        )
        .await;
    assert_eq!(op_error(&mut execution, key_op()).await, DENIED);
    assert_reaches_derivation(&mut other_execution, key_op()).await;
}

#[tokio::test]
async fn master_account_invalidation_stops_usage_key_ops_through_dispatcher() {
    let usage_key = "issue-135-usage-key";
    let unrelated_key = "issue-135-unrelated-key";
    let master_hash = api_key_hash("issue-135-master-account");
    let other_master = api_key_hash("issue-135-other-master");

    let mut usage_exec = client(usage_key);
    let mut unrelated_exec = client(unrelated_key);

    // Seed warm grants for a usage key under `master_hash` and an unrelated key
    // under `other_master`, without needing `key_to_master` pre-populated (the
    // embedded `CachedMeta.master_hash` must still enforce master invalidation).
    store_for_master(usage_key, master_hash, true).await;
    store_for_master(unrelated_key, other_master, true).await;
    assert_reaches_derivation(&mut usage_exec, key_op()).await;
    assert_reaches_derivation(&mut unrelated_exec, key_op()).await;

    // Account-wide O(1) invalidation on the master hash forces the usage key to
    // miss (reaching the uninitialized RPC client) while leaving the unrelated
    // account warm.
    blockchain_cache::invalidate_for_account_hash(master_hash);
    assert_eq!(op_error(&mut usage_exec, key_op()).await, NO_CLIENT);
    assert_reaches_derivation(&mut unrelated_exec, key_op()).await;
}
