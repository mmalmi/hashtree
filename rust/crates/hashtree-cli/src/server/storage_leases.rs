//! HTTP endpoints for fixed-term prepaid logical storage quota leases:
//! - `GET /storage/terms`
//! - `POST /storage/quote`
//! - `POST /storage/purchase`
//! - `GET /storage/grants`
//!
//! Upload/download/delete of ciphertext blobs remains standard signed Blossom.
//! Recovery roots and decryption keys stay strictly with consumers.

use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, Response, StatusCode},
    response::IntoResponse,
    Json,
};
use hashtree_buckets::{BucketError, LeasePlan, PurchaseRequest, QuoteRequest, RestoreTerms};
use hashtree_core::from_hex;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::auth::AppState;
use super::blossom::verify_blossom_auth;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoragePlanOffer {
    pub plan_id: String,
    pub label: String,
    pub bucket: String,
    pub quota_bytes: u64,
    pub term_secs: u64,
    pub price_sat: u64,
    pub restore_terms: RestoreTerms,
    pub available_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageTermsResponse {
    pub provider_id: String,
    pub accepted_mints: Vec<String>,
    pub quote_ttl_secs: u64,
    pub plans: Vec<StoragePlanOffer>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuoteHttpRequest {
    pub plan_id: String,
    #[serde(default)]
    pub renew_grant_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PurchaseHttpRequest {
    pub purchase_id: String,
    pub quote_id: String,
    pub mint_url: String,
    pub token: String,
}

fn json_response(status: StatusCode, body: serde_json::Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn retryable_json_response(status: StatusCode, error: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::RETRY_AFTER, "1")
        .body(Body::from(
            json!({ "error": error, "retryable": true }).to_string(),
        ))
        .unwrap()
}

fn verify_lease_caller(headers: &HeaderMap, action: &str) -> Result<[u8; 32], Response<Body>> {
    let auth = match verify_blossom_auth(headers, action, None) {
        Ok(auth) => auth,
        Err((status, reason)) => return Err(json_response(status, json!({ "error": reason }))),
    };
    from_hex(&auth.pubkey).map_err(|_| {
        json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid pubkey" }),
        )
    })
}

fn map_bucket_error(err: BucketError) -> Response<Body> {
    match err {
        BucketError::PhysicalCapacityExceeded {
            required,
            available,
        } => json_response(
            StatusCode::INSUFFICIENT_STORAGE,
            json!({
                "error": "Insufficient physical storage capacity for requested quota",
                "requested_bytes": required,
                "available_bytes": available,
            }),
        ),
        BucketError::QuotaExceeded { required, quota } => json_response(
            StatusCode::INSUFFICIENT_STORAGE,
            json!({
                "error": format!("Requested quota {quota} bytes is below used {required} bytes"),
                "required_bytes": required,
                "quota_bytes": quota,
            }),
        ),
        BucketError::GrantNotFound(id) => json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": format!("Unknown grant: {id}") }),
        ),
        BucketError::BucketNotFound(name) => json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": format!("Unknown bucket: {name}") }),
        ),
        BucketError::InvalidQuote(reason) => {
            json_response(StatusCode::BAD_REQUEST, json!({ "error": reason }))
        }
        BucketError::PaymentRejected(reason) => {
            json_response(StatusCode::PAYMENT_REQUIRED, json!({ "error": reason }))
        }
        BucketError::PaymentUnavailable(reason) => {
            retryable_json_response(StatusCode::SERVICE_UNAVAILABLE, &reason)
        }
        BucketError::TokenReplay => json_response(
            StatusCode::CONFLICT,
            json!({ "error": "Cashu token was already used for another purchase" }),
        ),
        BucketError::PurchaseConflict(reason) => {
            json_response(StatusCode::CONFLICT, json!({ "error": reason }))
        }
        other => json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": other.to_string() }),
        ),
    }
}

/// `GET /storage/terms` - Advertise available fixed-term storage plans,
/// accepted Cashu mints, restore/grace terms, and current sellable capacity.
pub async fn get_storage_terms(State(state): State<AppState>) -> impl IntoResponse {
    let (Some(buckets), Some(offer)) = (state.buckets.as_deref(), state.lease_offer.as_deref())
    else {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": "Paid storage leases are not enabled on this node" }),
        );
    };

    let stores = buckets.list_stores();
    let bucket_list = buckets.list_buckets();
    let plans = offer
        .plans
        .iter()
        .map(|plan: &LeasePlan| {
            let available_bytes = bucket_list
                .iter()
                .find(|b| b.name == plan.bucket)
                .and_then(|b| stores.iter().find(|s| s.store_id == b.store_id))
                .and_then(|s| s.available_sellable_bytes)
                .unwrap_or(0);
            StoragePlanOffer {
                plan_id: plan.plan_id.clone(),
                label: plan.label.clone(),
                bucket: plan.bucket.clone(),
                quota_bytes: plan.quota_bytes,
                term_secs: plan.term_secs,
                price_sat: plan.price_sat,
                restore_terms: plan.restore_terms.clone(),
                available_bytes,
            }
        })
        .collect();

    let resp = StorageTermsResponse {
        provider_id: offer.provider_id.clone(),
        accepted_mints: offer.accepted_mints.clone(),
        quote_ttl_secs: offer.quote_ttl_secs,
        plans,
    };
    json_response(StatusCode::OK, serde_json::to_value(resp).unwrap())
}

/// `POST /storage/quote` - Reserve incremental physical capacity and issue a
/// fixed-term storage lease quote BEFORE the buyer spends Cashu funds.
pub async fn post_storage_quote(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<QuoteHttpRequest>,
) -> impl IntoResponse {
    let (Some(buckets), Some(offer)) = (state.buckets.as_deref(), state.lease_offer.as_deref())
    else {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": "Paid storage leases are not enabled on this node" }),
        );
    };
    let owner_pubkey = match verify_lease_caller(&headers, "lease-quote") {
        Ok(pk) => pk,
        Err(resp) => return resp,
    };

    let quote_req = QuoteRequest {
        plan_id: req.plan_id,
        owner_pubkey,
        renew_grant_id: req.renew_grant_id,
    };
    match buckets.create_lease_quote(&quote_req, offer) {
        Ok(quote) => json_response(StatusCode::OK, serde_json::to_value(quote).unwrap()),
        Err(err) => map_bucket_error(err),
    }
}

/// `POST /storage/purchase` - Crash-safe, idempotent Cashu settlement of a
/// quoted storage lease (`one purchase_id -> one grant -> one debit`).
pub async fn post_storage_purchase(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<PurchaseHttpRequest>,
) -> impl IntoResponse {
    let (Some(buckets), Some(_offer), Some(receiver)) = (
        state.buckets.as_deref(),
        state.lease_offer.as_deref(),
        state.lease_receiver.as_deref(),
    ) else {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": "Paid storage leases are not enabled on this node" }),
        );
    };
    let owner_pubkey = match verify_lease_caller(&headers, "lease-purchase") {
        Ok(pk) => pk,
        Err(resp) => return resp,
    };

    let purchase_req = PurchaseRequest {
        purchase_id: req.purchase_id,
        quote_id: req.quote_id,
        owner_pubkey,
        mint_url: req.mint_url,
        token: req.token,
    };
    match buckets.settle_lease_purchase(&purchase_req, receiver).await {
        Ok(receipt) => json_response(StatusCode::OK, serde_json::to_value(receipt).unwrap()),
        Err(err) => map_bucket_error(err),
    }
}

/// `GET /storage/grants` - Inspect caller's storage grants, usage, expiry, and
/// restore/grace terms.
pub async fn get_storage_grants(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let Some(buckets) = state.buckets.as_deref() else {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": "Storage buckets are not enabled on this node" }),
        );
    };
    let owner_pubkey = match verify_lease_caller(&headers, "lease-status") {
        Ok(pk) => pk,
        Err(resp) => return resp,
    };
    let grants = buckets.list_grants(Some(owner_pubkey));
    json_response(StatusCode::OK, json!({ "grants": grants }))
}
