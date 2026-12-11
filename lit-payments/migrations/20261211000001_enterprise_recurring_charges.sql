-- Generic recurring add-on charges for enterprise accounts (e.g. dedicated
-- region nodes or other fixed monthly add-ons) plus frozen per-invoice line
-- item snapshots.
--
-- Recurring charges are billed in advance on the parent account's existing
-- monthly Stripe invoice alongside the committed fee. If a charge begins
-- mid-cycle (prev_anchor < starts_on < anchor), the first invoice after
-- starts_on includes a prorated arrears catch-up line item for
-- [starts_on, min(anchor, ends_on)) plus the advance charge for
-- [anchor, min(next_anchor, ends_on)).
--
-- Customer-specific rows are inserted directly into the database, never seeded
-- from migrations.

CREATE TABLE enterprise_recurring_charges (
    id                    BIGSERIAL   PRIMARY KEY,
    enterprise_account_id BIGINT      NOT NULL REFERENCES enterprise_accounts(id),
    description           TEXT        NOT NULL CHECK (btrim(description) <> ''),
    monthly_fee_cents     BIGINT      NOT NULL CHECK (monthly_fee_cents > 0),
    -- Inclusive start date.
    starts_on             DATE        NOT NULL,
    -- Optional exclusive end date (matches enterprise_accounts.term_end).
    -- NULL means billed through the parent account's term_end.
    ends_on               DATE,
    active                BOOLEAN     NOT NULL DEFAULT true,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (ends_on IS NULL OR starts_on < ends_on)
);

CREATE INDEX enterprise_recurring_charges_account_active_idx
    ON enterprise_recurring_charges (enterprise_account_id)
    WHERE active = true;

ALTER TABLE enterprise_invoices
    ADD COLUMN IF NOT EXISTS recurring_charges_cents BIGINT NOT NULL DEFAULT 0
        CHECK (recurring_charges_cents >= 0);

CREATE TABLE enterprise_invoice_line_items (
    id                    BIGSERIAL   PRIMARY KEY,
    enterprise_invoice_id BIGINT      NOT NULL REFERENCES enterprise_invoices(id) ON DELETE CASCADE,
    recurring_charge_id   BIGINT      REFERENCES enterprise_recurring_charges(id),
    -- Deterministic key within the invoice (e.g. "rc:<id>:prorated",
    -- "rc:<id>:advance") used for uniqueness and Stripe idempotency keys.
    item_key              TEXT        NOT NULL CHECK (btrim(item_key) <> ''),
    description           TEXT        NOT NULL CHECK (btrim(description) <> ''),
    amount_cents          BIGINT      NOT NULL CHECK (amount_cents > 0),
    period_start          DATE        NOT NULL,
    period_end            DATE        NOT NULL,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (enterprise_invoice_id, item_key),
    CHECK (period_start < period_end)
);

CREATE INDEX enterprise_invoice_line_items_invoice_idx
    ON enterprise_invoice_line_items (enterprise_invoice_id);
