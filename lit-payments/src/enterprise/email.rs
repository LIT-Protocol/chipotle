//! Notification emails for the monthly enterprise invoice, sent to the
//! account's `notify_email`.
//!
//! Two variants: a **review** email when the invoice is left as a draft (a
//! human sanity-checks the numbers and clicks Send in Stripe), and a **sent**
//! FYI when `auto_send` finalized + sent the invoice automatically.

use std::fmt::Write as _;

use anyhow::Result;
use lit_billing_core::format::cents_to_display;

use super::calc;
use super::types::{EnterpriseAccount, EnterpriseInvoice, EnterpriseInvoiceLineItem};
use crate::mail::Mailer;

/// Send the review breakdown with a link to the draft invoice (manual-send
/// accounts, and auto_send accounts whose cycle was held as anomalous).
pub async fn send_review_email(
    mailer: &Mailer,
    account: &EnterpriseAccount,
    inv: &EnterpriseInvoice,
    line_items: &[EnterpriseInvoiceLineItem],
    invoice_url: &str,
) -> Result<()> {
    send_invoice_email(mailer, account, inv, line_items, invoice_url, false).await
}

/// Send the FYI breakdown after `auto_send` finalized + sent the invoice.
pub async fn send_sent_email(
    mailer: &Mailer,
    account: &EnterpriseAccount,
    inv: &EnterpriseInvoice,
    line_items: &[EnterpriseInvoiceLineItem],
    invoice_url: &str,
) -> Result<()> {
    send_invoice_email(mailer, account, inv, line_items, invoice_url, true).await
}

async fn send_invoice_email(
    mailer: &Mailer,
    account: &EnterpriseAccount,
    inv: &EnterpriseInvoice,
    line_items: &[EnterpriseInvoiceLineItem],
    invoice_url: &str,
    sent: bool,
) -> Result<()> {
    let (subject, html, text) = render_invoice_email(account, inv, line_items, invoice_url, sent);
    mailer
        .send(&account.notify_email, &subject, &html, &text)
        .await
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_invoice_email(
    account: &EnterpriseAccount,
    inv: &EnterpriseInvoice,
    line_items: &[EnterpriseInvoiceLineItem],
    invoice_url: &str,
    sent: bool,
) -> (String, String, String) {
    let subject = if sent {
        format!(
            "[Lit] {} — invoice {} sent ({})",
            account.name,
            inv.period_key,
            cents_to_display(inv.total_cents),
        )
    } else {
        format!(
            "[Lit] {} — draft invoice {} ready ({})",
            account.name,
            inv.period_key,
            cents_to_display(inv.total_cents),
        )
    };

    let committed = cents_to_display(inv.committed_fee_cents);
    let overage = cents_to_display(inv.overage_cents);
    let overage_rate =
        calc::format_rate_hundredths_cent(account.overage_rate_hundredths_cent_per_unit);
    let total = cents_to_display(inv.total_cents);

    let mut text_extra_charges = String::new();
    let mut html_extra_charges = String::new();
    for item in line_items {
        let amount = cents_to_display(item.amount_cents);
        let _ = writeln!(text_extra_charges, "- {}: {}", item.description, amount);
        let _ = write!(
            html_extra_charges,
            "<tr><td>{}</td><td align=\"right\">{}</td></tr>",
            html_escape(&item.description),
            amount
        );
    }

    // Metering sanity flags surfaced to the reviewer, mirroring
    // `calc::hold_for_review`. Anomalous cycles are always held as a draft, so
    // neither flag ever appears on the sent variant.
    let mut caution = if inv.consumed_units == 0 {
        Some(
            "0 units recorded this cycle — unusual for an active account. Verify the payer's \
             Stripe balance and that no external credit (admin grant / LITKEY top-up) hit the \
             payer account, which would understate overage."
                .to_string(),
        )
    } else if inv.consumed_units >= account.target_credit_cents {
        Some(format!(
            "consumed reading ({} units) is at/above the full ${} buffer target — the payer's \
             balance went to zero or positive during the cycle (buffer exhausted, or an external \
             debit hit the payer), so the overage figure is unreliable. Verify the payer's Stripe \
             balance history before sending.",
            inv.consumed_units,
            account.target_credit_cents / 100,
        ))
    } else {
        None
    };
    if account.auto_send
        && let Some(c) = caution.as_mut()
    {
        c.push_str(
            " Auto-send is enabled for this account but this cycle was HELD as a draft pending \
             review.",
        );
    }
    let text_caution = caution
        .as_ref()
        .map(|c| format!("\n⚠ HEADS UP: {c}\n"))
        .unwrap_or_default();
    let html_caution = caution
        .as_ref()
        .map(|c| {
            format!(
                "<p style=\"background:#fff3cd;border:1px solid #ffe69c;padding:8px;\">\
                 ⚠ <b>Heads up:</b> {}</p>",
                html_escape(c)
            )
        })
        .unwrap_or_default();

    let (text_lead, text_cta) = if sent {
        (
            format!(
                "Invoice for {} has been finalized and sent to the customer (net-30)",
                account.name
            ),
            "View the invoice here:",
        )
    } else {
        (
            format!("Draft invoice for {} is ready for review", account.name),
            "Review and send the draft invoice here:",
        )
    };

    let text = format!(
        "{lead}.\n\
         {text_caution}\
         \n\
         Period (issued): {period}\n\
         Committed cycle (advance): {committed_period}\n\
         Overage window (arrears): {p_start} -> {p_end}\n\
         \n\
         Usage this cycle:\n\
         - Consumed:  {consumed} units\n\
         - Included:  {included} units\n\
         - Overage:   {over} units\n\
         \n\
         Charges:\n\
         - Committed monthly fee: {committed}\n\
         {text_extra_charges}\
         - Overage @ {overage_rate}/unit: {overage}\n\
         - TOTAL: {total}\n\
         \n\
         {cta}\n\
         {url}\n\
         \n\
         (Invoice goes to {invoice_cust}; credits/usage are on payer {payer_cust}.)\n\
         The payer's credit buffer has been topped back up to ${target}.\n",
        lead = text_lead,
        period = inv.period_key,
        committed_period = inv.committed_period,
        p_start = inv.period_start,
        p_end = inv.period_end,
        consumed = inv.consumed_units,
        included = inv.included_units,
        over = inv.overage_units,
        committed = committed,
        text_extra_charges = text_extra_charges,
        overage_rate = overage_rate,
        overage = overage,
        total = total,
        cta = text_cta,
        url = invoice_url,
        invoice_cust = account.invoice_customer_id,
        payer_cust = account.payer_customer_id,
        target = account.target_credit_cents / 100,
        text_caution = text_caution,
    );

    let escaped_name = html_escape(&account.name);
    let (html_heading, html_cta) = if sent {
        (
            format!("Invoice for {escaped_name} has been finalized and sent to the customer"),
            "View the invoice in Stripe →",
        )
    } else {
        (
            format!("Draft invoice for {escaped_name} is ready for review"),
            "Review &amp; send the draft invoice in Stripe →",
        )
    };

    let html = format!(
        "<h2>{heading}</h2>\
         {html_caution}\
         <table cellpadding=\"4\">\
           <tr><td><b>Period (issued)</b></td><td>{period}</td></tr>\
           <tr><td><b>Committed cycle (advance)</b></td><td>{committed_period}</td></tr>\
           <tr><td><b>Overage window (arrears)</b></td><td>{p_start} → {p_end}</td></tr>\
         </table>\
         <h3>Usage this cycle</h3>\
         <table cellpadding=\"4\">\
           <tr><td>Consumed</td><td align=\"right\">{consumed} units</td></tr>\
           <tr><td>Included</td><td align=\"right\">{included} units</td></tr>\
           <tr><td>Overage</td><td align=\"right\">{over} units</td></tr>\
         </table>\
         <h3>Charges</h3>\
         <table cellpadding=\"4\">\
           <tr><td>Committed monthly fee</td><td align=\"right\">{committed}</td></tr>\
           {html_extra_charges}\
           <tr><td>Overage @ {overage_rate}/unit</td><td align=\"right\">{overage}</td></tr>\
           <tr><td><b>Total</b></td><td align=\"right\"><b>{total}</b></td></tr>\
         </table>\
         <p><a href=\"{url}\">{cta}</a></p>\
         <p style=\"color:#666;font-size:12px\">Invoice goes to {invoice_cust}; credits/usage \
         are on payer {payer_cust}. The payer's credit buffer has been topped back up to \
         ${target}.</p>",
        heading = html_heading,
        period = inv.period_key,
        committed_period = inv.committed_period,
        p_start = inv.period_start,
        p_end = inv.period_end,
        consumed = inv.consumed_units,
        included = inv.included_units,
        over = inv.overage_units,
        committed = committed,
        html_extra_charges = html_extra_charges,
        overage_rate = overage_rate,
        overage = overage,
        total = total,
        cta = html_cta,
        url = html_escape(invoice_url),
        invoice_cust = html_escape(&account.invoice_customer_id),
        payer_cust = html_escape(&account.payer_customer_id),
        target = account.target_credit_cents / 100,
        html_caution = html_caution,
    );

    (subject, html, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::OffsetDateTime;
    use time::macros::date;

    fn sample_account() -> EnterpriseAccount {
        EnterpriseAccount {
            id: 1,
            name: "Acme & Co <Test>".to_string(),
            payer_customer_id: "cus_payer_test".to_string(),
            invoice_customer_id: "cus_inv_test".to_string(),
            committed_fee_cents: 500_000,
            included_units: 1_000_000,
            overage_rate_hundredths_cent_per_unit: 50,
            target_credit_cents: 10_000_000,
            billing_anchor_day: 15,
            notify_email: "ops@example.com".to_string(),
            auto_send: true,
            term_start: Some(date!(2026 - 06 - 15)),
            term_end: Some(date!(2027 - 06 - 15)),
            baseline_granted_at: Some(OffsetDateTime::UNIX_EPOCH),
            baseline_attempted_at: Some(OffsetDateTime::UNIX_EPOCH),
        }
    }

    fn sample_invoice() -> EnterpriseInvoice {
        EnterpriseInvoice {
            id: 10,
            enterprise_account_id: 1,
            period_key: "2026-12".to_string(),
            period_start: date!(2026 - 11 - 15),
            period_end: date!(2026 - 12 - 15),
            committed_period: "2026-12-15 → 2027-01-15".to_string(),
            consumed_units: 1_200_000,
            included_units: 1_000_000,
            overage_units: 200_000,
            committed_fee_cents: 500_000,
            overage_cents: 100_000,
            recurring_charges_cents: 255_000,
            total_cents: 855_000,
            stripe_invoice_id: Some("in_test123".to_string()),
            regrant_balance_txn_id: Some("cbtxn_test".to_string()),
            finalized_at: Some(OffsetDateTime::UNIX_EPOCH),
            status: "sent".to_string(),
            created_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn render_includes_extra_line_items_dynamic_rate_and_html_escaping() {
        let account = sample_account();
        let inv = sample_invoice();
        let items = vec![
            EnterpriseInvoiceLineItem {
                id: 1,
                enterprise_invoice_id: 10,
                recurring_charge_id: Some(7),
                item_key: "rc:7:prorated".to_string(),
                description: "Region & Node <A> — prorated 21/30 days (2026-11-24 → 2026-12-15)"
                    .to_string(),
                amount_cents: 105_000,
                period_start: date!(2026 - 11 - 24),
                period_end: date!(2026 - 12 - 15),
            },
            EnterpriseInvoiceLineItem {
                id: 2,
                enterprise_invoice_id: 10,
                recurring_charge_id: Some(7),
                item_key: "rc:7:advance".to_string(),
                description: "Region & Node <A> (2026-12-15 → 2027-01-15)".to_string(),
                amount_cents: 150_000,
                period_start: date!(2026 - 12 - 15),
                period_end: date!(2027 - 01 - 15),
            },
        ];

        let (subject, html, text) = render_invoice_email(
            &account,
            &inv,
            &items,
            "https://dashboard.stripe.com/invoices/in_test123",
            true,
        );

        assert_eq!(
            subject,
            "[Lit] Acme & Co <Test> — invoice 2026-12 sent ($8550.00)"
        );
        assert!(text.contains("- Committed monthly fee: $5000.00\n"));
        assert!(text.contains(
            "- Region & Node <A> — prorated 21/30 days (2026-11-24 → 2026-12-15): $1050.00\n"
        ));
        assert!(text.contains("- Region & Node <A> (2026-12-15 → 2027-01-15): $1500.00\n"));
        assert!(text.contains("- Overage @ $0.005/unit: $1000.00\n"));
        assert!(text.contains("- TOTAL: $8550.00\n"));

        assert!(html.contains("Acme &amp; Co &lt;Test&gt;"));
        assert!(html.contains(
            "<tr><td>Region &amp; Node &lt;A&gt; — prorated 21/30 days (2026-11-24 → 2026-12-15)</td><td align=\"right\">$1050.00</td></tr>"
        ));
        assert!(html.contains("Overage @ $0.005/unit"));
        assert!(!html.contains("<A>"));
    }
}
