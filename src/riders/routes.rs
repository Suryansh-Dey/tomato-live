use axum::{Json, extract::State};
use chrono::{DateTime, Utc};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    auth::{Role, User},
    dispatch::{
        offers,
        route::{self, StopKind},
    },
    error::{ApiError, ApiResult, ErrorBody},
    geo::Point,
    input::{self, Id, Ids, JsonBody},
    orders::{self, OrderView},
    state::AppState,
    tracking,
};

#[derive(Serialize, ToSchema)]
pub struct Pinged {
    pub rider_id: Uuid,
    pub online: bool,
    pub recorded_at: DateTime<Utc>,
}

/// Send a rider's location
///
/// Every 5 seconds while on shift. The first ping puts a rider on shift, and 60 seconds without
/// one takes them off.
#[utoipa::path(post, path = "/api/riders/{id}/location", tag = "Riders", security(("token" = [])),
    params(("id" = Uuid, Path)), request_body = Point,
    responses(
        (status = 200, body = Pinged),
        (status = 403, description = "Not this rider", body = ErrorBody),
        (status = 422, description = "Not a place on the map", body = ErrorBody)))]
pub async fn ping(
    State(state): State<AppState>,
    user: User,
    Id(id): Id,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Pinged>> {
    user.require_rider(id)?;
    let nested = input::field(&body, &["location", "position", "coords"]).unwrap_or(&body);
    let at = input::point(nested)?.ok_or_else(|| ApiError::invalid("lat", "lat and lng are required"))?;
    let recorded_at = state.locations.ping(id, at).await?;
    Ok(Json(Pinged { rider_id: id, online: true, recorded_at }))
}

#[derive(Serialize, ToSchema)]
pub struct Offers {
    pub offers: Vec<Offer>,
}

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct Offer {
    pub offer_id: Uuid,
    pub order_id: Uuid,
}

/// A rider's open offers
///
/// Only ones that can still be accepted: 30 seconds after it was made, an offer is gone.
#[utoipa::path(get, path = "/api/riders/{id}/offers", tag = "Riders", security(("token" = [])),
    params(("id" = Uuid, Path)),
    responses((status = 200, body = Offers), (status = 403, body = ErrorBody)))]
pub async fn list_offers(State(state): State<AppState>, user: User, Id(id): Id) -> ApiResult<Json<Offers>> {
    user.require_rider(id)?;
    let offers = sqlx::query_as(
        "SELECT id AS offer_id, order_id FROM offers
         WHERE rider_id = $1 AND status = 'PENDING' AND expires_at > clock_timestamp()
         ORDER BY created_at",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(Offers { offers }))
}

#[derive(Serialize, ToSchema)]
pub struct Accepted {
    pub offer_id: Uuid,
    pub order_id: Uuid,
    pub rider_id: Uuid,
    #[schema(example = "ACCEPTED")]
    pub status: &'static str,
    pub order: OrderView,
}

/// Accept an offer
///
/// Of any number of attempts, exactly one gets `200`. After 30 seconds the offer has moved on
/// and the answer is `409 offer_expired`, whether or not someone else has it yet. In a `409`,
/// `details.assigned_to_you` tells a rider whose first answer got lost that the order is theirs.
#[utoipa::path(post, path = "/api/riders/{id}/offers/{offer_id}/accept", tag = "Riders", security(("token" = [])),
    params(("id" = Uuid, Path), ("offer_id" = Uuid, Path)),
    responses(
        (status = 200, body = Accepted),
        (status = 403, description = "Another rider's offer", body = ErrorBody),
        (status = 404, body = ErrorBody),
        (status = 409, description = "Too late, already accepted, or the order was cancelled", body = ErrorBody)))]
pub async fn accept(
    State(state): State<AppState>,
    user: User,
    Ids(id, offer_id): Ids,
) -> ApiResult<Json<Accepted>> {
    user.require_rider(id)?;
    let order = offers::accept(&state, user, offer_id).await?;
    let order_id = order.id;
    let order = orders::view(&state, order).await?;
    Ok(Json(Accepted { offer_id, order_id, rider_id: id, status: "ACCEPTED", order }))
}

#[derive(Serialize, ToSchema)]
pub struct Declined {
    pub offer_id: Uuid,
    pub order_id: Uuid,
    #[schema(example = "DECLINED")]
    pub status: &'static str,
}

/// Decline an offer
///
/// The next rider is asked at once, without waiting out the 30 seconds.
#[utoipa::path(post, path = "/api/riders/{id}/offers/{offer_id}/decline", tag = "Riders", security(("token" = [])),
    params(("id" = Uuid, Path), ("offer_id" = Uuid, Path)),
    responses((status = 200, body = Declined), (status = 403, body = ErrorBody),
              (status = 404, body = ErrorBody), (status = 409, body = ErrorBody)))]
pub async fn decline(
    State(state): State<AppState>,
    user: User,
    Ids(id, offer_id): Ids,
) -> ApiResult<Json<Declined>> {
    user.require_rider(id)?;
    let order_id = offers::decline(&state, user, offer_id).await?;
    Ok(Json(Declined { offer_id, order_id, status: "DECLINED" }))
}

#[derive(Serialize, ToSchema)]
pub struct RiderStatus {
    pub id: Uuid,
    /// Whether they pinged in the last 60 seconds.
    pub online: bool,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub location: Option<Point>,
    pub capacity: i64,
    /// Orders and open offers they hold now. Never over `capacity`.
    pub load: i64,
    /// The shortest way round everything they carry, in order.
    pub route: Vec<RouteStop>,
}

#[derive(Serialize, ToSchema)]
pub struct RouteStop {
    pub order_id: Uuid,
    pub kind: StopKind,
    pub at: Point,
}

/// A rider's shift, load and route
///
/// For the rider and admins.
#[utoipa::path(get, path = "/api/riders/{id}", tag = "Riders", security(("token" = [])),
    params(("id" = Uuid, Path)),
    responses((status = 200, body = RiderStatus), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)))]
pub async fn read(State(state): State<AppState>, user: User, Id(id): Id) -> ApiResult<Json<RiderStatus>> {
    if user.role != Role::Admin {
        user.require_rider(id)?;
    }
    let (capacity, load): (i64, i64) =
        sqlx::query_as("SELECT count(*), count(order_id) FROM rider_slots WHERE rider_id = $1")
            .bind(id)
            .fetch_one(&state.db)
            .await?;
    if capacity == 0 {
        return Err(ApiError::not_found("rider"));
    }
    let (last, tasks) = tokio::try_join!(state.locations.last(id), tracking::tasks(&state, id))?;
    let route = last.map(|last| route::best(last.at, &tasks).stops).unwrap_or_default();
    Ok(Json(RiderStatus {
        id,
        online: last.is_some_and(|last| Utc::now() - state.config.rider_timeout <= last.seen),
        last_seen_at: last.map(|last| last.seen),
        location: last.map(|last| last.at),
        capacity,
        load,
        route: route
            .into_iter()
            .map(|stop| RouteStop { order_id: stop.order_id, kind: stop.kind, at: stop.at })
            .collect(),
    }))
}
