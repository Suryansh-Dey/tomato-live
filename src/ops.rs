//! For the people running the city: what is late and why, where riders are short, and a check
//! that no order was ever given to two riders.

use std::collections::HashMap;

use axum::{Json, extract::State};
use chrono::{DateTime, Utc};
use futures::{StreamExt, TryStreamExt};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    auth::{Role, User},
    dispatch::surge::Zone,
    error::{ApiError, ApiResult, ErrorBody},
    orders::{Order, status::Status},
    state::AppState,
    support::{
        delay::{Delay, Reason},
        facts::Facts,
    },
};

#[derive(Serialize, ToSchema)]
pub struct Delays {
    /// Orders under way, by what is holding them up most.
    #[schema(value_type = HashMap<String, usize>)]
    pub by_reason: HashMap<Reason, usize>,
    /// Those with something behind, the latest first.
    pub orders: Vec<DelayedOrder>,
}

#[derive(Serialize, ToSchema)]
pub struct DelayedOrder {
    pub order_id: Uuid,
    pub restaurant_id: Uuid,
    pub rider_id: Option<Uuid>,
    pub status: Status,
    pub promised_at: Option<DateTime<Utc>>,
    pub delay: Delay,
}

/// What is late, and why
///
/// The 200 oldest orders under way, each with the reason worked out from its timestamps. Admins see
/// the whole city, a restaurant its own orders.
#[utoipa::path(get, path = "/api/ops/delays", tag = "Ops", security(("token" = [])),
    responses((status = 200, body = Delays), (status = 403, body = ErrorBody)))]
pub async fn delays(State(state): State<AppState>, user: User) -> ApiResult<Json<Delays>> {
    let restaurant = match user.role {
        Role::Admin => None,
        Role::Restaurant => Some(user.id),
        _ => return Err(ApiError::forbidden("Only admins and restaurants can see this")),
    };
    let orders: Vec<Order> = sqlx::query_as(
        "SELECT * FROM orders WHERE status IN ('ACCEPTED', 'READY', 'PICKED_UP')
           AND ($1::uuid IS NULL OR restaurant_id = $1)
         ORDER BY placed_at LIMIT 200",
    )
    .bind(restaurant)
    .fetch_all(&state.db)
    .await?;
    let facts: Vec<Facts> = futures::stream::iter(orders)
        .map(|order| Facts::of(&state, order))
        .buffer_unordered(8)
        .try_collect()
        .await?;

    let mut by_reason = HashMap::new();
    for facts in &facts {
        *by_reason.entry(facts.delay.reason).or_default() += 1;
    }
    let mut orders: Vec<DelayedOrder> = facts
        .into_iter()
        .filter(|facts| facts.delay.late || facts.delay.reason != Reason::OnTime)
        .map(|Facts { live, delay }| DelayedOrder {
            order_id: live.order.id,
            restaurant_id: live.order.restaurant_id,
            rider_id: live.order.rider_id,
            status: live.order.status,
            promised_at: live.order.promised_at,
            delay,
        })
        .collect();
    orders.sort_by_key(|order| -order.delay.minutes_late);
    Ok(Json(Delays { by_reason, orders }))
}

#[derive(Serialize, ToSchema)]
pub struct SurgeMap {
    /// Zones with orders or riders, the busiest first.
    pub zones: Vec<Zone>,
}

/// Demand and supply by zone
#[utoipa::path(get, path = "/api/ops/surge", tag = "Ops", responses((status = 200, body = SurgeMap)))]
pub async fn surge(State(state): State<AppState>) -> Json<SurgeMap> {
    Json(SurgeMap { zones: state.surge.zones() })
}

#[derive(Serialize, ToSchema)]
pub struct Audit {
    /// Whether every check found nothing.
    pub ok: bool,
    /// How many assignments were checked.
    pub assignments: i64,
    pub checks: Vec<Check>,
    pub checked_at: DateTime<Utc>,
}

#[derive(Serialize, ToSchema)]
pub struct Check {
    #[schema(example = "orders_given_to_two_riders")]
    pub name: &'static str,
    pub violations: i64,
}

/// Each counts rows that must not exist.
const CHECKS: &[(&str, &str)] = &[
    (
        "orders_given_to_two_riders",
        "SELECT count(*) FROM (SELECT 1 FROM order_events WHERE kind = 'RIDER_ASSIGNED'
                               GROUP BY order_id HAVING count(*) > 1) twice",
    ),
    (
        // Replays every assignment and hand-over in order, and looks at the load after each.
        "riders_ever_over_capacity",
        "WITH steps AS (
             SELECT rider_id, assigned_at AS at, 1 AS change FROM orders WHERE rider_id IS NOT NULL
             UNION ALL
             SELECT rider_id, coalesce(delivered_at, cancelled_at), -1 FROM orders
             WHERE rider_id IS NOT NULL AND coalesce(delivered_at, cancelled_at) IS NOT NULL
         ), loads AS (
             SELECT rider_id, sum(change) OVER (PARTITION BY rider_id ORDER BY at, change) AS load FROM steps
         )
         SELECT count(DISTINCT rider_id) FROM loads JOIN users ON users.id = rider_id
         WHERE load > capacity",
    ),
    (
        "offers_accepted_after_they_expired",
        "SELECT count(*) FROM offers WHERE status = 'ACCEPTED' AND responded_at > expires_at",
    ),
    (
        "assignments_without_an_accepted_offer",
        "SELECT count(*) FROM orders o WHERE rider_id IS NOT NULL AND status <> 'CANCELLED'
           AND NOT EXISTS (SELECT 1 FROM offers WHERE order_id = o.id AND rider_id = o.rider_id
                           AND status = 'ACCEPTED')",
    ),
    (
        "orders_accepted_more_than_once_by_payment",
        "SELECT count(*) FROM (SELECT 1 FROM payment_events WHERE outcome = 'accepted'
                               GROUP BY order_id HAVING count(*) > 1) twice",
    ),
    (
        "ready_orders_nobody_is_looking_after",
        "SELECT count(*) FROM orders o WHERE status = 'READY' AND rider_id IS NULL
           AND NOT EXISTS (SELECT 1 FROM dispatch_queue WHERE order_id = o.id)",
    ),
];

/// Was any order ever given to two riders?
///
/// Reads the whole history and counts what must never happen. The database's constraints already
/// refuse most of it, so this checks the constraints too.
#[utoipa::path(get, path = "/api/ops/audit", tag = "Ops", responses((status = 200, body = Audit)))]
pub async fn audit(State(state): State<AppState>) -> ApiResult<Json<Audit>> {
    // One snapshot for all of them, so nothing changes between two checks.
    let mut tx = state.db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY").execute(&mut *tx).await?;
    let assignments = sqlx::query_scalar("SELECT count(*) FROM order_events WHERE kind = 'RIDER_ASSIGNED'")
        .fetch_one(&mut *tx)
        .await?;
    let mut checks = Vec::with_capacity(CHECKS.len());
    for (name, query) in CHECKS {
        let violations = sqlx::query_scalar(*query).fetch_one(&mut *tx).await?;
        checks.push(Check { name, violations });
    }
    let ok = checks.iter().all(|check| check.violations == 0);
    Ok(Json(Audit { ok, assignments, checks, checked_at: Utc::now() }))
}

#[derive(Serialize, ToSchema)]
pub struct Stats {
    #[schema(value_type = HashMap<String, i64>)]
    pub orders: HashMap<String, i64>,
    pub riders_on_shift: usize,
    /// Orders waiting for a rider.
    pub waiting: i64,
    /// From food ready to the first offer, over the last hour.
    pub offer_ms_p50: Option<f64>,
    pub offer_ms_p95: Option<f64>,
    /// From food ready to a rider's yes, over the last hour.
    pub assigned_ms_p50: Option<f64>,
    pub assigned_ms_p95: Option<f64>,
}

/// The city at a glance
#[utoipa::path(get, path = "/api/ops/stats", tag = "Ops", responses((status = 200, body = Stats)))]
pub async fn stats(State(state): State<AppState>) -> ApiResult<Json<Stats>> {
    #[derive(sqlx::FromRow)]
    struct Speed {
        offer_p50: Option<f64>,
        offer_p95: Option<f64>,
        assigned_p50: Option<f64>,
        assigned_p95: Option<f64>,
    }
    let orders = sqlx::query_as("SELECT status, count(*) FROM orders GROUP BY status").fetch_all(&state.db);
    let waiting =
        sqlx::query_scalar("SELECT count(*) FROM orders WHERE status = 'READY' AND rider_id IS NULL")
            .fetch_one(&state.db);
    let speed = sqlx::query_as(
        "WITH waits AS (
             SELECT extract(epoch FROM first.at - ready_at)::float8 * 1000 AS offered,
                    extract(epoch FROM assigned_at - ready_at)::float8 * 1000 AS assigned
             FROM orders LEFT JOIN LATERAL (
                 SELECT min(expires_at) - make_interval(secs => $1) AS at FROM offers WHERE order_id = orders.id
             ) first ON true
             WHERE ready_at > now() - interval '1 hour'
         )
         SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY offered) AS offer_p50,
                percentile_cont(0.95) WITHIN GROUP (ORDER BY offered) AS offer_p95,
                percentile_cont(0.5) WITHIN GROUP (ORDER BY assigned) AS assigned_p50,
                percentile_cont(0.95) WITHIN GROUP (ORDER BY assigned) AS assigned_p95
         FROM waits",
    )
    .bind(state.config.offer_ttl.as_secs_f64())
    .fetch_one(&state.db);
    let (orders, waiting, speed): (Vec<(String, i64)>, i64, Speed) =
        tokio::try_join!(orders, waiting, speed)?;
    Ok(Json(Stats {
        orders: orders.into_iter().collect(),
        riders_on_shift: state.locations.on_shift().await?.len(),
        waiting,
        offer_ms_p50: speed.offer_p50.map(f64::round),
        offer_ms_p95: speed.offer_p95.map(f64::round),
        assigned_ms_p50: speed.assigned_p50.map(f64::round),
        assigned_ms_p95: speed.assigned_p95.map(f64::round),
    }))
}
