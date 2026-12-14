-- Enqueue the historical backlog once on upgrade. New unsettled payments
-- enter the same queue automatically. Only eligible states occupy the index.
ALTER TABLE litkey_payments ADD COLUMN retry_after TIMESTAMPTZ NOT NULL DEFAULT now(),
    ADD COLUMN retry_backoff INTEGER NOT NULL DEFAULT 0 CHECK (retry_backoff BETWEEN 0 AND 9);
CREATE INDEX litkey_payments_retry_due_idx ON litkey_payments (retry_after, id)
    WHERE status IN ('paused', 'no_customer');
