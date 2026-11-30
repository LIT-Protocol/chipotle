use std::sync::Arc;

use crate::core::v1::helpers::api_status::{ApiResult, ApiStatus, ErrMessage};
use crate::core::v1::helpers::open_api_response::OpenApiResponse;
use crate::core::v1::models::request::{ConfirmPaymentRequest, CreatePaymentIntentRequest};
use crate::core::v1::models::response::{
    AccountOpResponse, BillingBalanceResponse, CreatePaymentIntentResponse, StripeConfigResponse,
};
use crate::stripe::{self, StripeState};
use lit_billing_core::billing_auth::{BillingAuth, BillingOwnerAuth};
use rocket::State;
use rocket::serde::json::Json;
use rocket::{get, post};
use rocket_okapi::openapi;

pub(super) fn billing_disabled_err() -> ApiStatus {
    ApiStatus::internal_server_error(
        anyhow::anyhow!("Stripe billing is not configured on this node"),
        "Billing not configured",
    )
}

/// Map wallet resolution errors to the correct HTTP status.
///
/// An API key that resolves to no account (typed [`UnknownApiKey`] or a
/// contract revert for a missing account) → 401.
/// Everything else (RPC failures, timeouts) → 500.
///
/// [`UnknownApiKey`]: crate::accounts::UnknownApiKey
fn wallet_resolution_err(e: anyhow::Error) -> ApiStatus {
    let msg = e.to_string();
    let unknown_key = e.downcast_ref::<crate::accounts::UnknownApiKey>().is_some()
        || msg.contains("AccountDoesNotExist")
        // Legacy string form of the typed error, still produced by
        // `get_account_wallet_address` and matched for defense-in-depth.
        || msg.contains("account has no wallet address");
    if unknown_key {
        ApiStatus::unauthorized("Invalid API key — it does not resolve to any account")
    } else {
        // Log the underlying error for internal diagnostics without exposing details to clients.
        eprintln!("wallet_resolution_err internal failure: {e:?}");
        ApiStatus::internal_server_error(
            anyhow::anyhow!("internal billing lookup error"),
            "Billing lookup failed",
        )
    }
}

/// GET /billing/stripe_config — returns the Stripe publishable key.
/// No auth required; the publishable key is safe to expose.
#[openapi(tag = "Billing")]
#[get("/billing/stripe_config")]
pub(super) async fn billing_stripe_config(
    stripe_state: &State<Option<Arc<StripeState>>>,
) -> OpenApiResponse<StripeConfigResponse, ErrMessage> {
    let result = match stripe_state.inner() {
        Some(s) => Ok(StripeConfigResponse {
            publishable_key: s.publishable_key.clone(),
        }),
        None => Err(billing_disabled_err()),
    };
    OpenApiResponse {
        response: ApiResult(result).into(),
    }
}

/// GET /billing/balance — returns the current credit balance for the authenticated user.
///
/// `force=true` drops the cached balance before reading so a credit added
/// directly in Stripe surfaces immediately, without waiting out the 10-minute
/// cache TTL or having to run a Lit Action. A plain re-read is not enough: the
/// stale-while-revalidate background refresh deliberately ignores credit
/// *increases* (it only adopts a balance that went up, to preserve optimistic
/// charge decrements), so the cache must be invalidated to pick up a top-up.
#[openapi(tag = "Billing")]
#[get("/billing/balance?<force>")]
pub(super) async fn billing_balance(
    auth: BillingAuth,
    stripe_state: &State<Option<Arc<StripeState>>>,
    force: Option<bool>,
) -> OpenApiResponse<BillingBalanceResponse, ErrMessage> {
    let result = billing_balance_impl(
        auth.identity_string(),
        stripe_state.inner(),
        force.unwrap_or(false),
    )
    .await;
    OpenApiResponse {
        response: ApiResult(result).into(),
    }
}

async fn billing_balance_impl(
    api_key: &str,
    stripe_state: &Option<Arc<StripeState>>,
    force: bool,
) -> Result<BillingBalanceResponse, ApiStatus> {
    let stripe = stripe_state.as_ref().ok_or_else(billing_disabled_err)?;
    let wallet = stripe::resolve_wallet_address(api_key, stripe)
        .await
        .map_err(wallet_resolution_err)?;
    let customer_id = stripe::get_customer_by_wallet(&wallet, stripe)
        .await
        .map_err(|e| ApiStatus::internal_server_error(e, "Stripe error"))?;
    if force {
        // Force the next read through to Stripe (inline fetch on cache miss).
        stripe.invalidate_balance_cache(&customer_id).await;
    }
    let balance = stripe::get_credit_balance(&customer_id, stripe)
        .await
        .map_err(|e| ApiStatus::internal_server_error(e, "Stripe error"))?;
    let credits = -balance;
    let display = if credits <= 0 {
        "No credits".to_string()
    } else {
        format!("{} credit", stripe::cents_to_display(credits))
    };
    Ok(BillingBalanceResponse {
        balance_cents: balance,
        balance_display: display,
    })
}

/// POST /billing/create_payment_intent — creates a Stripe PaymentIntent and returns
/// the client_secret for use with Stripe.js `confirmCardPayment`.
#[openapi(tag = "Billing")]
#[post("/billing/create_payment_intent", format = "json", data = "<req>")]
pub(super) async fn billing_create_payment_intent(
    auth: BillingOwnerAuth,
    stripe_state: &State<Option<Arc<StripeState>>>,
    req: Json<CreatePaymentIntentRequest>,
) -> OpenApiResponse<CreatePaymentIntentResponse, ErrMessage> {
    let result =
        billing_create_payment_intent_impl(auth.identity_string(), stripe_state.inner(), req).await;
    OpenApiResponse {
        response: ApiResult(result).into(),
    }
}

async fn billing_create_payment_intent_impl(
    api_key: &str,
    stripe_state: &Option<Arc<StripeState>>,
    req: Json<CreatePaymentIntentRequest>,
) -> Result<CreatePaymentIntentResponse, ApiStatus> {
    let stripe = stripe_state.as_ref().ok_or_else(billing_disabled_err)?;
    let wallet = stripe::resolve_wallet_address(api_key, stripe)
        .await
        .map_err(wallet_resolution_err)?;
    let (client_secret, payment_intent_id) =
        stripe::create_payment_intent(&wallet, req.amount_cents, stripe)
            .await
            .map_err(|e| ApiStatus::internal_server_error(e, "Stripe error"))?;
    Ok(CreatePaymentIntentResponse {
        client_secret,
        payment_intent_id,
    })
}

/// POST /billing/confirm_payment — verifies a succeeded PaymentIntent and credits the account.
#[openapi(tag = "Billing")]
#[post("/billing/confirm_payment", format = "json", data = "<req>")]
pub(super) async fn billing_confirm_payment(
    auth: BillingOwnerAuth,
    stripe_state: &State<Option<Arc<StripeState>>>,
    req: Json<ConfirmPaymentRequest>,
) -> OpenApiResponse<AccountOpResponse, ErrMessage> {
    let result =
        billing_confirm_payment_impl(auth.identity_string(), stripe_state.inner(), req).await;
    OpenApiResponse {
        response: ApiResult(result).into(),
    }
}

async fn billing_confirm_payment_impl(
    api_key: &str,
    stripe_state: &Option<Arc<StripeState>>,
    req: Json<ConfirmPaymentRequest>,
) -> Result<AccountOpResponse, ApiStatus> {
    // Checked first: the id names the credit's idempotency key, and a
    // non-canonical spelling still retrieves the same PaymentIntent.
    if !lit_billing_core::ids::is_payment_intent_id(&req.payment_intent_id) {
        return Err(ApiStatus::bad_request(
            anyhow::anyhow!("payment_intent_id is not a canonical PaymentIntent id"),
            "payment_intent_id is not a PaymentIntent id",
        ));
    }
    let stripe = stripe_state.as_ref().ok_or_else(billing_disabled_err)?;
    let wallet = stripe::resolve_wallet_address(api_key, stripe)
        .await
        .map_err(wallet_resolution_err)?;
    stripe::confirm_payment_and_credit(&req.payment_intent_id, &wallet, stripe)
        .await
        .map_err(confirmation_err)?;
    Ok(AccountOpResponse { success: true })
}

fn confirmation_err(e: anyhow::Error) -> ApiStatus {
    if e.is::<stripe::IneligibleManualTopup>() {
        ApiStatus::bad_request(e, "Invalid payment for manual confirmation")
    } else {
        ApiStatus::internal_server_error(e, "Stripe error")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rocket::http::Status;

    #[test]
    fn ineligible_manual_topup_returns_a_client_error() {
        assert_eq!(
            confirmation_err(stripe::IneligibleManualTopup.into()).status,
            Status::BadRequest
        );
        assert_eq!(
            confirmation_err(anyhow::anyhow!("Stripe unavailable")).status,
            Status::InternalServerError
        );
    }

    /// A missing account must map to 401 (the key resolves to no account),
    /// not 500. The wallet-lookup helpers run the contract revert through
    /// `decode_contract_revert`, so the error string contains the
    /// `AccountDoesNotExist` error name — this asserts the substring match
    /// still routes it to an auth error.
    #[test]
    fn account_does_not_exist_maps_to_401() {
        let err = anyhow::anyhow!("Contract error: AccountDoesNotExist (0xd4a84737...)");
        assert_eq!(wallet_resolution_err(err).status, Status::Unauthorized);
    }

    #[test]
    fn missing_wallet_address_maps_to_401() {
        let err = anyhow::anyhow!("account has no wallet address");
        assert_eq!(wallet_resolution_err(err).status, Status::Unauthorized);
    }

    /// The typed form (what `get_billing_wallet_address` actually returns for
    /// a zero billing wallet) also maps to 401.
    #[test]
    fn typed_unknown_api_key_maps_to_401() {
        let err = anyhow::Error::new(crate::accounts::UnknownApiKey);
        assert_eq!(wallet_resolution_err(err).status, Status::Unauthorized);
    }

    /// RPC/transport failures (anything that isn't a known missing-account
    /// revert) stay 500 so transient infra problems aren't reported to clients
    /// as a bad API key.
    /// A non-canonical PaymentIntent id still retrieves the same intent from
    /// Stripe but yields a different credit idempotency key, which reopens the
    /// concurrent double-credit window the key exists to close. It must be
    /// refused before anything else, including when billing is unconfigured, so
    /// this needs no Stripe state.
    #[tokio::test]
    async fn confirm_payment_refuses_non_canonical_pi_ids_first() {
        for id in [
            "x/../pi_3MtwBwLkdIwHu7ix28a3tqPa",
            "./pi_3MtwBwLkdIwHu7ix28a3tqPa",
            "pi_3MtwBwLkdIwHu7ix28a3tqPa/.",
            "pi_3MtwBwLkdIwHu7ix28a3tqPa?expand[]=customer",
            "%70i_3MtwBwLkdIwHu7ix28a3tqPa",
        ] {
            let req = Json(ConfirmPaymentRequest {
                payment_intent_id: id.to_string(),
            });
            let status = billing_confirm_payment_impl("unused", &None, req)
                .await
                .map(|_| ())
                .unwrap_err()
                .status;
            assert_eq!(status, Status::BadRequest, "{id:?}");
        }
    }

    #[test]
    fn other_errors_map_to_500() {
        let err = anyhow::anyhow!("error sending request: connection refused");
        assert_eq!(
            wallet_resolution_err(err).status,
            Status::InternalServerError
        );
    }
}
