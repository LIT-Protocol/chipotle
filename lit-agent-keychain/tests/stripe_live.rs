//! Opt-in Stripe TEST MODE contract test. Temporary provider objects are cleaned
//! up even if validation fails; local DB changes are rolled back. Never use live keys.
use anyhow::{ensure, Context, Result};
use lit_agent_keychain::{
    config::Config,
    crypto, db,
    stripe::{Stripe, VERSION},
    subscriptions,
};
use serde_json::Value;
use time::OffsetDateTime;
fn id(v: &Value) -> Result<String> {
    Ok(v["id"].as_str().context("missing Stripe object ID")?.into())
}
#[tokio::test]
#[ignore = "requires Stripe test key and a migrated dedicated local database"]
async fn stripe_test_mode_subscription_lifecycle() -> Result<()> {
    let secret = std::env::var("STRIPE_SECRET_KEY")?;
    ensure!(
        secret.starts_with("sk_test_") || secret.starts_with("rk_test_"),
        "test-mode key required"
    );
    let database = std::env::var("KEYCHAIN_TEST_DATABASE_URL")?;
    let url = reqwest::Url::parse(&database)?;
    ensure!(
        matches!(url.host_str(), Some("localhost" | "127.0.0.1")) && url.path().contains("test"),
        "dedicated loopback test DB required"
    );
    let cfg = Config {
        database_url: database.clone(),
        trusted_proxy_ips: vec![],
        peer_limit_multiplier: 1,
        public_base_url: "http://localhost:55441".into(),
        lit_api_url: "https://api.chipotle.litprotocol.com".into(),
        lit_execution_key: "unused".into(),
        chipotle_master_key: "unused".into(),
        usage_key_encryption_key: [0; 32],
        stripe_secret_key: secret.clone(),
        stripe_webhook_secret: "unused".into(),
        stripe_price_id: "price_unused".into(),
        stripe_portal_configuration: "bpc_unused".into(),
        stripe_api_url: "https://api.stripe.com".into(),
        contact_email: "unused@example.com".into(),
        network: "test".into(),
        google_client_id: None,
        daily_execution_limit: 1,
        hourly_ip_execution_limit: 1,
        daily_vault_execution_limit: 1,
        secure_cookies: false,
        web_dir: "unused".into(),
    };
    let mut stripe = Stripe::new(&cfg)?;
    let nonce = crypto::random_token();
    let pool = db::connect(&database).await?;
    let mut tx = pool.begin().await?;
    let vault = crypto::digest(&serde_json::json!({"test":nonce}))?;
    sqlx::query("INSERT INTO kc_vaults(id,authority,authority_cid) VALUES($1,'{}','fixture')")
        .bind(&vault)
        .execute(&mut *tx)
        .await?;
    let mut customer = None;
    let mut product = None;
    let mut price = None;
    let mut portal = None;
    let mut checkout = None;
    let mut renewal_clock = None;
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    let result: Result<()> = async {
        product = Some(id(&stripe
            .post(
                "/products",
                &[("name", "Keychain temporary contract test".into())],
                &format!("{nonce}-product"),
            )
            .await?)?);
        price = Some(id(&stripe
            .post(
                "/prices",
                &[
                    ("product", product.clone().unwrap()),
                    ("currency", "usd".into()),
                    ("unit_amount", "1000".into()),
                    ("recurring[interval]", "month".into()),
                ],
                &format!("{nonce}-price"),
            )
            .await?)?);
        portal = Some(id(&stripe
            .post(
                "/billing_portal/configurations",
                &[
                    ("metadata[keychain_contract_test]", nonce.clone()),
                    ("features[subscription_cancel][enabled]", "true".into()),
                    (
                        "features[subscription_cancel][mode]",
                        "at_period_end".into(),
                    ),
                    ("features[subscription_update][enabled]", "false".into()),
                    ("features[payment_method_update][enabled]", "true".into()),
                    ("features[invoice_history][enabled]", "true".into()),
                ],
                &format!("{nonce}-portal"),
            )
            .await?)?);
        stripe.price = price.clone().unwrap();
        stripe.portal_configuration = portal.clone().unwrap();
        stripe.validate_configuration().await?;
        customer = Some(id(&stripe
            .post(
                "/customers",
                &[
                    ("description", "Keychain temporary contract test".into()),
                    ("metadata[app]", "lit-agent-keychain".into()),
                    ("metadata[keychain_vault_id]", vault.clone()),
                ],
                &format!("{nonce}-customer"),
            )
            .await?)?);
        let customer_id = customer.clone().unwrap();
        subscriptions::lock(&mut tx, &vault)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        sqlx::query("UPDATE kc_subscriptions SET customer_id=$2 WHERE vault_id=$1")
            .bind(&vault)
            .bind(&customer_id)
            .execute(&mut *tx)
            .await?;
        let session = stripe
            .post(
                "/checkout/sessions",
                &[
                    ("mode", "subscription".into()),
                    ("customer", customer_id.clone()),
                    ("line_items[0][price]", stripe.price.clone()),
                    ("line_items[0][quantity]", "1".into()),
                    ("payment_method_types[0]", "card".into()),
                    (
                        "success_url",
                        "http://localhost:55441/?checkout=success".into(),
                    ),
                    ("cancel_url", "http://localhost:55441/".into()),
                    (
                        "subscription_data[metadata][app]",
                        "lit-agent-keychain".into(),
                    ),
                    (
                        "subscription_data[metadata][keychain_vault_id]",
                        vault.clone(),
                    ),
                ],
                &format!("{nonce}-checkout"),
            )
            .await?;
        checkout = Some(id(&session)?);
        ensure!(
            session["url"]
                .as_str()
                .is_some_and(|u| u.starts_with("https://checkout.stripe.com/")),
            "invalid checkout URL"
        );
        // Documented Stripe test payment method; no real card data or payment.
        let payment_method = id(&stripe
            .post(
                "/payment_methods/pm_card_visa/attach",
                &[("customer", customer_id.clone())],
                &format!("{nonce}-card"),
            )
            .await?)?;
        let sub = stripe
            .post(
                "/subscriptions",
                &[
                    ("customer", customer_id.clone()),
                    ("items[0][price]", stripe.price.clone()),
                    ("items[0][quantity]", "1".into()),
                    ("default_payment_method", payment_method),
                    ("payment_behavior", "error_if_incomplete".into()),
                    ("metadata[app]", "lit-agent-keychain".into()),
                    ("metadata[keychain_vault_id]", vault.clone()),
                ],
                &format!("{nonce}-subscription"),
            )
            .await?;
        let sub_id = id(&sub)?;
        for canceled in [false, true] {
            if canceled {
                stripe
                    .post(
                        &format!("/subscriptions/{sub_id}"),
                        &[("cancel_at_period_end", "true".into())],
                        &format!("{nonce}-cancel"),
                    )
                    .await?;
            }
            let current = subscriptions::lock(&mut tx, &vault)
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            subscriptions::sync_locked(&mut tx, &stripe, &vault, &current)
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let plan = subscriptions::lock(&mut tx, &vault)
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?
                .plan(OffsetDateTime::now_utc());
            ensure!(
                plan.active && plan.secret_limit == 1000 && plan.cancel_at_period_end == canceled,
                "incorrect paid entitlement from real Stripe response"
            );
        }
        let response = http
            .delete(format!("https://api.stripe.com/v1/subscriptions/{sub_id}"))
            .bearer_auth(&secret)
            .header("Stripe-Version", VERSION)
            .send()
            .await?;
        ensure!(
            response.status().is_success(),
            "test subscription cancellation failed"
        );
        let current = subscriptions::lock(&mut tx, &vault)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        subscriptions::sync_locked(&mut tx, &stripe, &vault, &current)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(
            !subscriptions::lock(&mut tx, &vault)
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?
                .plan(OffsetDateTime::now_utc())
                .active,
            "canceled Stripe subscription remained active"
        );
        verify_clock_renewal(&stripe, &mut tx, &nonce, &mut renewal_clock).await?;
        Ok(())
    }
    .await;
    eprintln!("Stripe contract result: {result:?}");
    let mut cleanup_failed = false;
    // Deleting the clock deletes its isolated customers and cancels their subscriptions.
    if let Some(clock) = renewal_clock {
        let response = http
            .delete(format!(
                "https://api.stripe.com/v1/test_helpers/test_clocks/{clock}"
            ))
            .bearer_auth(&secret)
            .header("Stripe-Version", VERSION)
            .send()
            .await;
        if !matches!(&response, Ok(r) if r.status().is_success()) {
            eprintln!("Test clock cleanup failed: {clock}");
            cleanup_failed = true;
        }
    }
    if let Some(id) = checkout {
        let cleanup = stripe
            .post(
                &format!("/checkout/sessions/{id}/expire"),
                &[],
                &format!("{nonce}-expire"),
            )
            .await;
        if let Err(error) = cleanup {
            eprintln!("Checkout cleanup {id}: {error}");
            cleanup_failed = true;
        }
    }
    if let Some(id) = customer {
        let response = http
            .delete(format!("https://api.stripe.com/v1/customers/{id}"))
            .bearer_auth(&secret)
            .header("Stripe-Version", VERSION)
            .send()
            .await;
        if !matches!(&response,Ok(r) if r.status().is_success()) {
            eprintln!("Customer cleanup failed: {id}");
            cleanup_failed = true;
        }
    }
    for (kind, object) in [
        ("prices", price),
        ("products", product),
        ("billing_portal/configurations", portal),
    ] {
        if let Some(id) = object {
            // Stripe's first portal configuration can be the sandbox default.
            // Preserve and label that shared fixture instead of removing it.
            if kind == "billing_portal/configurations" {
                match stripe.get(&format!("/{kind}/{id}"), &[]).await {
                    Ok(value) if value["is_default"] == true => {
                        if stripe
                            .post(
                                &format!("/{kind}/{id}"),
                                &[("metadata[keychain_contract_test_default]", "true".into())],
                                &format!("{nonce}-label-default"),
                            )
                            .await
                            .is_err()
                        {
                            cleanup_failed = true;
                        }
                        eprintln!("Retained labelled default TEST portal configuration: {id}");
                        continue;
                    }
                    Err(error) => {
                        eprintln!("Portal lookup {id}: {error}");
                        cleanup_failed = true;
                        continue;
                    }
                    _ => {}
                }
            }
            let cleanup = stripe
                .post(
                    &format!("/{kind}/{id}"),
                    &[("active", "false".into())],
                    &format!("{nonce}-archive-{kind}"),
                )
                .await;
            if let Err(error) = cleanup {
                eprintln!("Cleanup {kind} {id}: {error}");
                cleanup_failed = true;
            }
        }
    }
    tx.rollback().await?;
    ensure!(
        !cleanup_failed,
        "Stripe test cleanup incomplete; inspect temporary contract-test objects"
    );
    result
}

// Stripe's documented test-clock renewal creates a draft invoice at the period
// boundary. Inspect real provider objects and evaluate entitlement at frozen_time,
// never at this machine's wall clock. See docs.stripe.com/billing/testing/test-clocks.
async fn verify_clock_renewal(
    stripe: &Stripe,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    nonce: &str,
    cleanup_clock: &mut Option<String>,
) -> Result<()> {
    let frozen = OffsetDateTime::now_utc().unix_timestamp();
    let clock = id(&stripe
        .post(
            "/test_helpers/test_clocks",
            &[
                ("frozen_time", frozen.to_string()),
                ("name", "Keychain renewal contract".into()),
            ],
            &format!("{nonce}-renewal-clock"),
        )
        .await?)?;
    *cleanup_clock = Some(clock.clone());
    let vault = crypto::digest(&serde_json::json!({"renewal_test":nonce}))?;
    sqlx::query("INSERT INTO kc_vaults(id,authority,authority_cid) VALUES($1,'{}','fixture')")
        .bind(&vault)
        .execute(&mut **tx)
        .await?;
    let customer = stripe
        .post(
            "/customers",
            &[
                ("test_clock", clock.clone()),
                ("metadata[app]", "lit-agent-keychain".into()),
                ("metadata[keychain_vault_id]", vault.clone()),
            ],
            &format!("{nonce}-renewal-customer"),
        )
        .await?;
    ensure!(
        customer["livemode"] == false,
        "clock customer must be in test mode"
    );
    let customer = id(&customer)?;
    subscriptions::lock(tx, &vault)
        .await
        .map_err(|_| anyhow::anyhow!("local subscription setup failed"))?;
    sqlx::query("UPDATE kc_subscriptions SET customer_id=$2 WHERE vault_id=$1")
        .bind(&vault)
        .bind(&customer)
        .execute(&mut **tx)
        .await?;
    let payment = id(&stripe
        .post(
            "/payment_methods/pm_card_visa/attach",
            &[("customer", customer.clone())],
            &format!("{nonce}-renewal-card"),
        )
        .await?)?;
    let subscription = stripe
        .post(
            "/subscriptions",
            &[
                ("customer", customer),
                ("items[0][price]", stripe.price.clone()),
                ("items[0][quantity]", "1".into()),
                ("default_payment_method", payment),
                ("payment_behavior", "error_if_incomplete".into()),
                ("metadata[app]", "lit-agent-keychain".into()),
                ("metadata[keychain_vault_id]", vault.clone()),
            ],
            &format!("{nonce}-renewal-subscription"),
        )
        .await?;
    let subscription_id = id(&subscription)?;
    let boundary = subscription["items"]["data"][0]["current_period_end"]
        .as_i64()
        .context("missing period end")?;
    let initial = sync_clock_plan(tx, stripe, &vault, frozen).await?;
    ensure!(
        initial.active && initial.paid_until == Some(boundary),
        "initial payment must establish paid boundary"
    );

    let renewal_time = advance_clock(stripe, &clock, boundary + 1, nonce).await?;
    let renewal = stripe
        .get(
            &format!("/subscriptions/{subscription_id}"),
            &[("expand[]", "latest_invoice".into())],
        )
        .await?;
    let invoice = &renewal["latest_invoice"];
    ensure!(
        invoice["status"] == "draft" && invoice["billing_reason"] == "subscription_cycle",
        "expected real renewal draft invoice"
    );
    let invoice_id = id(invoice)?;
    // Hold this test invoice in draft to exercise the maximum grace without
    // depending on sandbox webhook delivery or automatic finalization delays.
    stripe
        .post(
            &format!("/invoices/{invoice_id}"),
            &[("auto_advance", "false".into())],
            &format!("{nonce}-hold-draft"),
        )
        .await?;
    let draft = sync_clock_plan(tx, stripe, &vault, renewal_time).await?;
    ensure!(
        draft.active && draft.status == "renewal_pending" && draft.paid_until == Some(boundary),
        "draft renewal must retain bounded access without extending paid boundary"
    );
    let beyond_grace = advance_clock(stripe, &clock, boundary + 7201, nonce).await?;
    let expired = sync_clock_plan(tx, stripe, &vault, beyond_grace).await?;
    ensure!(
        !expired.active && expired.paid_until == Some(boundary),
        "unpaid draft must not extend grace indefinitely"
    );
    let finalized = stripe
        .post(
            &format!("/invoices/{invoice_id}/finalize"),
            &[("auto_advance", "false".into())],
            &format!("{nonce}-finalize-renewal"),
        )
        .await?;
    if finalized["status"] != "paid" {
        stripe
            .post(
                &format!("/invoices/{invoice_id}/pay"),
                &[],
                &format!("{nonce}-pay-renewal"),
            )
            .await?;
    }
    let paid = sync_clock_plan(tx, stripe, &vault, beyond_grace).await?;
    ensure!(
        paid.active && paid.status == "active" && paid.paid_until.is_some_and(|end| end > boundary),
        "paid renewal must restore full new-period entitlement"
    );
    Ok(())
}
async fn sync_clock_plan(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    stripe: &Stripe,
    vault: &str,
    frozen: i64,
) -> Result<subscriptions::Plan> {
    let current = subscriptions::lock(tx, vault)
        .await
        .map_err(|_| anyhow::anyhow!("local subscription lookup failed"))?;
    subscriptions::sync_locked(tx, stripe, vault, &current)
        .await
        .map_err(|_| anyhow::anyhow!("Stripe reconciliation failed"))?;
    Ok(subscriptions::lock(tx, vault)
        .await
        .map_err(|_| anyhow::anyhow!("local subscription lookup failed"))?
        .plan(OffsetDateTime::from_unix_timestamp(frozen)?))
}
async fn advance_clock(stripe: &Stripe, clock: &str, frozen: i64, nonce: &str) -> Result<i64> {
    stripe
        .post(
            &format!("/test_helpers/test_clocks/{clock}/advance"),
            &[("frozen_time", frozen.to_string())],
            &format!("{nonce}-clock-{frozen}"),
        )
        .await?;
    for _ in 0..60 {
        let state = stripe
            .get(&format!("/test_helpers/test_clocks/{clock}"), &[])
            .await?;
        if state["status"] == "ready" {
            let actual = state["frozen_time"]
                .as_i64()
                .context("missing clock time")?;
            ensure!(actual == frozen, "clock advanced to wrong boundary");
            return Ok(actual);
        }
        ensure!(
            state["status"] == "advancing",
            "test clock failed to advance"
        );
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    anyhow::bail!("test clock did not settle within two minutes")
}
