//! Postgres access for enterprise billing. Runtime `sqlx::query*` (no
//! compile-time macros), matching the rest of this crate.

use anyhow::Result;
use sqlx::PgPool;
use time::{Date, OffsetDateTime};

use super::types::{
    EnterpriseAccount, EnterpriseInvoice, EnterpriseInvoiceLineItem, EnterpriseRecurringCharge,
    PlannedLineItem,
};

const ACCOUNT_COLS: &str = "id, name, payer_customer_id, invoice_customer_id, \
    committed_fee_cents, included_units, overage_rate_hundredths_cent_per_unit, \
    target_credit_cents, billing_anchor_day, notify_email, auto_send, \
    term_start, term_end, baseline_granted_at, baseline_attempted_at";

const INVOICE_COLS: &str = "id, enterprise_account_id, period_key, period_start, period_end, \
    committed_period, consumed_units, included_units, overage_units, \
    committed_fee_cents, overage_cents, recurring_charges_cents, total_cents, \
    stripe_invoice_id, regrant_balance_txn_id, finalized_at, status, created_at";

const RECURRING_CHARGE_COLS: &str =
    "id, enterprise_account_id, description, monthly_fee_cents, starts_on, ends_on";

const LINE_ITEM_COLS: &str = "id, enterprise_invoice_id, recurring_charge_id, item_key, \
    description, amount_cents, period_start, period_end";

/// All active committed-use accounts.
pub async fn list_active_accounts(pool: &PgPool) -> Result<Vec<EnterpriseAccount>> {
    let rows = sqlx::query_as::<_, EnterpriseAccount>(&format!(
        "SELECT {ACCOUNT_COLS} FROM enterprise_accounts WHERE active = true ORDER BY id"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Active recurring add-on charges for an enterprise account, ordered
/// deterministically so Stripe invoice line items and emails are stable.
pub async fn list_active_recurring_charges(
    pool: &PgPool,
    account_id: i64,
) -> Result<Vec<EnterpriseRecurringCharge>> {
    let rows = sqlx::query_as::<_, EnterpriseRecurringCharge>(&format!(
        "SELECT {RECURRING_CHARGE_COLS} FROM enterprise_recurring_charges \
         WHERE enterprise_account_id = $1 AND active = true \
         ORDER BY starts_on, id"
    ))
    .bind(account_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Frozen extra line items recorded for an enterprise invoice.
pub async fn list_invoice_line_items(
    pool: &PgPool,
    invoice_id: i64,
) -> Result<Vec<EnterpriseInvoiceLineItem>> {
    let rows = sqlx::query_as::<_, EnterpriseInvoiceLineItem>(&format!(
        "SELECT {LINE_ITEM_COLS} FROM enterprise_invoice_line_items \
         WHERE enterprise_invoice_id = $1 \
         ORDER BY id"
    ))
    .bind(invoice_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Stamp the baseline attempt window-start (idempotent: only when unset). Called
/// before the baseline Stripe write so a lost success-record is recoverable
/// within the idempotency window and refused past it.
pub async fn mark_baseline_attempted(pool: &PgPool, account_id: i64) -> Result<()> {
    sqlx::query(
        "UPDATE enterprise_accounts \
         SET baseline_attempted_at = now(), updated_at = now() \
         WHERE id = $1 AND baseline_attempted_at IS NULL",
    )
    .bind(account_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record the one-time baseline buffer grant (or `"none"` when already funded).
pub async fn mark_baseline(pool: &PgPool, account_id: i64, balance_txn_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE enterprise_accounts \
         SET baseline_balance_txn_id = $2, baseline_granted_at = now(), updated_at = now() \
         WHERE id = $1 AND baseline_granted_at IS NULL",
    )
    .bind(account_id)
    .bind(balance_txn_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Fetch the invoice row for a period, if any.
pub async fn get_invoice(
    pool: &PgPool,
    account_id: i64,
    period_key: &str,
) -> Result<Option<EnterpriseInvoice>> {
    let row = sqlx::query_as::<_, EnterpriseInvoice>(&format!(
        "SELECT {INVOICE_COLS} FROM enterprise_invoices \
         WHERE enterprise_account_id = $1 AND period_key = $2"
    ))
    .bind(account_id)
    .bind(period_key)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Insert the frozen amount snapshot and any recurring-charge line items for a
/// fresh period atomically. `ON CONFLICT DO NOTHING` makes this safe across
/// restarts / a second worker: if another worker already inserted the invoice,
/// its line items are left untouched.
#[allow(clippy::too_many_arguments)]
pub async fn insert_pending_invoice(
    pool: &PgPool,
    account_id: i64,
    period_key: &str,
    period_start: Date,
    period_end: Date,
    committed_period: &str,
    consumed_units: i64,
    included_units: i64,
    overage_units: i64,
    committed_fee_cents: i64,
    overage_cents: i64,
    recurring_charges_cents: i64,
    total_cents: i64,
    line_items: &[PlannedLineItem],
) -> Result<()> {
    let mut tx = pool.begin().await?;
    let inserted_id: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO enterprise_invoices ( \
             enterprise_account_id, period_key, period_start, period_end, committed_period, \
             consumed_units, included_units, overage_units, \
             committed_fee_cents, overage_cents, recurring_charges_cents, total_cents, status \
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,'pending') \
         ON CONFLICT (enterprise_account_id, period_key) DO NOTHING \
         RETURNING id",
    )
    .bind(account_id)
    .bind(period_key)
    .bind(period_start)
    .bind(period_end)
    .bind(committed_period)
    .bind(consumed_units)
    .bind(included_units)
    .bind(overage_units)
    .bind(committed_fee_cents)
    .bind(overage_cents)
    .bind(recurring_charges_cents)
    .bind(total_cents)
    .fetch_optional(&mut *tx)
    .await?;

    if let Some((invoice_id,)) = inserted_id {
        for item in line_items {
            sqlx::query(
                "INSERT INTO enterprise_invoice_line_items ( \
                     enterprise_invoice_id, recurring_charge_id, item_key, \
                     description, amount_cents, period_start, period_end \
                 ) VALUES ($1,$2,$3,$4,$5,$6,$7)",
            )
            .bind(invoice_id)
            .bind(item.recurring_charge_id)
            .bind(&item.item_key)
            .bind(&item.description)
            .bind(item.amount_cents)
            .bind(item.period_start)
            .bind(item.period_end)
            .execute(&mut *tx)
            .await?;
        }
    }

    tx.commit().await?;
    Ok(())
}

pub async fn set_invoice_stripe_id(pool: &PgPool, id: i64, stripe_invoice_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE enterprise_invoices SET stripe_invoice_id = $2, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(stripe_invoice_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_invoice_regrant_txn(pool: &PgPool, id: i64, txn_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE enterprise_invoices SET regrant_balance_txn_id = $2, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(txn_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_invoice_status(pool: &PgPool, id: i64, status: &str) -> Result<()> {
    sqlx::query("UPDATE enterprise_invoices SET status = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(status)
        .execute(pool)
        .await?;
    Ok(())
}

/// Mark the invoice drafted and the review email sent.
pub async fn set_invoice_drafted(pool: &PgPool, id: i64, now: OffsetDateTime) -> Result<()> {
    sqlx::query(
        "UPDATE enterprise_invoices SET status = 'draft', notified_at = $2, updated_at = now() \
         WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record that Stripe confirmed finalize + send. Written BEFORE the FYI email
/// so a crash between them resumes at the email, not the Stripe calls.
pub async fn set_invoice_finalized(pool: &PgPool, id: i64, now: OffsetDateTime) -> Result<()> {
    sqlx::query(
        "UPDATE enterprise_invoices SET finalized_at = $2, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Mark the invoice finalized + sent to the customer and the FYI email sent.
pub async fn set_invoice_sent(pool: &PgPool, id: i64, now: OffsetDateTime) -> Result<()> {
    sqlx::query(
        "UPDATE enterprise_invoices SET status = 'sent', notified_at = $2, updated_at = now() \
         WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether the payer account has auto-topup enabled — a hard stop, since any
/// non-regrant credit corrupts the `consumed = target + balance` identity.
pub async fn payer_auto_topup_enabled(pool: &PgPool, payer_customer_id: &str) -> Result<bool> {
    let row: Option<(bool,)> =
        sqlx::query_as("SELECT enabled FROM auto_topup_config WHERE customer_id = $1")
            .bind(payer_customer_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(enabled,)| enabled).unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::enterprise::calc;
    use sqlx::Executor;
    use sqlx::postgres::PgPoolOptions;
    use time::macros::date;

    #[tokio::test]
    async fn recurring_charges_and_invoice_line_items_roundtrip_and_idempotency() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            return;
        };
        if url.is_empty() {
            return;
        }

        let admin = crate::db::connect(&url).await.expect("connect admin");
        let schema = format!("lit_pay_ent_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
            .execute(&admin)
            .await
            .expect("create schema");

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
            .expect("connect test pool");

        crate::db::run_migrations(&pool).await.expect("migrate");

        let account_id: i64 = sqlx::query_scalar(
            "INSERT INTO enterprise_accounts ( \
                 name, payer_customer_id, invoice_customer_id, \
                 committed_fee_cents, included_units, overage_rate_hundredths_cent_per_unit, \
                 target_credit_cents, billing_anchor_day, notify_email, auto_send, \
                 term_start, term_end \
             ) VALUES ( \
                 'Test Org', 'cus_test_p1', 'cus_test_i1', \
                 500000, 1000000, 50, 10000000, 15, 'ops@example.com', true, \
                 DATE '2026-06-15', DATE '2027-06-15' \
             ) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .expect("insert account");

        // Insert one active mid-cycle recurring charge and one inactive charge.
        let charge_id: i64 = sqlx::query_scalar(
            "INSERT INTO enterprise_recurring_charges ( \
                 enterprise_account_id, description, monthly_fee_cents, starts_on, active \
             ) VALUES ($1, 'Dedicated region node', 150000, DATE '2026-11-24', true) \
             RETURNING id",
        )
        .bind(account_id)
        .fetch_one(&pool)
        .await
        .expect("insert active charge");

        sqlx::query(
            "INSERT INTO enterprise_recurring_charges ( \
                 enterprise_account_id, description, monthly_fee_cents, starts_on, active \
             ) VALUES ($1, 'Retired add-on', 50000, DATE '2026-07-01', false)",
        )
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("insert inactive charge");

        let active_charges = list_active_recurring_charges(&pool, account_id)
            .await
            .expect("list active charges");
        assert_eq!(active_charges.len(), 1);
        assert_eq!(active_charges[0].id, charge_id);

        let planned = calc::plan_recurring_line_items(
            &active_charges,
            date!(2026 - 11 - 15),
            date!(2026 - 12 - 15),
            date!(2027 - 01 - 15),
            Some(date!(2027 - 06 - 15)),
        );
        assert_eq!(planned.len(), 2);
        let recurring_c: i64 = planned.iter().map(|i| i.amount_cents).sum();
        assert_eq!(recurring_c, 255_000);

        insert_pending_invoice(
            &pool,
            account_id,
            "2026-12",
            date!(2026 - 11 - 15),
            date!(2026 - 12 - 15),
            "2026-12-15 → 2027-01-15",
            900_000,
            1_000_000,
            0,
            500_000,
            0,
            recurring_c,
            755_000,
            &planned,
        )
        .await
        .expect("insert pending invoice");

        // Conflicting retry with different amounts must not duplicate or overwrite
        // the frozen invoice or its line items.
        let decoy = vec![PlannedLineItem {
            recurring_charge_id: Some(charge_id),
            item_key: "rc:decoy".to_string(),
            description: "Should never be inserted".to_string(),
            amount_cents: 999_999,
            period_start: date!(2026 - 12 - 15),
            period_end: date!(2027 - 01 - 15),
        }];
        insert_pending_invoice(
            &pool,
            account_id,
            "2026-12",
            date!(2026 - 11 - 15),
            date!(2026 - 12 - 15),
            "2026-12-15 → 2027-01-15",
            900_000,
            1_000_000,
            0,
            500_000,
            0,
            999_999,
            1_499_999,
            &decoy,
        )
        .await
        .expect("conflicting insert is a no-op");

        let inv = get_invoice(&pool, account_id, "2026-12")
            .await
            .expect("get invoice")
            .expect("invoice exists");
        assert_eq!(inv.recurring_charges_cents, 255_000);
        assert_eq!(inv.total_cents, 755_000);

        let items = list_invoice_line_items(&pool, inv.id)
            .await
            .expect("list frozen line items");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].item_key, format!("rc:{charge_id}:prorated"));
        assert_eq!(items[0].amount_cents, 105_000);
        assert_eq!(items[1].item_key, format!("rc:{charge_id}:advance"));
        assert_eq!(items[1].amount_cents, 150_000);

        pool.close().await;
        let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .execute(&admin)
            .await;
    }
}
