//! What support may say about an order: read from the database at the moment of asking.

use chrono::{DateTime, FixedOffset, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::delay::{self, Asked, Delay};
use crate::{
    auth::User,
    error::ApiResult,
    orders::{self, Order, status::Status},
    state::AppState,
    tracking::Live,
};

pub struct Facts {
    pub live: Live,
    pub delay: Delay,
}

impl Facts {
    /// Refuses anyone who has no part in the order. Whoever is asking, a model included, comes
    /// through here.
    pub async fn load(state: &AppState, user: User, order_id: Uuid) -> ApiResult<Self> {
        let order = orders::load(state, order_id).await?;
        order.require_part(user)?;
        Self::of(state, order).await
    }

    pub async fn of(state: &AppState, order: Order) -> ApiResult<Self> {
        let asked: Asked = sqlx::query_as(
            "SELECT count(*) AS refused FROM offers WHERE order_id = $1 AND status IN ('EXPIRED', 'DECLINED')",
        )
        .bind(order.id)
        .fetch_one(&state.db)
        .await?;
        let live = Live::load(state, order).await?;
        let delay = delay::classify(&live, asked, Utc::now());
        Ok(Self { live, delay })
    }

    pub fn eta_minutes(&self) -> Option<i64> {
        self.live.eta().map(|eta| eta.minutes)
    }

    /// What the `get_order_status` tool answers.
    pub fn status(&self) -> Value {
        let order = &self.live.order;
        let eta = self.live.eta();
        json!({
            "order_id": order.id,
            "status": order.status,
            "meaning": meaning(order),
            "items": order.items.iter().map(|item| &item.name).collect::<Vec<_>>(),
            "payment_status": order.payment_status,
            "eta_minutes": eta.map(|eta| eta.minutes),
            "expected_at": eta.map(|eta| clock(eta.at)),
            "promised_by": order.promised_at.map(clock),
            "delivered_at": order.delivered_at.map(clock),
            "cancelled_at": order.cancelled_at.map(clock),
            "cancel_reason": order.cancel_reason,
            "rider": self.live.rider().map(|rider| json!({
                "online": rider.online,
                "last_seen_at": rider.last_seen_at.map(clock),
            })),
            "other_orders_on_the_route": self.live.tasks.len().saturating_sub(1),
        })
    }

    /// What the `explain_delay` tool answers.
    pub fn why(&self) -> Value {
        json!({
            "order_id": self.live.order.id,
            "status": self.live.order.status,
            "eta_minutes": self.eta_minutes(),
            "promised_by": self.live.order.promised_at.map(clock),
            "delay": self.delay,
        })
    }
}

/// Where an order is, in words.
pub fn meaning(order: &Order) -> &'static str {
    match (order.status, order.rider_id) {
        (Status::Placed, _) => "Placed, waiting for the payment to be confirmed",
        (Status::Accepted, _) => "Accepted, the restaurant is preparing it",
        (Status::Ready, None) => "The food is ready, a rider is being found",
        (Status::Ready, Some(_)) => "The food is ready, a rider is on the way to the restaurant",
        (Status::PickedUp, _) => "The rider has the food and is on the way",
        (Status::Delivered, _) => "Delivered",
        (Status::Cancelled, _) => "Cancelled",
    }
}

/// `8:05 pm`, in India.
pub fn clock(at: DateTime<Utc>) -> String {
    const IST: FixedOffset = FixedOffset::east_opt(5 * 3600 + 1800).unwrap();
    at.with_timezone(&IST).format("%-I:%M %P").to_string()
}

/// One of the caller's orders, for picking which one they mean.
#[derive(Serialize, sqlx::FromRow)]
pub struct Mine {
    pub order_id: Uuid,
    pub status: Status,
    #[serde(skip)]
    pub placed: DateTime<Utc>,
}

/// The caller's latest orders, those still under way first.
pub async fn mine(state: &AppState, user: User) -> ApiResult<Vec<Mine>> {
    let orders = sqlx::query_as(
        "SELECT id AS order_id, status, placed_at AS placed FROM orders
         WHERE CASE $1 WHEN 'customer' THEN customer_id = $2
                       WHEN 'restaurant' THEN restaurant_id = $2
                       WHEN 'rider' THEN rider_id = $2
                       ELSE true END
         ORDER BY status IN ('DELIVERED', 'CANCELLED'), placed_at DESC LIMIT 5",
    )
    .bind(user.role.as_str())
    .bind(user.id)
    .fetch_all(&state.db)
    .await?;
    Ok(orders)
}
