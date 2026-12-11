//! Enterprise billing arithmetic (pure, integer-exact).
//!
//! The payer Stripe customer is debited at the standard $0.01/unit rate (1 cent
//! == 1 unit). Because the billing job keeps the payer's credit topped to
//! `target_credit_cents` with exactly ONE regrant per cycle, the amount consumed
//! during the cycle is recoverable from the current balance alone.
//!
//! Stripe balances are signed: negative == credit available, positive == owed.

use time::Date;

use super::types::{EnterpriseRecurringCharge, PlannedLineItem};

/// Units consumed since the buffer was last restored to target.
///
/// `consumed = target + balance` (balance is negative while credit remains, so
/// this subtracts the remaining credit from the target). Clamped at 0: if the
/// account somehow holds *more* than target credit, consumption reads as 0
/// rather than negative.
pub fn consumed_units(target_credit_cents: i64, balance_cents: i64) -> i64 {
    target_credit_cents.saturating_add(balance_cents).max(0)
}

/// Units beyond the included allotment.
pub fn overage_units(consumed: i64, included: i64) -> i64 {
    consumed.saturating_sub(included).max(0)
}

/// Overage charge in cents, rounded half-up to the nearest cent. The rate is
/// expressed in hundredths-of-a-cent per unit (e.g. $0.005 == 50) to keep
/// integer math exact.
pub fn overage_cents(overage_units: i64, rate_hundredths_cent_per_unit: i64) -> i64 {
    if overage_units <= 0 || rate_hundredths_cent_per_unit <= 0 {
        return 0;
    }
    let num = (overage_units as i128) * (rate_hundredths_cent_per_unit as i128);
    ((num + 50) / 100) as i64
}

/// Format an overage rate expressed in hundredths-of-a-cent per unit as a USD
/// display string, trimming trailing zeros down to at least 2 decimal places
/// (e.g. `100` → `"$0.01"`, `50` → `"$0.005"`, `125` → `"$0.0125"`).
pub fn format_rate_hundredths_cent(rate_hundredths_cent: i64) -> String {
    let clamped = rate_hundredths_cent.max(0) as u128;
    let dollars = clamped / 10_000;
    let frac = clamped % 10_000;
    let frac_full = format!("{frac:04}");
    let trimmed = frac_full.trim_end_matches('0');
    let frac_str = if trimmed.len() < 2 {
        &frac_full[..2]
    } else {
        trimmed
    };
    format!("${dollars}.{frac_str}")
}

/// Prorate a fixed monthly fee in cents across `billable_days` of a
/// `cycle_days`-day cycle, rounded half-up to the nearest cent.
///
/// Uses `i128` intermediates so large fees never overflow.
pub fn prorate_cents(monthly_fee_cents: i64, billable_days: i64, cycle_days: i64) -> i64 {
    if monthly_fee_cents <= 0 || billable_days <= 0 || cycle_days <= 0 {
        return 0;
    }
    if billable_days >= cycle_days {
        return monthly_fee_cents;
    }
    let num = (monthly_fee_cents as i128) * (billable_days as i128);
    let den = cycle_days as i128;
    // Exact round-half-up for both even and odd cycle lengths.
    ((2 * num + den) / (2 * den)) as i64
}

/// Compute the extra recurring-charge line items to attach to the invoice
/// issued on `anchor` (with previous arrears window `[prev_anchor, anchor)` and
/// upcoming advance window `[anchor, next_anchor)`).
///
/// For each charge:
/// - **Prorated first-cycle catch-up (arrears):** emitted when the charge
///   started mid-cycle (`prev_anchor < starts_on < anchor`), prorated across
///   `[starts_on, min(anchor, effective_end))` out of `(anchor - prev_anchor)`
///   days.
/// - **Advance cycle fee:** emitted when `starts_on <= anchor` and
///   `effective_end` is either unset or strictly after `anchor`. Billed at the
///   full `monthly_fee_cents` when active for the entire `[anchor, next_anchor)`
///   cycle, or prorated when ending mid-cycle.
pub fn plan_recurring_line_items(
    charges: &[EnterpriseRecurringCharge],
    prev_anchor: Date,
    anchor: Date,
    next_anchor: Date,
    account_term_end: Option<Date>,
) -> Vec<PlannedLineItem> {
    let mut items = Vec::new();

    for charge in charges {
        if charge.monthly_fee_cents <= 0 {
            continue;
        }
        let effective_end = match (charge.ends_on, account_term_end) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if effective_end.is_some_and(|e| e <= charge.starts_on) {
            continue;
        }

        let label = match charge.description.trim() {
            "" => "Recurring monthly fee",
            s => s,
        };

        // 1. Mid-cycle start proration (arrears catch-up for the partial
        //    first cycle just closed).
        if charge.starts_on > prev_anchor && charge.starts_on < anchor {
            let catchup_end = effective_end.map_or(anchor, |e| e.min(anchor));
            if catchup_end > charge.starts_on {
                let cycle_days = (anchor - prev_anchor).whole_days();
                let billable_days = (catchup_end - charge.starts_on).whole_days();
                let amount_cents =
                    prorate_cents(charge.monthly_fee_cents, billable_days, cycle_days);
                if amount_cents > 0 {
                    items.push(PlannedLineItem {
                        recurring_charge_id: Some(charge.id),
                        item_key: format!("rc:{}:prorated", charge.id),
                        description: format!(
                            "{label} — prorated {billable_days}/{cycle_days} days ({} → {})",
                            charge.starts_on, catchup_end
                        ),
                        amount_cents,
                        period_start: charge.starts_on,
                        period_end: catchup_end,
                    });
                }
            }
        }

        // 2. Advance charge for the upcoming cycle [anchor, next_anchor).
        if charge.starts_on <= anchor && effective_end.is_none_or(|e| e > anchor) {
            let advance_end = effective_end.map_or(next_anchor, |e| e.min(next_anchor));
            if advance_end >= next_anchor {
                items.push(PlannedLineItem {
                    recurring_charge_id: Some(charge.id),
                    item_key: format!("rc:{}:advance", charge.id),
                    description: format!("{label} ({anchor} → {next_anchor})"),
                    amount_cents: charge.monthly_fee_cents,
                    period_start: anchor,
                    period_end: next_anchor,
                });
            } else if advance_end > anchor {
                let cycle_days = (next_anchor - anchor).whole_days();
                let billable_days = (advance_end - anchor).whole_days();
                let amount_cents =
                    prorate_cents(charge.monthly_fee_cents, billable_days, cycle_days);
                if amount_cents > 0 {
                    items.push(PlannedLineItem {
                        recurring_charge_id: Some(charge.id),
                        item_key: format!("rc:{}:advance", charge.id),
                        description: format!(
                            "{label} — prorated {billable_days}/{cycle_days} days ({anchor} → {advance_end})"
                        ),
                        amount_cents,
                        period_start: anchor,
                        period_end: advance_end,
                    });
                }
            }
        }
    }

    items
}

/// Whether an `auto_send` cycle must be held as a draft for human review
/// because the consumed reading is untrustworthy:
///   - 0 units: an external credit masked usage, or usage genuinely stopped.
///   - at/above the full buffer target: since `consumed = target + balance`,
///     a reading ≥ target means the payer's balance hit zero or positive during
///     the cycle (buffer exhausted, or an external debit hit the payer) and the
///     identity no longer measures this cycle's usage.
pub fn hold_for_review(consumed_units: i64, target_credit_cents: i64) -> bool {
    consumed_units <= 0 || consumed_units >= target_credit_cents
}

/// Signed balance-transaction amount that restores the buffer to target.
/// Negative == credit. Returns 0 when the account already holds ≥ target credit
/// (we never claw credit back).
pub fn regrant_amount_cents(target_credit_cents: i64, balance_cents: i64) -> i64 {
    let amount = -(target_credit_cents.saturating_add(balance_cents));
    amount.min(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    fn sample_charge(
        id: i64,
        description: &str,
        monthly_fee_cents: i64,
        starts_on: Date,
        ends_on: Option<Date>,
    ) -> EnterpriseRecurringCharge {
        EnterpriseRecurringCharge {
            id,
            enterprise_account_id: 1,
            description: description.to_string(),
            monthly_fee_cents,
            starts_on,
            ends_on,
        }
    }

    // $100k target, $90k credit remaining → consumed 1,000,000 units.
    #[test]
    fn consumed_at_allotment() {
        assert_eq!(consumed_units(10_000_000, -9_000_000), 1_000_000);
    }

    #[test]
    fn consumed_clamps_when_over_credited() {
        // More credit than target → 0, never negative.
        assert_eq!(consumed_units(10_000_000, -12_000_000), 0);
    }

    #[test]
    fn no_overage_at_or_below_allotment() {
        assert_eq!(overage_units(1_000_000, 1_000_000), 0);
        assert_eq!(overage_units(800_000, 1_000_000), 0);
    }

    // 1,000,000 units over @ $0.005 = $5,000 = 500,000 cents.
    #[test]
    fn overage_million_units() {
        let over = overage_units(2_000_000, 1_000_000);
        assert_eq!(over, 1_000_000);
        assert_eq!(overage_cents(over, 50), 500_000);
    }

    // Rounding: 3 units @ 25 hundredths-cent = 0.75¢ → 1¢.
    #[test]
    fn overage_rounds_to_nearest_cent() {
        assert_eq!(overage_cents(3, 25), 1);
        assert_eq!(overage_cents(1, 25), 0); // 0.25¢ → 0¢
        assert_eq!(overage_cents(2, 25), 1); // 0.50¢ → 1¢ (round half up)
    }

    #[test]
    fn format_rate_trims_trailing_zeros_keeping_cents() {
        assert_eq!(format_rate_hundredths_cent(0), "$0.00");
        assert_eq!(format_rate_hundredths_cent(5), "$0.0005");
        assert_eq!(format_rate_hundredths_cent(25), "$0.0025");
        assert_eq!(format_rate_hundredths_cent(50), "$0.005");
        assert_eq!(format_rate_hundredths_cent(100), "$0.01");
        assert_eq!(format_rate_hundredths_cent(125), "$0.0125");
        assert_eq!(format_rate_hundredths_cent(10_000), "$1.00");
        assert_eq!(format_rate_hundredths_cent(-10), "$0.00");
    }

    #[test]
    fn prorate_cents_exact_and_rounding() {
        // Exact division (21/30 of $1,500 = $1,050)
        assert_eq!(prorate_cents(150_000, 21, 30), 105_000);
        // Half-up rounding on even and odd denominators
        assert_eq!(prorate_cents(1, 1, 2), 1);
        assert_eq!(prorate_cents(100, 1, 3), 33);
        assert_eq!(prorate_cents(100, 2, 3), 67);
        assert_eq!(prorate_cents(100, 15, 31), 48);
        assert_eq!(prorate_cents(100, 16, 31), 52);
        // Clamping / degenerate bounds
        assert_eq!(prorate_cents(150_000, 0, 30), 0);
        assert_eq!(prorate_cents(150_000, 30, 30), 150_000);
        assert_eq!(prorate_cents(150_000, 35, 30), 150_000);
    }

    #[test]
    fn plan_mid_cycle_start_emits_prorated_catchup_and_advance() {
        let charges = [sample_charge(
            7,
            "Dedicated region node fee",
            150_000,
            date!(2026 - 11 - 24),
            None,
        )];
        // Cycle 2026-11-15 → 2026-12-15 is 30 days; Nov 24 → Dec 15 is 21 days.
        let items = plan_recurring_line_items(
            &charges,
            date!(2026 - 11 - 15),
            date!(2026 - 12 - 15),
            date!(2027 - 01 - 15),
            Some(date!(2027 - 06 - 15)),
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].item_key, "rc:7:prorated");
        assert_eq!(items[0].amount_cents, 105_000);
        assert_eq!(items[0].period_start, date!(2026 - 11 - 24));
        assert_eq!(items[0].period_end, date!(2026 - 12 - 15));
        assert_eq!(
            items[0].description,
            "Dedicated region node fee — prorated 21/30 days (2026-11-24 → 2026-12-15)"
        );

        assert_eq!(items[1].item_key, "rc:7:advance");
        assert_eq!(items[1].amount_cents, 150_000);
        assert_eq!(items[1].period_start, date!(2026 - 12 - 15));
        assert_eq!(items[1].period_end, date!(2027 - 01 - 15));
        assert_eq!(
            items[1].description,
            "Dedicated region node fee (2026-12-15 → 2027-01-15)"
        );

        // Next month: only the regular advance line item (no duplicate proration).
        let next_items = plan_recurring_line_items(
            &charges,
            date!(2026 - 12 - 15),
            date!(2027 - 01 - 15),
            date!(2027 - 02 - 15),
            Some(date!(2027 - 06 - 15)),
        );
        assert_eq!(next_items.len(), 1);
        assert_eq!(next_items[0].item_key, "rc:7:advance");
        assert_eq!(next_items[0].amount_cents, 150_000);
    }

    #[test]
    fn plan_charge_starting_on_anchor_bills_advance_only_and_never_double_bills() {
        let charges = [sample_charge(
            3,
            "Add-on fee",
            100_000,
            date!(2026 - 12 - 15),
            None,
        )];

        // On its start anchor: full advance, no proration.
        let dec = plan_recurring_line_items(
            &charges,
            date!(2026 - 11 - 15),
            date!(2026 - 12 - 15),
            date!(2027 - 01 - 15),
            None,
        );
        assert_eq!(dec.len(), 1);
        assert_eq!(dec[0].item_key, "rc:3:advance");
        assert_eq!(dec[0].amount_cents, 100_000);

        // Following anchor: starts_on == prev_anchor must NOT trigger proration.
        let jan = plan_recurring_line_items(
            &charges,
            date!(2026 - 12 - 15),
            date!(2027 - 01 - 15),
            date!(2027 - 02 - 15),
            None,
        );
        assert_eq!(jan.len(), 1);
        assert_eq!(jan[0].item_key, "rc:3:advance");
        assert_eq!(jan[0].amount_cents, 100_000);
    }

    #[test]
    fn plan_future_charge_waits_until_next_anchor() {
        let charges = [sample_charge(
            4,
            "Future add-on",
            100_000,
            date!(2026 - 12 - 20),
            None,
        )];
        let dec = plan_recurring_line_items(
            &charges,
            date!(2026 - 11 - 15),
            date!(2026 - 12 - 15),
            date!(2027 - 01 - 15),
            None,
        );
        assert!(dec.is_empty());
    }

    #[test]
    fn plan_charge_ending_mid_cycle_prorates_final_advance_and_stops() {
        let charges = [sample_charge(
            9,
            "Temporary node",
            280_000,
            date!(2026 - 11 - 15),
            Some(date!(2027 - 03 - 01)),
        )];

        // 2027-02-15 → 2027-03-15 is 28 days; active until 2027-03-01 = 14 days.
        let feb = plan_recurring_line_items(
            &charges,
            date!(2027 - 01 - 15),
            date!(2027 - 02 - 15),
            date!(2027 - 03 - 15),
            None,
        );
        assert_eq!(feb.len(), 1);
        assert_eq!(feb[0].item_key, "rc:9:advance");
        assert_eq!(feb[0].amount_cents, 140_000);
        assert_eq!(feb[0].period_end, date!(2027 - 03 - 01));

        // 2027-03-15: already ended, emits nothing.
        let mar = plan_recurring_line_items(
            &charges,
            date!(2027 - 02 - 15),
            date!(2027 - 03 - 15),
            date!(2027 - 04 - 15),
            None,
        );
        assert!(mar.is_empty());
    }

    #[test]
    fn plan_charge_started_and_ended_inside_same_arrears_window() {
        let charges = [sample_charge(
            11,
            "Burst node",
            300_000,
            date!(2026 - 11 - 20),
            Some(date!(2026 - 11 - 30)),
        )];
        // 10/30 days of $3,000 = $1,000; no advance since ends_on <= anchor.
        let dec = plan_recurring_line_items(
            &charges,
            date!(2026 - 11 - 15),
            date!(2026 - 12 - 15),
            date!(2027 - 01 - 15),
            None,
        );
        assert_eq!(dec.len(), 1);
        assert_eq!(dec[0].item_key, "rc:11:prorated");
        assert_eq!(dec[0].amount_cents, 100_000);
        assert_eq!(dec[0].period_start, date!(2026 - 11 - 20));
        assert_eq!(dec[0].period_end, date!(2026 - 11 - 30));
    }

    #[test]
    fn plan_respects_account_term_end_cap() {
        let charges = [sample_charge(
            12,
            "Dedicated node",
            280_000,
            date!(2026 - 11 - 15),
            None,
        )];
        // Account term_end cuts off halfway through Feb cycle (14/28 days).
        let feb = plan_recurring_line_items(
            &charges,
            date!(2027 - 01 - 15),
            date!(2027 - 02 - 15),
            date!(2027 - 03 - 15),
            Some(date!(2027 - 03 - 01)),
        );
        assert_eq!(feb.len(), 1);
        assert_eq!(feb[0].amount_cents, 140_000);
    }

    #[test]
    fn plan_multiple_charges_and_leap_february_cycle() {
        let charges = [
            sample_charge(1, "Node A", 100_000, date!(2027 - 01 - 15), None),
            sample_charge(2, "Node B", 290_000, date!(2028 - 02 - 20), None),
        ];
        // 2028 is a leap year: 2028-02-15 → 2028-03-15 is 29 days.
        // Node B started 2028-02-20 → 24/29 days of $2,900 = $2,400 exact.
        let mar = plan_recurring_line_items(
            &charges,
            date!(2028 - 02 - 15),
            date!(2028 - 03 - 15),
            date!(2028 - 04 - 15),
            None,
        );
        assert_eq!(mar.len(), 3);
        assert_eq!(mar[0].item_key, "rc:1:advance");
        assert_eq!(mar[0].amount_cents, 100_000);
        assert_eq!(mar[1].item_key, "rc:2:prorated");
        assert_eq!(mar[1].amount_cents, 240_000);
        assert_eq!(
            mar[1].description,
            "Node B — prorated 24/29 days (2028-02-20 → 2028-03-15)"
        );
        assert_eq!(mar[2].item_key, "rc:2:advance");
        assert_eq!(mar[2].amount_cents, 290_000);
    }

    // Regrant restores -$90k credit back to -$100k by crediting $10k.
    #[test]
    fn regrant_restores_to_target() {
        assert_eq!(regrant_amount_cents(10_000_000, -9_000_000), -1_000_000);
    }

    #[test]
    fn regrant_noop_when_above_target() {
        assert_eq!(regrant_amount_cents(10_000_000, -12_000_000), 0);
    }

    #[test]
    fn hold_for_review_bounds() {
        let target = 10_000_000;
        // 0 units — external credit or usage stopped.
        assert!(hold_for_review(0, target));
        // Healthy readings in between are not held.
        assert!(!hold_for_review(1, target));
        assert!(!hold_for_review(1_000_000, target));
        assert!(!hold_for_review(target - 1, target));
        // At/above target — balance went zero/positive during the cycle.
        assert!(hold_for_review(target, target));
        assert!(hold_for_review(target + 250_000, target));
    }

    // Consumed and the (negated) regrant magnitude agree.
    #[test]
    fn regrant_magnitude_equals_consumed() {
        let target = 10_000_000;
        let balance = -9_000_000;
        assert_eq!(
            -regrant_amount_cents(target, balance),
            consumed_units(target, balance)
        );
    }
}
