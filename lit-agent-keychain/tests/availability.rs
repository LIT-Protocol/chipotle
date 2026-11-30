use lit_agent_keychain::db;
use std::{sync::Arc, time::Duration};

// Simulate stalled remote work while its transaction remains open. Admission
// queues briefly, then rejects excess callers before they consume the request
// pool, and stalled owner requests leave the worker and webhook classes free.
#[tokio::test]
async fn stalled_remote_work_leaves_database_capacity_for_health() {
    let Ok(url) = std::env::var("KEYCHAIN_TEST_DATABASE_URL") else {
        return;
    };
    assert!(url.contains("localhost") || url.contains("127.0.0.1"));
    let pool = db::connect(&url).await.unwrap();
    let release = Arc::new(tokio::sync::Notify::new());
    let (ready, mut receivers) = tokio::sync::mpsc::channel(16);
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let pool = pool.clone();
        let ready = ready.clone();
        let release = release.clone();
        tasks.push(tokio::spawn(async move {
            let Ok(_permit) = db::remote_work().await else {
                ready.send(false).await.unwrap();
                return;
            };
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SELECT 1").execute(&mut *tx).await.unwrap();
            ready.send(true).await.unwrap();
            release.notified().await;
            tx.rollback().await.unwrap();
        }));
    }
    let mut admitted = 0;
    for _ in 0..16 {
        if tokio::time::timeout(Duration::from_secs(6), receivers.recv())
            .await
            .unwrap()
            .unwrap()
        {
            admitted += 1;
        }
    }
    assert_eq!(admitted, db::MAX_REMOTE_WORK - 2);
    // Owner traffic holding every interactive slot does not block the worker
    // or Stripe webhooks, and each of those is limited to one at a time.
    for class in [db::Work::Background, db::Work::Webhook] {
        let first = tokio::time::timeout(Duration::from_secs(1), db::admit(class))
            .await
            .expect("separate class is not blocked by owner traffic");
        assert!(first.is_ok());
    }
    tokio::time::timeout(
        Duration::from_secs(1),
        sqlx::query("SELECT 1").execute(&pool),
    )
    .await
    .unwrap()
    .unwrap();
    release.notify_waiters();
    for task in tasks {
        task.await.unwrap();
    }
    pool.close().await;
}
