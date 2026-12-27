//! Offers: one rider at a time is asked, and the first valid yes wins.
//!
//! Every function that changes an offer is called with its order locked, so accepting, expiring
//! and cancelling take turns, and whichever comes second sees what the first one did.

use std::{collections::HashMap, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    queue,
    rank::{Candidate, Ranked},
    route::Task,
};
use crate::{
    auth::{Role, User},
    error::{ApiError, ApiResult},
    geo::Point,
    orders::{self, Actor, Order, status::Status},
    riders::location::Nearby,
    state::AppState,
    tracking,
};

/// A rider who let this order go by isn't asked again for this long.
const ASK_AGAIN_SECS: f64 = 20.0;
/// One who said no isn't asked again for this long.
const DECLINED_SECS: f64 = 300.0;
/// Another fleet's rider is borrowed only if they pinged this recently.
const BORROW_IF_SEEN: TimeDelta = TimeDelta::seconds(15);

pub struct New {
    pub id: Uuid,
    pub rider_id: Uuid,
    pub expires_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
pub struct Pending {
    pub id: Uuid,
    pub order_id: Uuid,
    pub rider_id: Uuid,
    pub expires_at: DateTime<Utc>,
    pub expired: bool,
}

/// Which of the riders `nearby` can take the order, and what they carry already.
pub async fn candidates(
    state: &AppState,
    tx: &mut PgConnection,
    order: &Order,
    nearby: &[Nearby],
) -> ApiResult<Vec<Candidate>> {
    #[derive(sqlx::FromRow)]
    struct Rider {
        id: Uuid,
        fleet_id: Option<Uuid>,
        created_at: DateTime<Utc>,
        free: i64,
        offered_before: i64,
    }
    #[derive(sqlx::FromRow)]
    struct Carried {
        rider_id: Uuid,
        order_id: Uuid,
        assigned: bool,
        picked_up: bool,
        pickup_lat: f64,
        pickup_lng: f64,
        drop_lat: f64,
        drop_lng: f64,
    }
    if nearby.is_empty() {
        return Ok(vec![]);
    }
    let ids: Vec<Uuid> = nearby.iter().map(|rider| rider.rider_id).collect();
    let riders: Vec<Rider> = sqlx::query_as(
        "SELECT u.id, u.fleet_id, u.created_at, s.free, o.offered_before
         FROM users u
         CROSS JOIN LATERAL (
             SELECT count(*) FILTER (WHERE order_id IS NULL) AS free FROM rider_slots WHERE rider_id = u.id
         ) s
         CROSS JOIN LATERAL (
             SELECT count(*) AS offered_before,
                    coalesce(bool_or(responded_at > clock_timestamp() - make_interval(secs =>
                        CASE status WHEN 'DECLINED' THEN $3 ELSE $4 END)), false) AS resting
             FROM offers WHERE order_id = $2 AND rider_id = u.id
         ) o
         WHERE u.id = ANY($1) AND s.free > 0 AND NOT o.resting",
    )
    .bind(&ids)
    .bind(order.id)
    .bind(DECLINED_SECS)
    .bind(ASK_AGAIN_SECS)
    .fetch_all(&mut *tx)
    .await?;
    let carried: Vec<Carried> = sqlx::query_as(
        "SELECT s.rider_id, o.id AS order_id, o.rider_id IS NOT NULL AS assigned,
                o.status = 'PICKED_UP' AS picked_up, o.pickup_lat, o.pickup_lng, o.drop_lat, o.drop_lng
         FROM rider_slots s JOIN orders o ON o.id = s.order_id WHERE s.rider_id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;

    let mut carrying: HashMap<Uuid, (Vec<Task>, bool)> = HashMap::new();
    for order in carried {
        let (tasks, committed) = carrying.entry(order.rider_id).or_insert((vec![], true));
        let pickup = Point { lat: order.pickup_lat, lng: order.pickup_lng };
        tasks.push(Task {
            order_id: order.order_id,
            pickup: (!order.picked_up).then_some(pickup),
            drop: Point { lat: order.drop_lat, lng: order.drop_lng },
        });
        *committed &= order.assigned;
    }

    let mut riders: HashMap<Uuid, Rider> = riders.into_iter().map(|rider| (rider.id, rider)).collect();
    let candidates = nearby.iter().filter_map(|near| {
        let rider = riders.remove(&near.rider_id)?;
        let own_fleet = rider.fleet_id == order.fleet_id;
        // Another fleet's rider can help out if they were on shift before the order came in and
        // are clearly still working. Each evaluation run is a fleet of its own, so this also
        // keeps one run's leftover orders from taking the next run's riders.
        let borrowable = rider.created_at <= order.placed_at && Utc::now() - near.seen <= BORROW_IF_SEEN;
        if !own_fleet && !borrowable {
            return None;
        }
        let (carrying, committed) = carrying.remove(&rider.id).unwrap_or((vec![], true));
        Some(Candidate {
            rider_id: rider.id,
            at: near.at,
            distance_m: near.distance_m,
            free_slots: rider.free,
            own_fleet,
            pinged: near.pinged,
            offered_before: rider.offered_before,
            carrying,
            committed,
            zone_surge: state.surge.at(near.at),
        })
    });
    Ok(candidates.collect())
}

/// Takes one of the rider's empty slots for the order. `false` if none is left.
///
/// `SKIP LOCKED` passes over a slot another worker is taking at this moment, so workers never
/// wait for each other here, and never both get the same slot.
pub async fn claim_slot(tx: &mut PgConnection, rider_id: Uuid, order_id: Uuid) -> ApiResult<bool> {
    let claimed = sqlx::query(
        "UPDATE rider_slots SET order_id = $2, claimed_at = now()
         WHERE rider_id = $1 AND slot = (
             SELECT slot FROM rider_slots WHERE rider_id = $1 AND order_id IS NULL
             ORDER BY slot LIMIT 1 FOR UPDATE SKIP LOCKED)",
    )
    .bind(rider_id)
    .bind(order_id)
    .execute(tx)
    .await?;
    Ok(claimed.rows_affected() == 1)
}

pub async fn release_slot(tx: &mut PgConnection, order_id: Uuid) -> ApiResult<()> {
    sqlx::query("UPDATE rider_slots SET order_id = NULL, claimed_at = NULL WHERE order_id = $1")
        .bind(order_id)
        .execute(tx)
        .await?;
    Ok(())
}

pub async fn insert(
    tx: &mut PgConnection,
    order_id: Uuid,
    pick: &Ranked,
    decision: &Value,
    ttl: Duration,
) -> ApiResult<New> {
    let id = Uuid::now_v7();
    let expires_at = sqlx::query_scalar(
        "INSERT INTO offers (id, order_id, rider_id, distance_m, decision, expires_at)
         VALUES ($1, $2, $3, $4, $5, clock_timestamp() + make_interval(secs => $6)) RETURNING expires_at",
    )
    .bind(id)
    .bind(order_id)
    .bind(pick.rider_id)
    .bind(pick.distance_m as f64)
    .bind(decision)
    .bind(ttl.as_secs_f64())
    .fetch_one(tx)
    .await?;
    Ok(New { id, rider_id: pick.rider_id, expires_at })
}

/// The order's unanswered offer.
pub async fn pending(tx: &mut PgConnection, order_id: Uuid) -> ApiResult<Option<Pending>> {
    let offer = sqlx::query_as(
        "SELECT id, order_id, rider_id, expires_at, expires_at <= clock_timestamp() AS expired
         FROM offers WHERE order_id = $1 AND status = 'PENDING'",
    )
    .bind(order_id)
    .fetch_optional(tx)
    .await?;
    Ok(offer)
}

/// Closes an offer nobody answered in time, and gives the rider their slot back.
pub async fn expire(tx: &mut PgConnection, offer: &Pending) -> ApiResult<()> {
    close(tx, offer.id, "EXPIRED").await?;
    release_slot(tx, offer.order_id).await?;
    let data = json!({ "offer_id": offer.id, "rider_id": offer.rider_id });
    orders::record(tx, offer.order_id, "OFFER_EXPIRED", Actor::DISPATCH, data).await
}

async fn close(tx: &mut PgConnection, offer_id: Uuid, status: &str) -> ApiResult<()> {
    sqlx::query("UPDATE offers SET status = $2, responded_at = clock_timestamp() WHERE id = $1")
        .bind(offer_id)
        .bind(status)
        .execute(tx)
        .await?;
    Ok(())
}

/// Withdraws whatever offer a cancelled order has.
pub async fn revoke(tx: &mut PgConnection, order_id: Uuid) -> ApiResult<()> {
    sqlx::query(
        "UPDATE offers SET status = 'REVOKED', responded_at = clock_timestamp()
         WHERE order_id = $1 AND status IN ('PENDING', 'ACCEPTED')",
    )
    .bind(order_id)
    .execute(tx)
    .await?;
    Ok(())
}

/// Whether this rider has an open offer for the order. They may look at it before they answer.
pub async fn is_offered(state: &AppState, user: User, order_id: Uuid) -> ApiResult<bool> {
    if user.role != Role::Rider {
        return Ok(false);
    }
    let offered = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM offers WHERE order_id = $1 AND rider_id = $2 AND status = 'PENDING'
                        AND expires_at > clock_timestamp())",
    )
    .bind(order_id)
    .bind(user.id)
    .fetch_one(&state.db)
    .await?;
    Ok(offered)
}

#[derive(sqlx::FromRow)]
struct Asked {
    order_id: Uuid,
    rider_id: Uuid,
}

/// The offer's order, locked, once it is certain the offer was made to this rider.
async fn lock_offer(tx: &mut PgConnection, rider: User, offer_id: Uuid) -> ApiResult<Order> {
    let offer: Asked = sqlx::query_as("SELECT order_id, rider_id FROM offers WHERE id = $1")
        .bind(offer_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ApiError::not_found("offer"))?;
    if offer.rider_id != rider.id {
        return Err(ApiError::forbidden("This offer was made to another rider"));
    }
    orders::lock(tx, offer.order_id).await
}

/// A rider says yes.
///
/// The order's lock puts this in line with the offer expiring and the order being cancelled.
/// The `UPDATE` then takes the offer only if it is still pending and in time, by the database's
/// clock. A rider who is late, by however little, changes nothing and gets a `409`.
pub async fn accept(state: &AppState, rider: User, offer_id: Uuid) -> ApiResult<Order> {
    let mut tx = state.db.begin().await?;
    let order = lock_offer(&mut tx, rider, offer_id).await?;
    let taken = sqlx::query(
        "UPDATE offers SET status = 'ACCEPTED', responded_at = clock_timestamp()
         WHERE id = $1 AND status = 'PENDING' AND expires_at > clock_timestamp()",
    )
    .bind(offer_id)
    .execute(&mut *tx)
    .await?;
    if taken.rows_affected() == 0 {
        return Err(why_not(&mut tx, offer_id, &order, rider).await?);
    }
    let assigned: Option<Order> = sqlx::query_as(
        "UPDATE orders SET rider_id = $2, assigned_at = now(), version = version + 1
         WHERE id = $1 AND rider_id IS NULL AND status = 'READY' RETURNING *",
    )
    .bind(order.id)
    .bind(rider.id)
    .fetch_optional(&mut *tx)
    .await?;
    // Dropping the transaction undoes the offer too.
    let order = assigned
        .ok_or_else(|| ApiError::conflict("order_unavailable", "The order no longer needs a rider"))?;
    orders::record(&mut tx, order.id, "RIDER_ASSIGNED", rider.into(), json!({ "offer_id": offer_id }))
        .await?;
    tx.commit().await?;

    tracking::announce(state, order.id, order.rider_id).await;
    Ok(order)
}

/// Why an offer couldn't be accepted, in words the rider's app can act on.
async fn why_not(tx: &mut PgConnection, offer_id: Uuid, order: &Order, rider: User) -> ApiResult<ApiError> {
    let status: String =
        sqlx::query_scalar("SELECT status FROM offers WHERE id = $1").bind(offer_id).fetch_one(tx).await?;
    let (code, message) = match status.as_str() {
        "ACCEPTED" => ("offer_already_accepted", "You already accepted this offer"),
        "REVOKED" => ("offer_revoked", "The order was cancelled"),
        "DECLINED" => ("offer_declined", "You declined this offer"),
        // Pending but past its time, or already moved on. Either way it is too late.
        _ => ("offer_expired", "The offer expired and the order has moved on to another rider"),
    };
    // Lets an app whose first answer got lost tell "I have it" from "someone else does".
    let details = json!({ "order_id": order.id, "assigned_to_you": order.rider_id == Some(rider.id) });
    Ok(ApiError::conflict(code, message).details(details))
}

/// A rider says no, and the next one is asked at once.
pub async fn decline(state: &AppState, rider: User, offer_id: Uuid) -> ApiResult<Uuid> {
    let mut tx = state.db.begin().await?;
    let order = lock_offer(&mut tx, rider, offer_id).await?;
    match pending(&mut tx, order.id).await? {
        Some(offer) if offer.id == offer_id => {}
        _ => return Err(why_not(&mut tx, offer_id, &order, rider).await?),
    }
    close(&mut tx, offer_id, "DECLINED").await?;
    release_slot(&mut tx, order.id).await?;
    let data = json!({ "offer_id": offer_id, "rider_id": rider.id });
    orders::record(&mut tx, order.id, "OFFER_DECLINED", rider.into(), data).await?;
    tx.commit().await?;

    if order.status == Status::Ready {
        queue::poke(state, order.id).await;
    }
    Ok(order.id)
}
