-- Enterprise committed-use billing (prepaid allotment + arrears overage).
--
-- One row per committed-use customer in `enterprise_accounts`; one row per
-- generated invoice in `enterprise_invoices` (also the per-period idempotency
-- gate for the billing job). Customer rows are managed directly in the
-- database, not seeded from source control.
--
-- Metering model: the payer Stripe customer is debited at the standard $0.01/unit
-- rate by lit-api-server (1 cent == 1 unit). The billing job keeps the payer's
-- credit topped to `target_credit_cents` with exactly ONE regrant per cycle, so
-- consumption for the cycle == target_credit_cents + balance_at_billing_time
-- (balance is negative when credit is available). No usage ledger, no Stripe
-- transaction listing. This identity only holds if the monthly regrant (and the
-- one-time baseline grant) are the ONLY credits on the payer account — so the
-- payer account must NOT have auto-topup enabled and must not receive manual
-- portal grants.

CREATE TABLE enterprise_accounts (
    id                                    BIGSERIAL   PRIMARY KEY,
    name                                  TEXT        NOT NULL,
    -- Stripe customer that consumes service on Chipotle and receives the
    -- credit buffer (regrants). Unique: one enterprise profile per payer.
    payer_customer_id                     TEXT        NOT NULL UNIQUE,
    -- Stripe customer that receives the invoice — deliberately a DIFFERENT
    -- customer from the payer.
    invoice_customer_id                   TEXT        NOT NULL,
    -- Flat committed fee billed monthly in advance, in USD cents.
    committed_fee_cents                   BIGINT      NOT NULL CHECK (committed_fee_cents >= 0),
    -- Included allotment per cycle, in units (1 unit == 1 cent of $0.01-rate
    -- charges == ~1 compute second).
    included_units                        BIGINT      NOT NULL CHECK (included_units >= 0),
    -- Overage price per unit, in hundredths of a cent, to keep integer math
    -- exact (e.g. $0.0050/unit == 50 hundredths-of-a-cent).
    overage_rate_hundredths_cent_per_unit BIGINT      NOT NULL CHECK (overage_rate_hundredths_cent_per_unit >= 0),
    -- Credit buffer target the payer account is kept topped up to, in USD
    -- cents. Must dwarf a cycle's burn so the customer never runs dry.
    target_credit_cents                   BIGINT      NOT NULL CHECK (target_credit_cents > 0),
    -- Day of month the invoice is issued / the cycle rolls. 1..=28 to dodge
    -- short-month edge cases.
    billing_anchor_day                    INT         NOT NULL CHECK (billing_anchor_day BETWEEN 1 AND 28),
    -- Where the review / FYI breakdown email is sent.
    notify_email                          TEXT        NOT NULL,
    -- false: create a DRAFT invoice + email for manual send.
    -- true: finalize + send automatically (anomalous readings are still held).
    auto_send                             BOOLEAN     NOT NULL DEFAULT false,
    active                                BOOLEAN     NOT NULL DEFAULT true,
    term_start                            DATE,
    term_end                              DATE,
    -- One-time buffer establishment. Set once the initial top-to-target credit
    -- has been written; gates the onboarding step so it never double-grants.
    baseline_balance_txn_id               TEXT,
    baseline_granted_at                   TIMESTAMPTZ,
    created_at                            TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at                            TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE enterprise_invoices (
    id                       BIGSERIAL   PRIMARY KEY,
    enterprise_account_id    BIGINT      NOT NULL REFERENCES enterprise_accounts(id),
    -- Anchor month the invoice is issued in, 'YYYY-MM'. One invoice per account
    -- per period — the idempotency gate for the billing job.
    period_key               TEXT        NOT NULL,
    -- Arrears window the overage is measured over (previous anchor → this anchor).
    period_start             DATE        NOT NULL,
    period_end               DATE        NOT NULL,
    -- Human label for the advance cycle the committed fee covers.
    committed_period         TEXT        NOT NULL,
    -- Snapshot, frozen at first attempt so resume/retry never recomputes from a
    -- balance that the regrant has since changed.
    consumed_units           BIGINT      NOT NULL,
    included_units           BIGINT      NOT NULL,
    overage_units            BIGINT      NOT NULL,
    committed_fee_cents      BIGINT      NOT NULL,
    overage_cents            BIGINT      NOT NULL,
    total_cents              BIGINT      NOT NULL,
    stripe_invoice_id        TEXT,
    regrant_balance_txn_id   TEXT,
    -- pending | draft | sent | paid | error | manual
    status                   TEXT        NOT NULL DEFAULT 'pending',
    notified_at              TIMESTAMPTZ,
    created_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (enterprise_account_id, period_key)
);

CREATE INDEX enterprise_invoices_account_period_idx
    ON enterprise_invoices (enterprise_account_id, period_key);
