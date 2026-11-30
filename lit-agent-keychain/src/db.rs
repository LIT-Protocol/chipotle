//! Postgres connection pool + migration helper.

use anyhow::{Context, Result};
use sqlx::postgres::{PgPool, PgPoolOptions};
use std::time::Duration;

pub async fn connect(database_url: &str) -> Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(16)
        .acquire_timeout(Duration::from_secs(10))
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query("SET lock_timeout = '500ms'")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(database_url)
        .await
        .context("connecting to Postgres")?;
    Ok(pool)
}

/// Run all pending migrations from `migrations/`.
pub async fn run_migrations(pool: &PgPool) -> Result<()> {
    sqlx::migrate!("./migrations")
        .run(pool)
        .await
        .context("running migrations")?;
    Ok(())
}

/// Workflows whose transaction can stay open across a remote (Lit or Stripe)
/// call. Each class has its own small budget of pool connections, so a stalled
/// upstream, a burst of sign-ups, the reconciler or a Stripe retry storm cannot
/// starve one another or the short queries every request needs.
#[derive(Clone, Copy)]
pub enum Work {
    /// Owner requests. Callers reserve their rate limit and validate the
    /// request before asking for a slot, so unauthenticated or over-budget
    /// traffic never occupies one.
    Interactive,
    /// Stripe webhooks; Stripe retries a 503.
    Webhook,
    /// The reconciliation worker, one vault at a time.
    Background,
}
const INTERACTIVE_SLOTS: usize = 4;
static INTERACTIVE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(INTERACTIVE_SLOTS);
static WEBHOOK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
static BACKGROUND: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
/// Six of the pool's connections at most are ever held across remote work.
pub const MAX_REMOTE_WORK: usize = INTERACTIVE_SLOTS + 2;

/// Waits briefly for a slot instead of failing at once: a short queue absorbs
/// ordinary bursts, and a caller who still gets `remote_work_busy_retry` is told
/// to retry rather than left holding a connection.
pub async fn admit(
    work: Work,
) -> Result<tokio::sync::SemaphorePermit<'static>, crate::api::ApiError> {
    let (slots, wait) = match work {
        Work::Interactive => (&INTERACTIVE, Duration::from_secs(3)),
        Work::Webhook => (&WEBHOOK, Duration::from_secs(5)),
        Work::Background => (&BACKGROUND, Duration::from_secs(30)),
    };
    match tokio::time::timeout(wait, slots.acquire()).await {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(crate::api::err(
            rocket::http::Status::ServiceUnavailable,
            "remote_work_busy_retry",
        )),
    }
}
pub async fn remote_work() -> Result<tokio::sync::SemaphorePermit<'static>, crate::api::ApiError> {
    admit(Work::Interactive).await
}
