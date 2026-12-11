//! Postgres connection pool + migration helper.

use anyhow::{Context, Result};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgPool, PgPoolOptions};
use std::time::Duration;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// Historical version whose customer seed INSERTs were stripped from source
/// control (DDL unchanged). Existing databases that already applied the
/// original file have its SHA-384 checksum in `_sqlx_migrations`; we update
/// that row to match the sanitized file's checksum before running `MIGRATOR`.
const SANITIZED_ENTERPRISE_BILLING_VERSION: i64 = 20260623000002;
const LEGACY_ENTERPRISE_BILLING_CHECKSUM: [u8; 48] = [
    0x47, 0x15, 0xc1, 0x49, 0x62, 0x55, 0x10, 0xd4, 0x96, 0x75, 0x16, 0xb6, 0x2a, 0x89, 0x09, 0xcd,
    0x44, 0x9d, 0xaa, 0x41, 0x43, 0x04, 0xd6, 0xbd, 0x8e, 0xfe, 0x5c, 0xd9, 0x27, 0xfe, 0xea, 0x47,
    0xde, 0x22, 0xb9, 0x78, 0xb3, 0x74, 0xff, 0xe8, 0x20, 0xf0, 0x5f, 0x0c, 0xcb, 0x22, 0x1f, 0xee,
];

/// Historical customer-only data migration removed from source control (the
/// setting it updated lives in the database). Existing databases that applied
/// it have this exact row in `_sqlx_migrations`; we prune it when the legacy
/// checksum matches so `sqlx` does not fail with `VersionMissing`.
const REMOVED_CUSTOMER_DATA_VERSION: i64 = 20260724000001;
const LEGACY_CUSTOMER_DATA_CHECKSUM: [u8; 48] = [
    0x97, 0xfb, 0x05, 0x02, 0x24, 0xea, 0xc1, 0x47, 0xeb, 0x96, 0x60, 0xf1, 0x52, 0x4b, 0x55, 0xb5,
    0xa4, 0x23, 0x56, 0xbc, 0x64, 0x82, 0x66, 0xb8, 0x90, 0x3f, 0x74, 0xd0, 0x54, 0x0f, 0xb4, 0x21,
    0xf2, 0x9b, 0x66, 0x9d, 0xcb, 0xd9, 0xd3, 0x80, 0x6d, 0x00, 0x90, 0xdd, 0xfb, 0x1f, 0x99, 0x5b,
];

pub async fn connect(database_url: &str) -> Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(Duration::from_secs(10))
        .connect(database_url)
        .await
        .context("connecting to Postgres")?;
    Ok(pool)
}

/// Run all pending migrations from `migrations/`.
pub async fn run_migrations(pool: &PgPool) -> Result<()> {
    reconcile_sanitized_migrations(pool).await?;
    MIGRATOR.run(pool).await.context("running migrations")?;
    Ok(())
}

/// Reconcile `_sqlx_migrations` on existing databases after customer seed data
/// was removed from historical migrations. Only rows matching the exact legacy
/// SHA-384 checksums are touched, so unexpected tampering still fails startup.
async fn reconcile_sanitized_migrations(pool: &PgPool) -> Result<()> {
    let table_exists: bool =
        sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
            .fetch_one(pool)
            .await
            .context("checking _sqlx_migrations existence")?;
    if !table_exists {
        return Ok(());
    }

    let sanitized_checksum = MIGRATOR
        .iter()
        .find(|m| m.version == SANITIZED_ENTERPRISE_BILLING_VERSION)
        .map(|m| m.checksum.as_ref())
        .context("enterprise billing migration missing from embedded migrator")?;

    let mut tx = pool.begin().await.context("begin migration reconcile tx")?;

    let updated = sqlx::query(
        "UPDATE _sqlx_migrations \
         SET checksum = $1 \
         WHERE version = $2 AND checksum = $3",
    )
    .bind(sanitized_checksum)
    .bind(SANITIZED_ENTERPRISE_BILLING_VERSION)
    .bind(LEGACY_ENTERPRISE_BILLING_CHECKSUM.as_slice())
    .execute(&mut *tx)
    .await
    .context("updating sanitized migration checksum")?;

    let removed = sqlx::query(
        "DELETE FROM _sqlx_migrations \
         WHERE version = $1 AND checksum = $2",
    )
    .bind(REMOVED_CUSTOMER_DATA_VERSION)
    .bind(LEGACY_CUSTOMER_DATA_CHECKSUM.as_slice())
    .execute(&mut *tx)
    .await
    .context("pruning removed customer data migration record")?;

    tx.commit().await.context("commit migration reconcile tx")?;

    if updated.rows_affected() > 0 || removed.rows_affected() > 0 {
        tracing::info!(
            updated_rows = updated.rows_affected(),
            removed_rows = removed.rows_affected(),
            "reconciled sanitized enterprise migration checksums in _sqlx_migrations"
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Executor;

    #[test]
    fn embedded_migrator_contains_sanitized_enterprise_migration_only() {
        let entry = MIGRATOR
            .iter()
            .find(|m| m.version == SANITIZED_ENTERPRISE_BILLING_VERSION)
            .expect("sanitized enterprise billing migration present");
        assert_ne!(
            entry.checksum.as_ref(),
            LEGACY_ENTERPRISE_BILLING_CHECKSUM.as_slice(),
            "sanitized migration must differ from the legacy seeded checksum"
        );
        assert!(
            MIGRATOR
                .iter()
                .all(|m| m.version != REMOVED_CUSTOMER_DATA_VERSION),
            "customer-specific data migration must not be embedded"
        );
    }

    async fn isolated_test_pool(prefix: &str) -> Option<(PgPool, PgPool, String)> {
        let url = std::env::var("DATABASE_URL")
            .ok()
            .filter(|s| !s.is_empty())?;
        let admin = connect(&url).await.expect("connect admin pool");
        let schema = format!("lit_pay_test_{}_{}", prefix, uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
            .execute(&admin)
            .await
            .expect("create isolated test schema");

        let schema_for_hook = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .after_connect(move |conn, _meta| {
                let s = schema_for_hook.clone();
                Box::pin(async move {
                    conn.execute(format!("SET search_path TO \"{s}\"").as_str())
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .expect("connect schema-scoped pool");

        Some((admin, pool, schema))
    }

    async fn drop_test_schema(admin: &PgPool, pool: PgPool, schema: &str) {
        pool.close().await;
        let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .execute(admin)
            .await;
    }

    #[tokio::test]
    async fn fresh_migrations_seed_no_enterprise_accounts() {
        let Some((admin, pool, schema)) = isolated_test_pool("fresh").await else {
            return;
        };

        run_migrations(&pool)
            .await
            .expect("fresh run_migrations succeeds");

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM enterprise_accounts")
            .fetch_one(&pool)
            .await
            .expect("count enterprise_accounts");
        assert_eq!(
            count, 0,
            "fresh migrations must not seed private customer accounts"
        );

        drop_test_schema(&admin, pool, &schema).await;
    }

    #[tokio::test]
    async fn legacy_checksum_reconciliation_upgrades_and_still_rejects_tampering() {
        let Some((admin, pool, schema)) = isolated_test_pool("upgrade").await else {
            return;
        };

        // 1. Bootstrap schema, then roll back the newest migration and stamp
        //    the legacy pre-sanitization checksums into `_sqlx_migrations` to
        //    simulate an already-deployed database.
        run_migrations(&pool).await.expect("initial migrate");

        sqlx::query("DROP TABLE enterprise_invoice_line_items")
            .execute(&pool)
            .await
            .expect("drop line items");
        sqlx::query("DROP TABLE enterprise_recurring_charges")
            .execute(&pool)
            .await
            .expect("drop recurring charges");
        sqlx::query("ALTER TABLE enterprise_invoices DROP COLUMN recurring_charges_cents")
            .execute(&pool)
            .await
            .expect("drop recurring_charges_cents");
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 20261211000001")
            .execute(&pool)
            .await
            .expect("remove newest migration record");

        // Pre-existing customer + historical invoice row that must survive intact.
        let acct_id: i64 = sqlx::query_scalar(
            "INSERT INTO enterprise_accounts ( \
                 name, payer_customer_id, invoice_customer_id, \
                 committed_fee_cents, included_units, overage_rate_hundredths_cent_per_unit, \
                 target_credit_cents, billing_anchor_day, notify_email, auto_send \
             ) VALUES ( \
                 'Test Corp', 'cus_test_payer', 'cus_test_invoice', \
                 500000, 1000000, 50, 10000000, 15, 'ops@example.com', true \
             ) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .expect("insert existing enterprise account");

        sqlx::query(
            "INSERT INTO enterprise_invoices ( \
                 enterprise_account_id, period_key, period_start, period_end, committed_period, \
                 consumed_units, included_units, overage_units, \
                 committed_fee_cents, overage_cents, total_cents, status \
             ) VALUES ( \
                 $1, '2026-11', DATE '2026-10-15', DATE '2026-11-15', '2026-11-15 → 2026-12-15', \
                 900000, 1000000, 0, 500000, 0, 500000, 'sent' \
             )",
        )
        .bind(acct_id)
        .execute(&pool)
        .await
        .expect("insert existing historical invoice");

        sqlx::query("UPDATE _sqlx_migrations SET checksum = $1 WHERE version = $2")
            .bind(LEGACY_ENTERPRISE_BILLING_CHECKSUM.as_slice())
            .bind(SANITIZED_ENTERPRISE_BILLING_VERSION)
            .execute(&pool)
            .await
            .expect("stamp legacy enterprise_billing checksum");

        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES ($1, 'legacy customer data', true, $2, 1)",
        )
        .bind(REMOVED_CUSTOMER_DATA_VERSION)
        .bind(LEGACY_CUSTOMER_DATA_CHECKSUM.as_slice())
        .execute(&pool)
        .await
        .expect("stamp legacy removed migration");

        // 2. Upgrade via `run_migrations` — must reconcile and apply the new
        //    recurring charges migration cleanly without touching customer rows.
        run_migrations(&pool)
            .await
            .expect("upgrade run_migrations succeeds");

        // Re-running is idempotent.
        run_migrations(&pool)
            .await
            .expect("repeat run_migrations is idempotent");

        let removed_present: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version = $1")
                .bind(REMOVED_CUSTOMER_DATA_VERSION)
                .fetch_one(&pool)
                .await
                .expect("check removed version");
        assert_eq!(removed_present, 0);

        let inv_recurring: i64 = sqlx::query_scalar(
            "SELECT recurring_charges_cents FROM enterprise_invoices \
             WHERE enterprise_account_id = $1 AND period_key = '2026-11'",
        )
        .bind(acct_id)
        .fetch_one(&pool)
        .await
        .expect("read preserved invoice");
        assert_eq!(inv_recurring, 0);

        // 3. Unexpected checksum mismatch must still fail closed.
        sqlx::query("UPDATE _sqlx_migrations SET checksum = $1 WHERE version = $2")
            .bind([0xde_u8; 48].as_slice())
            .bind(SANITIZED_ENTERPRISE_BILLING_VERSION)
            .execute(&pool)
            .await
            .expect("tamper checksum");

        let err = run_migrations(&pool)
            .await
            .expect_err("tampered checksum must fail");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("modified") || msg.contains("VersionMismatch"),
            "unexpected error for tampered checksum: {msg}"
        );

        drop_test_schema(&admin, pool, &schema).await;
    }
}
