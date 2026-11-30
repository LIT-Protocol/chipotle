use lit_agent_keychain::{
    chipotle::Chipotle, config::Config, db, server, sponsorship, stripe::Stripe, subscriptions,
};
#[rocket::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    if std::env::var("ROCKET_PORT").is_err() {
        if let Ok(port) = std::env::var("PORT") {
            std::env::set_var("ROCKET_PORT", port);
        }
    }
    if std::env::var("ROCKET_ADDRESS").is_err() {
        std::env::set_var("ROCKET_ADDRESS", "0.0.0.0");
    }
    let cfg = Config::from_env()?;
    let pool = db::connect(&cfg.database_url).await?;
    db::run_migrations(&pool).await?;
    // Bound transient authentication and rate-limit state on long-lived servers.
    // Budget windows are at most one day; retaining two days never resets a live window.
    let cleanup_pool = pool.clone();
    let cleanup = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(600));
        loop {
            interval.tick().await;
            for query in [
                "DELETE FROM kc_sessions WHERE expires_at<now()",
                "DELETE FROM kc_used_requests WHERE expires_at<now()",
                "DELETE FROM kc_challenges WHERE expires_at<now()",
                "DELETE FROM kc_two_factor_logins WHERE expires_at<now()",
                "DELETE FROM kc_two_factor_setup WHERE expires_at<now()",
                "DELETE FROM kc_budgets WHERE expires_at<now()",
                "DELETE FROM kc_agent_challenges WHERE expires_at<now()",
            ] {
                if sqlx::query(query).execute(&cleanup_pool).await.is_err() {
                    tracing::warn!("transient state cleanup failed");
                }
            }
        }
    });
    let lit = Chipotle::new(
        cfg.lit_api_url.clone(),
        cfg.lit_execution_key.clone(),
        cfg.chipotle_master_key.clone(),
    )?;
    let stripe = Stripe::new(&cfg)?;
    // Serve existing vaults during a Stripe outage. Checkout validates remotely
    // before creating any billing objects; the worker retries validation.

    let worker_pool = pool.clone();
    let worker_stripe = stripe.clone();
    let worker_lit = lit.clone();
    let worker_cfg = cfg.clone();
    let reconciler = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        let mut tick = 0u64;
        loop {
            interval.tick().await;
            if worker_stripe.validate_configuration().await.is_err() {
                tracing::warn!(
                    operation = "stripe_configuration",
                    "billing configuration unavailable; checkout remains fail-closed"
                );
            }
            if lit_agent_keychain::account_controls::process_deletions(
                &worker_pool,
                &worker_lit,
                &worker_cfg,
                &worker_stripe,
            )
            .await
            .is_err()
            {
                tracing::warn!(
                    operation = "account_deletion",
                    "account deletion reconciliation failed"
                );
            }
            // Each minute visit only vaults with something to do: a due billing
            // refresh, an enrolment or retirement not yet applied on chain, or a
            // pending key revocation. Every tenth pass sweeps all vaults, which
            // also brings keys issued under an older scope up to date.
            tick += 1;
            let rows:Result<Vec<(String,bool,bool)>,_>=sqlx::query_as("SELECT s.vault_id, s.customer_id IS NOT NULL AND s.reconcile_after<=now(), $1 OR EXISTS(SELECT 1 FROM kc_execution_accounts e WHERE e.vault_id=s.vault_id AND e.revoking_key IS NOT NULL) OR EXISTS(SELECT 1 FROM kc_execution_actions a WHERE a.vault_id=s.vault_id AND (NOT a.applied OR a.removing OR (a.created_at < now()-interval '1 hour' AND NOT EXISTS(SELECT 1 FROM kc_secrets x WHERE x.vault_id=a.vault_id AND x.id=a.secret_id)))) FROM kc_subscriptions s ORDER BY s.vault_id").bind(tick.is_multiple_of(10)).fetch_all(&worker_pool).await;
            let Ok(rows) = rows else {
                tracing::warn!("billing reconciliation unavailable");
                continue;
            };
            for (vault, due, pending) in rows {
                if due {
                    if let Err(e) =
                        subscriptions::refresh(&worker_pool, &worker_stripe, &vault).await
                    {
                        tracing::warn!(vault = %vault, cause = %e.1.error, "subscription refresh failed");
                    }
                }
                if pending {
                    if let Err(e) =
                        sponsorship::reconcile(&worker_pool, &worker_lit, &worker_cfg, &vault).await
                    {
                        tracing::warn!(vault = %vault, cause = %e.1.error, "execution scope reconciliation failed");
                    }
                }
            }
        }
    });
    let result = server::build(cfg, pool, lit, stripe).launch().await;
    reconciler.abort();
    cleanup.abort();
    result?;
    Ok(())
}
