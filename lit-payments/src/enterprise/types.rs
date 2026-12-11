//! Row types for the enterprise billing tables.

use time::{Date, OffsetDateTime};

/// One committed-use customer (`enterprise_accounts`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct EnterpriseAccount {
    pub id: i64,
    pub name: String,
    /// Stripe customer that consumes service and holds the credit buffer.
    pub payer_customer_id: String,
    /// Stripe customer that receives the invoice (a different customer).
    pub invoice_customer_id: String,
    pub committed_fee_cents: i64,
    pub included_units: i64,
    pub overage_rate_hundredths_cent_per_unit: i64,
    pub target_credit_cents: i64,
    pub billing_anchor_day: i32,
    pub notify_email: String,
    /// false: draft + review email for manual send. true: finalize + send
    /// automatically (anomalous readings — see `calc::hold_for_review` — are
    /// still held as drafts for review).
    pub auto_send: bool,
    pub term_start: Option<Date>,
    pub term_end: Option<Date>,
    /// Set once the one-time buffer-establishment credit has been written.
    pub baseline_granted_at: Option<OffsetDateTime>,
    /// Stamped before the baseline Stripe write; bounds the retry window so a
    /// lost success-record can't double-credit past Stripe's idempotency TTL.
    pub baseline_attempted_at: Option<OffsetDateTime>,
}

/// One recurring fixed monthly add-on charge attached to an enterprise account
/// (`enterprise_recurring_charges`).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct EnterpriseRecurringCharge {
    pub id: i64,
    pub enterprise_account_id: i64,
    pub description: String,
    pub monthly_fee_cents: i64,
    pub starts_on: Date,
    pub ends_on: Option<Date>,
}

/// One generated (or manually recorded) invoice (`enterprise_invoices`). Also
/// the per-period idempotency gate for the billing job.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct EnterpriseInvoice {
    pub id: i64,
    pub enterprise_account_id: i64,
    pub period_key: String,
    pub period_start: Date,
    pub period_end: Date,
    pub committed_period: String,
    pub consumed_units: i64,
    pub included_units: i64,
    pub overage_units: i64,
    pub committed_fee_cents: i64,
    pub overage_cents: i64,
    pub recurring_charges_cents: i64,
    pub total_cents: i64,
    pub stripe_invoice_id: Option<String>,
    pub regrant_balance_txn_id: Option<String>,
    /// Set once Stripe has confirmed finalize + send (auto_send accounts only).
    /// Written before the FYI email so a resume never replays the Stripe calls.
    pub finalized_at: Option<OffsetDateTime>,
    pub status: String,
    pub created_at: OffsetDateTime,
}

/// One frozen extra line item snapshotted alongside an `enterprise_invoices`
/// row (`enterprise_invoice_line_items`).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct EnterpriseInvoiceLineItem {
    pub id: i64,
    pub enterprise_invoice_id: i64,
    pub recurring_charge_id: Option<i64>,
    pub item_key: String,
    pub description: String,
    pub amount_cents: i64,
    pub period_start: Date,
    pub period_end: Date,
}

/// Pure planned extra line item prior to persistence in
/// `enterprise_invoice_line_items`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedLineItem {
    pub recurring_charge_id: Option<i64>,
    pub item_key: String,
    pub description: String,
    pub amount_cents: i64,
    pub period_start: Date,
    pub period_end: Date,
}
