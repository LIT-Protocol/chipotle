use lit_agent_keychain::{
    account_controls::process_deletions, chipotle::Chipotle, config::Config,
    sponsorship::encrypt_key, stripe::Stripe,
};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    thread,
};

// Real HTTP adapters and Postgres; only the remote providers are loopback fixtures.
#[tokio::test]
async fn deletion_retains_cleanup_credentials_during_outage_then_revokes_and_cancels_paid_subscription(
) {
    let Ok(database) = std::env::var("KEYCHAIN_TEST_DATABASE_URL") else {
        return;
    };
    let url = reqwest::Url::parse(&database).unwrap();
    assert!(
        matches!(url.host_str(), Some("localhost" | "127.0.0.1")) && url.path().contains("test")
    );
    let admin = sqlx::PgPool::connect(&database).await.unwrap();
    let schema = format!(
        "cleanup_test_{}",
        lit_agent_keychain::crypto::random_token()
    );
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    sqlx::query(&format!(
        "CREATE TABLE {schema}.kc_vault_deletions (LIKE public.kc_vault_deletions INCLUDING ALL)"
    ))
    .execute(&admin)
    .await
    .unwrap();
    let options: sqlx::postgres::PgConnectOptions = database.parse().unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_with(options.options([("search_path", schema.as_str())]))
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let outage = Arc::new(AtomicBool::new(true));
    let stopped = Arc::new(AtomicBool::new(false));
    let key_removals = Arc::new(AtomicUsize::new(0));
    let cancellations = Arc::new(AtomicUsize::new(0));
    let (fail, stop, keys, cancel) = (
        outage.clone(),
        stopped.clone(),
        key_removals.clone(),
        cancellations.clone(),
    );
    let server = thread::spawn(move || {
        for connection in listener.incoming() {
            let mut stream = connection.unwrap();
            if stop.load(Ordering::SeqCst) {
                break;
            }
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 2048];
            loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request);
            let first = request.lines().next().unwrap_or("");
            let (status, body) = if fail.load(Ordering::SeqCst) {
                (
                    "500 Internal Server Error",
                    r#"{"error":"fixture_unavailable"}"#,
                )
            } else if first.starts_with("POST /core/v1/remove_usage_api_key ") {
                keys.fetch_add(1, Ordering::SeqCst);
                ("200 OK", r#"{"success":true}"#)
            } else if first.starts_with("POST /core/v1/remove_action_from_group ") {
                (
                    "500 Internal Server Error",
                    r#"{"error":"already_removed"}"#,
                )
            } else if first.starts_with("GET /v1/subscriptions/sub_test_cleanup ") {
                ("200 OK", r#"{"id":"sub_test_cleanup","status":"active"}"#)
            } else if first.starts_with("DELETE /v1/subscriptions/sub_test_cleanup ") {
                cancel.fetch_add(1, Ordering::SeqCst);
                ("200 OK", r#"{"id":"sub_test_cleanup","status":"canceled"}"#)
            } else {
                ("404 Not Found", r#"{"error":"unexpected_request"}"#)
            };
            write!(stream,"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        }
    });
    let mut cfg = Config::from_env().unwrap();
    cfg.lit_api_url = format!("http://{address}");
    cfg.stripe_api_url = cfg.lit_api_url.clone();
    let lit = Chipotle::new(
        cfg.lit_api_url.clone(),
        "fixture-bootstrap".into(),
        "fixture-master".into(),
    )
    .unwrap();
    let stripe = Stripe::new(&cfg).unwrap();
    let vault = lit_agent_keychain::crypto::random_token();
    let encrypted =
        encrypt_key("fixture-vault-key", &vault, &cfg.usage_key_encryption_key).unwrap();
    sqlx::query("INSERT INTO kc_vault_deletions(vault_id,encrypted_keys,grants,subscription_id) VALUES($1,$2,$3,'sub_test_cleanup')")
        .bind(&vault).bind(vec![encrypted.clone()]).bind(serde_json::json!([{"group":1,"cid":"orphan-cid"}])).execute(&pool).await.unwrap();
    process_deletions(&pool, &lit, &cfg, &stripe).await.unwrap();
    let pending: Vec<String> =
        sqlx::query_scalar("SELECT encrypted_keys FROM kc_vault_deletions WHERE vault_id=$1")
            .bind(&vault)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pending, vec![encrypted]);
    assert_eq!(cancellations.load(Ordering::SeqCst), 0);
    // The failure is recorded and the row backs off, so one deletion that keeps
    // failing cannot hold the head of the queue: an immediate pass skips it.
    let (attempts, waiting): (i32, bool) = sqlx::query_as(
        "SELECT attempts,next_attempt_at>now() FROM kc_vault_deletions WHERE vault_id=$1",
    )
    .bind(&vault)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((attempts, waiting), (1, true));
    outage.store(false, Ordering::SeqCst);
    process_deletions(&pool, &lit, &cfg, &stripe).await.unwrap();
    assert_eq!(key_removals.load(Ordering::SeqCst), 0);
    assert_eq!(cancellations.load(Ordering::SeqCst), 0);
    sqlx::query("UPDATE kc_vault_deletions SET next_attempt_at=now() WHERE vault_id=$1")
        .bind(&vault)
        .execute(&pool)
        .await
        .unwrap();
    process_deletions(&pool, &lit, &cfg, &stripe).await.unwrap();
    let pending: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM kc_vault_deletions WHERE vault_id=$1)")
            .bind(&vault)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!pending);
    assert!(key_removals.load(Ordering::SeqCst) >= 1);
    assert_eq!(cancellations.load(Ordering::SeqCst), 1);
    stopped.store(true, Ordering::SeqCst);
    drop(TcpStream::connect(address).unwrap());
    server.join().unwrap();
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
}
