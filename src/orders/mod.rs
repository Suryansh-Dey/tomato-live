//! Orders: creating one exactly once, and moving it through its states.

pub mod create;
pub mod routes;
pub mod status;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    auth::{Role, User},
    dispatch,
    error::{ApiError, ApiResult},
    geo::Point,
    state::AppState,
    tracking::{self, eta},
};
use status::Status;

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Item {
    #[schema(example = "Margherita")]
    pub name: String,
    #[schema(example = 2, minimum = 1, maximum = 100)]
    pub quantity: i64,
    /// For one, in rupees.
    #[schema(example = 249.0)]
    pub price: f64,
}

/// A row of `orders`.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Order {
    pub id: Uuid,
    pub customer_id: Uuid,
    pub restaurant_id: Uuid,
    pub fleet_id: Option<Uuid>,
    pub rider_id: Option<Uuid>,
    pub status: Status,
    pub payment_status: String,
    pub items: sqlx::types::Json<Vec<Item>>,
    pub total_paise: i64,
    pub address: Option<String>,
    pub pickup_lat: f64,
    pub pickup_lng: f64,
    pub drop_lat: f64,
    pub drop_lng: f64,
    pub prep_minutes: i16,
    pub request_hash: String,
    pub version: i32,
    pub placed_at: DateTime<Utc>,
    pub accepted_at: Option<DateTime<Utc>>,
    pub confirmed_at: Option<DateTime<Utc>>,
    pub ready_at: Option<DateTime<Utc>>,
    pub assigned_at: Option<DateTime<Utc>>,
    pub picked_up_at: Option<DateTime<Utc>>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub cancelled_at: Option<DateTime<Utc>>,
    pub promised_at: Option<DateTime<Utc>>,
    pub cancel_reason: Option<String>,
}

impl Order {
    pub fn pickup(&self) -> Point {
        Point { lat: self.pickup_lat, lng: self.pickup_lng }
    }

    pub fn drop(&self) -> Point {
        Point { lat: self.drop_lat, lng: self.drop_lng }
    }

    pub fn is_paid(&self) -> bool {
        self.payment_status == "PAID"
    }

    /// Whether this person has a part in the order.
    pub fn involves(&self, user: User) -> bool {
        match user.role {
            Role::Admin => true,
            Role::Customer => self.customer_id == user.id,
            Role::Restaurant => self.restaurant_id == user.id,
            Role::Rider => self.rider_id == Some(user.id),
        }
    }

    pub fn require_part(&self, user: User) -> ApiResult<()> {
        if self.involves(user) {
            return Ok(());
        }
        Err(ApiError::forbidden("This order isn't yours"))
    }
}

/// Rupees as a JSON number: `250` when whole, `249.5` when not.
pub fn rupees(paise: i64) -> serde_json::Number {
    if paise % 100 == 0 {
        return (paise / 100).into();
    }
    serde_json::Number::from_f64(paise as f64 / 100.0).unwrap_or_else(|| 0.into())
}

/// Paise from rupees, or `None` if the amount has a fraction of a paisa or can't be a price.
pub fn paise(rupees: f64) -> Option<i64> {
    let paise = (rupees * 100.0).round();
    let exact = (rupees * 100.0 - paise).abs() < 1e-4;
    (exact && (0.0..=1e12).contains(&paise)).then_some(paise as i64)
}

/// An order, as every endpoint returns it.
#[derive(Serialize, ToSchema)]
pub struct OrderView {
    pub id: Uuid,
    pub status: Status,
    /// In rupees.
    #[schema(value_type = f64, example = 498)]
    pub total: serde_json::Number,
    #[schema(example = "INR")]
    pub currency: &'static str,
    /// `PENDING`, `PAID`, or `REFUND_DUE` if it was cancelled after payment.
    #[schema(example = "PAID")]
    pub payment_status: String,
    pub customer_id: Uuid,
    pub restaurant_id: Uuid,
    pub rider_id: Option<Uuid>,
    pub items: Vec<Item>,
    pub pickup: Point,
    pub drop: Point,
    pub address: Option<String>,
    /// `null` once the order is delivered or cancelled.
    pub eta: Option<eta::Eta>,
    /// Where the rider is, once there is one.
    pub rider: Option<tracking::RiderView>,
    /// Other orders the same rider is carrying on this route.
    pub batched_with: Vec<Uuid>,
    /// When the customer was told to expect it.
    pub promised_at: Option<DateTime<Utc>>,
    pub cancel_reason: Option<String>,
    pub timeline: Timeline,
    /// Goes up by one with every change.
    pub version: i32,
}

#[derive(Serialize, ToSchema)]
pub struct Timeline {
    pub placed_at: DateTime<Utc>,
    pub accepted_at: Option<DateTime<Utc>>,
    pub ready_at: Option<DateTime<Utc>>,
    pub assigned_at: Option<DateTime<Utc>>,
    pub picked_up_at: Option<DateTime<Utc>>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub cancelled_at: Option<DateTime<Utc>>,
}

/// The order with its rider's position and ETA as of now.
pub async fn view(state: &AppState, order: Order) -> ApiResult<OrderView> {
    let live = tracking::Live::load(state, order).await?;
    let (eta, rider) = (live.eta(), live.rider());
    let batched_with =
        live.tasks.iter().map(|task| task.order_id).filter(|id| *id != live.order.id).collect();
    let order = live.order;
    Ok(OrderView {
        id: order.id,
        status: order.status,
        total: rupees(order.total_paise),
        currency: "INR",
        payment_status: order.payment_status,
        customer_id: order.customer_id,
        restaurant_id: order.restaurant_id,
        rider_id: order.rider_id,
        items: order.items.0,
        pickup: Point { lat: order.pickup_lat, lng: order.pickup_lng },
        drop: Point { lat: order.drop_lat, lng: order.drop_lng },
        address: order.address,
        eta,
        rider,
        batched_with,
        promised_at: order.promised_at,
        cancel_reason: order.cancel_reason,
        timeline: Timeline {
            placed_at: order.placed_at,
            accepted_at: order.accepted_at,
            ready_at: order.ready_at,
            assigned_at: order.assigned_at,
            picked_up_at: order.picked_up_at,
            delivered_at: order.delivered_at,
            cancelled_at: order.cancelled_at,
        },
        version: order.version,
    })
}

pub async fn load(state: &AppState, id: Uuid) -> ApiResult<Order> {
    sqlx::query_as("SELECT * FROM orders WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found("order"))
}

/// The order, locked until the transaction ends.
///
/// Everything that changes an order takes this lock first, then touches its offers, then rider
/// slots. One order everywhere means no two transactions can wait for each other.
pub async fn lock(tx: &mut PgConnection, id: Uuid) -> ApiResult<Order> {
    sqlx::query_as("SELECT * FROM orders WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(tx)
        .await?
        .ok_or_else(|| ApiError::not_found("order"))
}

/// Who made a change, for the order's history.
#[derive(Clone, Copy)]
pub struct Actor {
    pub role: &'static str,
    pub id: Option<Uuid>,
}

impl Actor {
    pub const PAYMENTS: Self = Self { role: "payments", id: None };
    pub const DISPATCH: Self = Self { role: "dispatch", id: None };
}

impl From<User> for Actor {
    fn from(user: User) -> Self {
        Self { role: user.role.as_str(), id: Some(user.id) }
    }
}

/// Adds to the order's history.
pub async fn record(
    tx: &mut PgConnection,
    order_id: Uuid,
    kind: &str,
    actor: Actor,
    data: Value,
) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO order_events (order_id, kind, actor_role, actor_id, data) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(order_id)
    .bind(kind)
    .bind(actor.role)
    .bind(actor.id)
    .bind(data)
    .execute(tx)
    .await?;
    Ok(())
}

/// Moves a locked order to `to`, with everything that must happen along with it, in the caller's
/// transaction. The only code that writes `orders.status`.
pub async fn apply(
    tx: &mut PgConnection,
    order: &Order,
    to: Status,
    actor: Actor,
    reason: Option<&str>,
) -> ApiResult<Order> {
    if !order.status.can_become(to) {
        return Err(illegal(order.status, to));
    }
    let promised_at = (to == Status::Accepted)
        .then(|| eta::promise(order.prep_minutes, order.pickup(), order.drop(), Utc::now()));
    let updated: Order = sqlx::query_as(
        "UPDATE orders SET
            status = $2,
            version = version + 1,
            accepted_at = CASE WHEN $2 = 'ACCEPTED' THEN now() ELSE accepted_at END,
            ready_at = CASE WHEN $2 = 'READY' THEN now() ELSE ready_at END,
            picked_up_at = CASE WHEN $2 = 'PICKED_UP' THEN now() ELSE picked_up_at END,
            delivered_at = CASE WHEN $2 = 'DELIVERED' THEN now() ELSE delivered_at END,
            cancelled_at = CASE WHEN $2 = 'CANCELLED' THEN now() ELSE cancelled_at END,
            payment_status = CASE WHEN $2 = 'CANCELLED' AND payment_status = 'PAID' THEN 'REFUND_DUE'
                                  ELSE payment_status END,
            cancel_reason = coalesce($3, cancel_reason),
            promised_at = coalesce($4, promised_at)
         WHERE id = $1 RETURNING *",
    )
    .bind(order.id)
    .bind(to)
    .bind(reason.filter(|_| to == Status::Cancelled))
    .bind(promised_at)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO order_events (order_id, kind, from_status, to_status, actor_role, actor_id, data)
         VALUES ($1, 'STATUS', $2, $3, $4, $5, $6)",
    )
    .bind(order.id)
    .bind(order.status)
    .bind(to)
    .bind(actor.role)
    .bind(actor.id)
    .bind(reason.map_or_else(|| json!({}), |reason| json!({ "reason": reason })))
    .execute(&mut *tx)
    .await?;

    match to {
        // Queued with the change itself, so an order can't be ready without being dispatched.
        Status::Ready => dispatch::queue::push(tx, order.id).await?,
        Status::Cancelled => {
            dispatch::offers::revoke(tx, order.id).await?;
            dispatch::offers::release_slot(tx, order.id).await?;
        }
        Status::Delivered => dispatch::offers::release_slot(tx, order.id).await?,
        Status::Placed | Status::Accepted | Status::PickedUp => {}
    }
    Ok(updated)
}

fn illegal(from: Status, to: Status) -> ApiError {
    ApiError::conflict(
        "illegal_transition",
        format!("An order can't go from {} to {}", from.as_str(), to.as_str()),
    )
    .details(json!({ "from": from, "to": to, "allowed": from.next() }))
}

/// A person's request to move an order.
pub async fn transition(
    state: &AppState,
    user: User,
    id: Uuid,
    to: Status,
    reason: Option<&str>,
) -> ApiResult<Order> {
    let mut tx = state.db.begin().await?;
    let order = lock(&mut tx, id).await?;
    order.require_part(user)?;
    if user.role == Role::Customer && to != Status::Cancelled {
        return Err(ApiError::forbidden("Customers can only cancel an order"));
    }

    // Payment accepts the order by itself. The kitchen may still say yes to it, once.
    let confirms = to == Status::Accepted
        && order.status == Status::Accepted
        && order.confirmed_at.is_none()
        && matches!(user.role, Role::Restaurant | Role::Admin);
    if confirms {
        let order = sqlx::query_as(
            "UPDATE orders SET confirmed_at = now(), version = version + 1 WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        record(&mut tx, id, "KITCHEN_CONFIRMED", user.into(), json!({})).await?;
        tx.commit().await?;
        return Ok(order);
    }

    if !order.status.can_become(to) {
        return Err(illegal(order.status, to));
    }
    if !status::may_move(user.role, order.status, to) {
        let role = user.role.as_str();
        return Err(ApiError::forbidden(format!("A {role} can't mark an order {}", to.as_str())));
    }
    if to == Status::Accepted && !order.is_paid() {
        return Err(ApiError::conflict("payment_required", "The order hasn't been paid for yet"));
    }
    if to == Status::PickedUp && order.rider_id.is_none() {
        return Err(ApiError::conflict("no_rider", "No rider has accepted this order yet"));
    }
    let updated = apply(&mut tx, &order, to, user.into(), reason).await?;
    tx.commit().await?;

    changed(state, &updated).await;
    Ok(updated)
}

/// Tells everyone watching, after the change is committed. The database is already right, so a
/// failure here is logged and trackers catch up by themselves.
pub async fn changed(state: &AppState, order: &Order) {
    tracking::announce(state, order.id, order.rider_id).await;
    if matches!(order.status, Status::Delivered | Status::Cancelled) {
        dispatch::queue::capacity_freed(state).await;
    }
}

#[cfg(test)]
impl Order {
    /// An order 3 km from its kitchen, that reached `status` just now.
    pub fn sample(status: Status) -> Self {
        let pickup = crate::geo::DEFAULT_CENTER;
        let drop = pickup.offset(3_000.0, 0.0);
        let now = Utc::now();
        Self {
            id: Uuid::now_v7(),
            customer_id: Uuid::now_v7(),
            restaurant_id: Uuid::now_v7(),
            fleet_id: None,
            rider_id: None,
            status,
            payment_status: "PAID".to_owned(),
            items: sqlx::types::Json(vec![]),
            total_paise: 25_000,
            address: None,
            pickup_lat: pickup.lat,
            pickup_lng: pickup.lng,
            drop_lat: drop.lat,
            drop_lng: drop.lng,
            prep_minutes: 15,
            request_hash: String::new(),
            version: 1,
            placed_at: now,
            accepted_at: Some(now),
            confirmed_at: None,
            ready_at: None,
            assigned_at: None,
            picked_up_at: None,
            delivered_at: None,
            cancelled_at: None,
            promised_at: None,
            cancel_reason: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_survives_the_trip_through_json() {
        for (rupees_in, paise_out) in [(250.0, 25_000), (249.5, 24_950), (0.1 + 0.2, 30), (99.99, 9_999)] {
            assert_eq!(paise(rupees_in), Some(paise_out));
        }
        assert_eq!(rupees(25_000).to_string(), "250");
        assert_eq!(rupees(24_950).to_string(), "249.5");
        assert_eq!(paise(1.234), None);
        assert_eq!(paise(-1.0), None);
        assert_eq!(paise(f64::NAN), None);
    }
}
