//! The payment provider's webhook. An order is accepted here and nowhere else, so an order that
//! wasn't paid for can't reach a kitchen.

pub mod signature;

use axum::{Json, body::Bytes, extract::State, http::HeaderMap};
use chrono::Utc;
use serde::Serialize;
use serde_json::{Value, json};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    error::{ApiError, ApiResult, ErrorBody},
    input,
    orders::{self, Actor, Order, paise, rupees, status::Status},
    state::AppState,
};

#[derive(ToSchema)]
#[allow(dead_code)] // Documents the body.
pub struct PaymentEvent {
    /// The provider's id for this event. The same id is processed once.
    #[schema(example = "evt_1")]
    id: String,
    #[schema(example = "payment.succeeded")]
    r#type: String,
    data: PaymentData,
}

#[derive(ToSchema)]
#[allow(dead_code)]
pub struct PaymentData {
    order_id: Uuid,
    /// In rupees. Must equal the order's `total`.
    #[schema(example = 498)]
    amount: f64,
}

#[derive(Serialize, ToSchema)]
pub struct Receipt {
    pub received: bool,
    /// Whether this event was already processed, so nothing was done.
    pub duplicate: bool,
    /// `accepted`, `already_paid`, `refund_due` (it was cancelled first) or `ignored`.
    #[schema(example = "accepted")]
    pub outcome: String,
    pub order_status: Option<Status>,
}

/// Payment webhook
///
/// Signed by the provider: `X-Signature: t=<unix seconds>,v1=<hex HMAC-SHA256(secret, "<t>.<raw body>")>`.
/// A wrong signature, or a timestamp more than 5 minutes from now, is refused. An event delivered
/// twice is processed once, and answered `200` with `duplicate: true` so the provider stops
/// retrying.
#[utoipa::path(post, path = "/api/payments/webhook", tag = "Payments", request_body = PaymentEvent,
    params(("X-Signature" = String, Header, example = "t=1798303524,v1=5257a869e7…")),
    responses(
        (status = 200, body = Receipt),
        (status = 401, description = "Forged, altered or replayed", body = ErrorBody),
        (status = 404, description = "No such order", body = ErrorBody),
        (status = 422, description = "The amount isn't the order's total, or a field is missing", body = ErrorBody)))]
pub async fn webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    raw: Bytes,
) -> ApiResult<Json<Receipt>> {
    // Over the bytes as they came: parsing and writing the JSON again could change them.
    let header = headers.get("x-signature").and_then(|value| value.to_str().ok());
    let config = &state.config;
    signature::verify(&config.webhook_secret, header, &raw, Utc::now(), config.webhook_tolerance)
        .map_err(|e| ApiError::unauthorized(e.to_string()))?;

    let event = input::parse_object(&raw)?;
    let event_id = input::required_text(&event, &["id"], 200)?;
    let kind = input::required_text(&event, &["type"], 100)?;
    if kind != "payment.succeeded" {
        let outcome = "ignored".to_owned();
        return Ok(Json(Receipt { received: true, duplicate: false, outcome, order_status: None }));
    }
    let data = event.get("data").unwrap_or(&Value::Null);
    let order_id = input::required_text(data, &["order_id"], 64)?;
    let order_id = Uuid::parse_str(order_id).map_err(|_| ApiError::not_found("order"))?;
    let amount = input::number(data, &["amount"])?
        .and_then(paise)
        .ok_or_else(|| ApiError::invalid("data.amount", "data.amount must be an amount in rupees"))?;

    let mut tx = state.db.begin().await?;
    // The order's lock also makes deliveries of one event take turns.
    let order = orders::lock(&mut tx, order_id).await?;
    let before: Option<String> = sqlx::query_scalar("SELECT outcome FROM payment_events WHERE id = $1")
        .bind(event_id)
        .fetch_optional(&mut *tx)
        .await?;
    if let Some(outcome) = before {
        let order_status = Some(order.status);
        return Ok(Json(Receipt { received: true, duplicate: true, outcome, order_status }));
    }
    if amount != order.total_paise {
        return Err(ApiError::new(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "amount_mismatch",
            "The amount paid isn't the order's total",
        )
        .details(json!({ "paid": rupees(amount), "total": rupees(order.total_paise) })));
    }

    let (order, outcome) = settle(&mut tx, order).await?;
    let recorded = sqlx::query(
        "INSERT INTO payment_events (id, order_id, amount_paise, outcome) VALUES ($1, $2, $3, $4)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(event_id)
    .bind(order_id)
    .bind(amount)
    .bind(outcome)
    .execute(&mut *tx)
    .await?;
    if recorded.rows_affected() == 0 {
        // The same event id arrived for another order at this moment. Nothing here is kept.
        return Err(ApiError::conflict("event_id_reused", "This event id belongs to another order"));
    }
    tx.commit().await?;

    if outcome == "accepted" {
        orders::changed(&state, &order).await;
    }
    let order_status = Some(order.status);
    Ok(Json(Receipt { received: true, duplicate: false, outcome: outcome.to_owned(), order_status }))
}

/// What a genuine payment does to its order.
async fn settle(tx: &mut sqlx::PgConnection, order: Order) -> ApiResult<(Order, &'static str)> {
    if order.payment_status != "PENDING" {
        return Ok((order, "already_paid"));
    }
    let (payment_status, outcome) = match order.status {
        Status::Cancelled => ("REFUND_DUE", "refund_due"),
        _ => ("PAID", "accepted"),
    };
    let order: Order = sqlx::query_as("UPDATE orders SET payment_status = $2 WHERE id = $1 RETURNING *")
        .bind(order.id)
        .bind(payment_status)
        .fetch_one(&mut *tx)
        .await?;
    orders::record(tx, order.id, "PAID", Actor::PAYMENTS, json!({ "outcome": outcome })).await?;
    if outcome == "refund_due" {
        return Ok((order, outcome));
    }
    Ok((orders::apply(tx, &order, Status::Accepted, Actor::PAYMENTS, None).await?, outcome))
}
