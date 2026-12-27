use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{
    Item, Order, OrderView,
    create::{self, Created},
    rupees,
    status::Status,
    view,
};
use crate::{
    auth::{Role, User},
    dispatch::offers,
    error::{ApiError, ApiResult, ErrorBody},
    geo::Point,
    input::{self, Id, JsonBody},
    state::AppState,
};

#[derive(ToSchema)]
#[allow(dead_code)] // Documents the body, which `NewOrder::parse` reads field by field.
pub struct CreateOrderRequest {
    restaurant_id: Uuid,
    #[schema(min_items = 1, max_items = 50)]
    items: Vec<Item>,
    /// Where to deliver. The customer's own location if left out.
    drop: Option<Point>,
    #[schema(example = "12 MG Road, Bengaluru")]
    address: Option<String>,
}

#[derive(ToSchema)]
#[allow(dead_code)]
pub struct StatusRequest {
    status: Status,
    /// Kept with a cancellation.
    #[schema(example = "Ordered by mistake")]
    reason: Option<String>,
}

/// Place an order
///
/// The order starts as `PLACED` and is accepted once its payment succeeds. Repeating a request
/// with the same `Idempotency-Key` returns the same order, and never makes a second one.
#[utoipa::path(post, path = "/api/orders", tag = "Orders", security(("token" = [])),
    request_body = CreateOrderRequest,
    params(("Idempotency-Key" = String, Header, description = "Any unique text, up to 200 characters")),
    responses(
        (status = 201, description = "Placed", body = OrderView),
        (status = 200, description = "This key already placed this order. `Idempotency-Replayed: true`", body = OrderView),
        (status = 400, description = "No `Idempotency-Key`, or the body isn't JSON", body = ErrorBody),
        (status = 403, description = "Not a customer", body = ErrorBody),
        (status = 404, description = "No such restaurant", body = ErrorBody),
        (status = 422, description = "A field is wrong, or the key was used for a different order", body = ErrorBody)))]
pub async fn place(
    State(state): State<AppState>,
    user: User,
    headers: HeaderMap,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    user.require(Role::Customer)?;
    let key = headers
        .get("idempotency-key")
        .and_then(|key| key.to_str().ok())
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .ok_or_else(|| ApiError::bad_request("idempotency_key_required", "Send an Idempotency-Key header"))?;
    if key.len() > 200 {
        return Err(ApiError::bad_request("idempotency_key_invalid", "The key is over 200 characters"));
    }
    Ok(match create::create(&state, user, key, &body).await? {
        Created::New(order) => (StatusCode::CREATED, Json(view(&state, order).await?)).into_response(),
        Created::Before(order) => {
            let replayed =
                [(HeaderName::from_static("idempotency-replayed"), HeaderValue::from_static("true"))];
            (replayed, Json(view(&state, order).await?)).into_response()
        }
    })
}

/// Read an order
///
/// For its customer, its restaurant, its rider, a rider being offered it, and admins.
#[utoipa::path(get, path = "/api/orders/{id}", tag = "Orders", security(("token" = [])),
    params(("id" = Uuid, Path)),
    responses((status = 200, body = OrderView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)))]
pub async fn read(State(state): State<AppState>, user: User, Id(id): Id) -> ApiResult<Json<OrderView>> {
    let order = super::load(&state, id).await?;
    if !offers::is_offered(&state, user, id).await? {
        order.require_part(user)?;
    }
    Ok(Json(view(&state, order).await?))
}

/// Move an order to its next status
///
/// | From | To | Who |
/// | --- | --- | --- |
/// | `PLACED` | `ACCEPTED` | The payment webhook. The restaurant may then confirm it once |
/// | `ACCEPTED` | `READY` | Restaurant. Queues the order for dispatch |
/// | `READY` | `PICKED_UP` | The rider who accepted it |
/// | `PICKED_UP` | `DELIVERED` | The same rider |
/// | `PLACED`, `ACCEPTED` | `CANCELLED` | Customer or restaurant |
/// | `READY` | `CANCELLED` | Restaurant |
///
/// Admins may make any of these moves. Everything else is refused with `409 illegal_transition`.
#[utoipa::path(post, path = "/api/orders/{id}/status", tag = "Orders", security(("token" = [])),
    params(("id" = Uuid, Path)), request_body = StatusRequest,
    responses(
        (status = 200, body = OrderView),
        (status = 403, description = "This move isn't yours to make", body = ErrorBody),
        (status = 404, body = ErrorBody),
        (status = 409, description = "Not a legal move from the current status, or the order isn't paid", body = ErrorBody),
        (status = 422, description = "No such status", body = ErrorBody)))]
pub async fn set_status(
    State(state): State<AppState>,
    user: User,
    Id(id): Id,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<OrderView>> {
    let to = input::required_text(&body, &["status", "state", "new_status", "to"], 30)?;
    let to = Status::parse(to).ok_or_else(|| {
        let known = Status::ALL.map(Status::as_str).join(", ");
        ApiError::invalid("status", format!("status must be one of {known}"))
    })?;
    let reason = input::text(&body, &["reason"])?.map(|reason| reason.chars().take(300).collect::<String>());
    let order = super::transition(&state, user, id, to, reason.as_deref()).await?;
    Ok(Json(view(&state, order).await?))
}

#[derive(Deserialize, IntoParams)]
pub struct ListQuery {
    /// Only orders with this status.
    status: Option<String>,
    /// At most this many, newest first. 20 if left out, up to 100.
    limit: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct OrderList {
    pub orders: Vec<OrderSummary>,
}

#[derive(Serialize, ToSchema)]
pub struct OrderSummary {
    pub id: Uuid,
    pub status: Status,
    #[schema(value_type = f64, example = 498)]
    pub total: serde_json::Number,
    pub restaurant_id: Uuid,
    pub rider_id: Option<Uuid>,
    pub placed_at: DateTime<Utc>,
    pub promised_at: Option<DateTime<Utc>>,
}

/// List your orders
///
/// A customer's own, a restaurant's, a rider's, or everyone's for an admin.
#[utoipa::path(get, path = "/api/orders", tag = "Orders", security(("token" = [])), params(ListQuery),
    responses((status = 200, body = OrderList), (status = 422, body = ErrorBody)))]
pub async fn list(
    State(state): State<AppState>,
    user: User,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<OrderList>> {
    let status = match query.status.as_deref() {
        None => None,
        Some(text) => Some(Status::parse(text).ok_or_else(|| ApiError::invalid("status", "No such status"))?),
    };
    let orders: Vec<Order> = sqlx::query_as(
        "SELECT * FROM orders
         WHERE CASE $1 WHEN 'admin' THEN true
                       WHEN 'customer' THEN customer_id = $2
                       WHEN 'restaurant' THEN restaurant_id = $2
                       ELSE rider_id = $2 END
           AND ($3::text IS NULL OR status = $3)
         ORDER BY placed_at DESC LIMIT $4",
    )
    .bind(user.role.as_str())
    .bind(user.id)
    .bind(status)
    .bind(query.limit.unwrap_or(20).clamp(1, 100))
    .fetch_all(&state.db)
    .await?;
    let orders = orders
        .into_iter()
        .map(|order| OrderSummary {
            id: order.id,
            status: order.status,
            total: rupees(order.total_paise),
            restaurant_id: order.restaurant_id,
            rider_id: order.rider_id,
            placed_at: order.placed_at,
            promised_at: order.promised_at,
        })
        .collect();
    Ok(Json(OrderList { orders }))
}

#[derive(Serialize, ToSchema)]
pub struct History {
    pub events: Vec<HistoryEvent>,
}

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct HistoryEvent {
    /// `PLACED`, `STATUS`, `OFFERED`, `OFFER_EXPIRED`, `OFFER_DECLINED`, `RIDER_ASSIGNED` and so on.
    pub kind: String,
    pub from_status: Option<String>,
    pub to_status: Option<String>,
    /// Who did it: a role, `payments` or `dispatch`.
    pub actor_role: String,
    #[schema(value_type = Object)]
    pub data: Value,
    pub created_at: DateTime<Utc>,
}

/// Everything that happened to an order, oldest first
#[utoipa::path(get, path = "/api/orders/{id}/events", tag = "Orders", security(("token" = [])),
    params(("id" = Uuid, Path)),
    responses((status = 200, body = History), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)))]
pub async fn history(State(state): State<AppState>, user: User, Id(id): Id) -> ApiResult<Json<History>> {
    super::load(&state, id).await?.require_part(user)?;
    let events = sqlx::query_as(
        "SELECT kind, from_status, to_status, actor_role, data, created_at
         FROM order_events WHERE order_id = $1 ORDER BY id",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(History { events }))
}
