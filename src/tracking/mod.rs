//! Live tracking: what a customer watching their order sees.

pub mod eta;
pub mod hub;
pub mod routes;

use chrono::{DateTime, Utc};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    dispatch::route::Task,
    error::ApiResult,
    orders::{self, Order, status::Status},
    riders::location::Last,
    state::AppState,
};

/// Where the rider is.
#[derive(Clone, Copy, Debug, Serialize, ToSchema)]
pub struct RiderView {
    pub id: Uuid,
    pub lat: Option<f64>,
    pub lng: Option<f64>,
    /// `false` once their phone has been silent for 60 seconds. The position is then the last
    /// one known.
    pub online: bool,
    pub last_seen_at: Option<DateTime<Utc>>,
}

/// An order with everything its ETA depends on.
pub struct Live {
    pub order: Order,
    pub last: Option<Last>,
    /// Everything the rider is carrying, this order included.
    pub tasks: Vec<Task>,
    rider_timeout: std::time::Duration,
}

impl Live {
    pub async fn load(state: &AppState, order: Order) -> ApiResult<Self> {
        let rider_timeout = state.config.rider_timeout;
        let carried = matches!(order.status, Status::Ready | Status::PickedUp);
        let Some(rider_id) = order.rider_id.filter(|_| carried) else {
            return Ok(Self { order, last: None, tasks: vec![], rider_timeout });
        };
        let (last, tasks) = tokio::try_join!(state.locations.last(rider_id), tasks(state, rider_id))?;
        Ok(Self { order, last, tasks, rider_timeout })
    }

    pub fn eta(&self) -> Option<eta::Eta> {
        let carrier = self.last.map(|last| eta::Carrier { at: last.at, tasks: &self.tasks });
        eta::estimate(&self.order, carrier, Utc::now())
    }

    pub fn rider(&self) -> Option<RiderView> {
        let id = self.order.rider_id?;
        Some(RiderView {
            id,
            lat: self.last.map(|last| last.at.lat),
            lng: self.last.map(|last| last.at.lng),
            online: self.last.is_some_and(|last| Utc::now() - self.rider_timeout <= last.seen),
            last_seen_at: self.last.map(|last| last.seen),
        })
    }
}

#[cfg(test)]
impl Live {
    /// An order with a rider who carries nothing else.
    pub fn sample(order: Order, last: Option<Last>) -> Self {
        Self { order, last, tasks: vec![], rider_timeout: std::time::Duration::from_secs(60) }
    }
}

/// What a rider has accepted and not yet delivered.
pub async fn tasks(state: &AppState, rider_id: Uuid) -> ApiResult<Vec<Task>> {
    let orders: Vec<Order> = sqlx::query_as(
        "SELECT * FROM orders WHERE rider_id = $1 AND status IN ('READY', 'PICKED_UP') ORDER BY assigned_at",
    )
    .bind(rider_id)
    .fetch_all(&state.db)
    .await?;
    let tasks = orders.iter().map(|order| Task {
        order_id: order.id,
        pickup: (order.status == Status::Ready).then(|| order.pickup()),
        drop: order.drop(),
    });
    Ok(tasks.collect())
}

fn order_channel(state: &AppState, order_id: Uuid) -> String {
    format!("{}order:{order_id}", state.config.redis_prefix)
}

/// Tells an order's watchers that it changed. With its rider named, watchers of the rider's
/// other orders are told too, as their ETAs share one route.
///
/// Messages say only that something changed, and watchers read what from the database. So a
/// message lost or out of order can't show anyone a wrong status.
pub async fn announce(state: &AppState, order_id: Uuid, rider_id: Option<Uuid>) {
    publish(state, order_channel(state, order_id)).await;
    if let Some(rider_id) = rider_id {
        announce_rider(state, rider_id).await;
    }
}

pub async fn announce_rider(state: &AppState, rider_id: Uuid) {
    publish(state, state.locations.channel(rider_id)).await;
}

async fn publish(state: &AppState, channel: String) {
    let sent: redis::RedisResult<()> =
        redis::cmd("PUBLISH").arg(channel).arg("{}").query_async(&mut state.redis.clone()).await;
    if let Err(error) = sent {
        // The change is safe in the database. Watchers look for themselves every few seconds.
        tracing::warn!(%error, "couldn't announce a change");
    }
}

/// Loads the order as it is now.
async fn reload(state: &AppState, order_id: Uuid) -> ApiResult<Live> {
    Live::load(state, orders::load(state, order_id).await?).await
}
