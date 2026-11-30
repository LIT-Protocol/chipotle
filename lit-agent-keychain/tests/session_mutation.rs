//! A previously accepted Session guard must be checked again after acquiring
//! the vault lock, before any execution-key or billing mutation.
use lit_agent_keychain::{
    auth::{SameOrigin, Session},
    chipotle::Chipotle,
    config::Config,
    crypto, db, sponsorship,
    stripe::Stripe,
    subscriptions,
};
use rocket::{http::Status, State};

#[tokio::test]
async fn revoked_in_flight_session_cannot_rotate_or_refresh() {
    let Ok(database) = std::env::var("KEYCHAIN_TEST_DATABASE_URL") else {
        return;
    };
    let url = reqwest::Url::parse(&database).unwrap();
    assert!(
        matches!(url.host_str(), Some("localhost" | "127.0.0.1")) && url.path().contains("test")
    );
    let pool = db::connect(&database).await.unwrap();
    let cfg = Config {
        database_url: database,
        trusted_proxy_ips: vec![],
        peer_limit_multiplier: 1,
        public_base_url: "http://localhost:55441".into(),
        lit_api_url: "http://127.0.0.1:9".into(),
        lit_execution_key: "unused".into(),
        chipotle_master_key: "unused".into(),
        usage_key_encryption_key: [0; 32],
        stripe_secret_key: "sk_test_unused".into(),
        stripe_webhook_secret: "unused".into(),
        stripe_price_id: "price_unused".into(),
        stripe_portal_configuration: "bpc_unused".into(),
        stripe_api_url: "http://127.0.0.1:9".into(),
        contact_email: "unused@example.test".into(),
        network: "test".into(),
        google_client_id: None,
        daily_execution_limit: 10,
        hourly_ip_execution_limit: 10,
        daily_vault_execution_limit: 10,
        secure_cookies: false,
        web_dir: "unused".into(),
    };
    let lit = Chipotle::new(
        cfg.lit_api_url.clone(),
        cfg.lit_execution_key.clone(),
        cfg.chipotle_master_key.clone(),
    )
    .unwrap();
    let stripe = Stripe::new(&cfg).unwrap();
    let vault = crypto::random_token();
    let token = crypto::random_token();
    sqlx::query("INSERT INTO kc_vaults(id,authority,authority_cid) VALUES($1,'{}','test')")
        .bind(&vault)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO kc_sessions(token_hash,vault_id,expires_at) VALUES($1,$2,now()+interval '1 hour')").bind(&token).bind(&vault).execute(&pool).await.unwrap();
    let stale = Session {
        vault_id: vault.clone(),
        token_hash: token,
    };
    // The guard was accepted; owner removal now commits while the request waits.
    let mut revoker = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM kc_vaults WHERE id=$1 FOR UPDATE")
        .bind(&vault)
        .fetch_one(&mut *revoker)
        .await
        .unwrap();
    sqlx::query("DELETE FROM kc_sessions WHERE vault_id=$1")
        .bind(&vault)
        .execute(&mut *revoker)
        .await
        .unwrap();
    let cloned_pool = pool.clone();
    let cloned_cfg = cfg.clone();
    let cloned_lit = lit.clone();
    let cloned_session = stale.clone();
    let queued = tokio::spawn(async move {
        sponsorship::rotate(
            SameOrigin,
            cloned_session,
            State::from(&cloned_pool),
            State::from(&cloned_lit),
            State::from(&cloned_cfg),
        )
        .await
    });
    tokio::task::yield_now().await;
    revoker.commit().await.unwrap();
    assert_eq!(queued.await.unwrap().unwrap_err().0, Status::Unauthorized);
    assert_eq!(
        sponsorship::key(
            SameOrigin,
            stale.clone(),
            State::from(&pool),
            State::from(&lit),
            State::from(&cfg)
        )
        .await
        .unwrap_err()
        .0,
        Status::Unauthorized
    );
    assert_eq!(
        subscriptions::refresh_route(SameOrigin, stale, State::from(&pool), State::from(&stripe))
            .await
            .unwrap_err()
            .0,
        Status::Unauthorized
    );
    let accounts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM kc_execution_accounts WHERE vault_id=$1")
            .bind(&vault)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        accounts, 0,
        "revoked session must not provision an execution account"
    );
    sqlx::query("DELETE FROM kc_vaults WHERE id=$1")
        .bind(vault)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}
