//! The dispatch queue and its workers.
//!
//! A row in `dispatch_queue` means "look at this order at `run_at`", and looking is always the
//! same step, [`step`]: read what is true now and do the next thing. A lost wake-up, a crash or
//! a second look does no harm. Workers here or on other servers share the queue, as each row is
//! taken with `FOR UPDATE SKIP LOCKED` and stays locked until its step is committed. If a worker
//! dies, its row is free again at once.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::json;
use sqlx::{PgConnection, postgres::PgListener};
use uuid::Uuid;

use super::{offers, rank, route::Task, surge};
use crate::{
    error::ApiResult,
    orders::{self, Actor, Order, status::Status},
    state::AppState,
    tracking,
};

/// Postgres tells listeners the moment a transaction that queued work commits.
const CHANNEL: &str = "dispatch";
/// How long a worker sleeps when nobody wakes it. Bounds how late an expired offer moves on.
const IDLE: Duration = Duration::from_millis(400);

/// Queues an order in the caller's transaction.
pub async fn push(tx: &mut PgConnection, order_id: Uuid) -> ApiResult<()> {
    sqlx::query(
        "INSERT INTO dispatch_queue (order_id) VALUES ($1)
         ON CONFLICT (order_id) DO UPDATE SET state = 'DUE', run_at = now()",
    )
    .bind(order_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("SELECT pg_notify($1, '')").bind(CHANNEL).execute(tx).await?;
    Ok(())
}

/// Looks at one order again now, such as after its rider said no.
///
/// Only workers hold queue rows while they wait for an order, so this must be called outside any
/// transaction that holds the order.
pub async fn poke(state: &AppState, order_id: Uuid) {
    let poked = sqlx::query("UPDATE dispatch_queue SET state = 'DUE', run_at = now() WHERE order_id = $1")
        .bind(order_id)
        .execute(&state.db)
        .await;
    wake(state, poked).await;
}

/// A slot came free: the orders that have waited longest are looked at now, not at their next try.
pub async fn capacity_freed(state: &AppState) {
    let poked = sqlx::query(
        "UPDATE dispatch_queue SET state = 'DUE', run_at = now()
         WHERE order_id IN (SELECT order_id FROM dispatch_queue WHERE state = 'WAITING'
                            ORDER BY priority LIMIT 5 FOR UPDATE SKIP LOCKED)",
    )
    .execute(&state.db)
    .await;
    wake(state, poked).await;
}

async fn wake(state: &AppState, poked: sqlx::Result<sqlx::postgres::PgQueryResult>) {
    match poked {
        Ok(rows) if rows.rows_affected() == 0 => {}
        Ok(_) => {
            // To every server's workers. If it fails, they look by themselves soon.
            let _ = sqlx::query("SELECT pg_notify($1, '')").bind(CHANNEL).execute(&state.db).await;
        }
        Err(error) => tracing::warn!(%error, "couldn't wake the dispatcher"),
    }
}

/// Starts the workers and the task that wakes them.
pub fn start(state: &AppState) {
    tokio::spawn(listen(state.clone()));
    for _ in 0..state.config.dispatch_workers {
        tokio::spawn(work(state.clone()));
    }
}

async fn listen(state: AppState) {
    loop {
        let listening = async {
            let mut listener = PgListener::connect_with(&state.db).await?;
            listener.listen(CHANNEL).await?;
            loop {
                listener.recv().await?;
                state.dispatch_wake.notify_waiters();
            }
        };
        let ended: Option<Result<(), sqlx::Error>> = state.running(listening).await;
        match ended {
            None => return,
            Some(Err(error)) => {
                tracing::warn!(%error, "the dispatch listener dropped, reconnecting");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Some(Ok(())) => {}
        }
    }
}

async fn work(state: AppState) {
    loop {
        // Listening starts before looking, so work queued in between still wakes this worker.
        let woken = state.dispatch_wake.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        match step(&state).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => {
                tracing::error!(%error, "a dispatch step failed");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        if state.running(tokio::time::timeout(IDLE, woken)).await.is_none() {
            return;
        }
    }
}

#[derive(sqlx::FromRow)]
struct Job {
    order_id: Uuid,
    priority: DateTime<Utc>,
}

/// Takes the due order that has waited longest and does the next thing for it. `false` if
/// nothing is due.
pub async fn step(state: &AppState) -> ApiResult<bool> {
    let mut tx = state.db.begin().await?;
    let job: Option<Job> = sqlx::query_as(
        "SELECT order_id, priority FROM dispatch_queue
         WHERE run_at <= clock_timestamp()
         ORDER BY priority LIMIT 1 FOR UPDATE SKIP LOCKED",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(job) = job else { return Ok(false) };

    let order = orders::lock(&mut tx, job.order_id).await?;
    if order.status != Status::Ready || order.rider_id.is_some() {
        sqlx::query("DELETE FROM dispatch_queue WHERE order_id = $1")
            .bind(order.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(true);
    }
    match offers::pending(&mut tx, order.id).await? {
        Some(offer) if !offer.expired => {
            reschedule(&mut tx, order.id, "OFFERED", offer.expires_at).await?;
            tx.commit().await?;
            return Ok(true);
        }
        Some(offer) => offers::expire(&mut tx, &offer).await?,
        None => {}
    }

    let waited = Utc::now() - job.priority;
    let offered = choose(state, &mut tx, &order, waited).await?;
    match &offered {
        Some(offer) => reschedule(&mut tx, order.id, "OFFERED", offer.expires_at).await?,
        None => reschedule(&mut tx, order.id, "WAITING", Utc::now() + retry_in(waited)).await?,
    }
    tx.commit().await?;

    if let Some(offer) = offered {
        tracing::info!(order_id = %order.id, rider_id = %offer.rider_id, "offered");
        tracking::announce(state, order.id, None).await;
    }
    Ok(true)
}

/// Nobody was free. Someone may be soon, but an order nobody has taken for ten minutes is for
/// ops to look at, not for the dispatcher to spin on.
fn retry_in(waited: TimeDelta) -> TimeDelta {
    match waited.num_seconds() {
        ..60 => TimeDelta::seconds(1),
        60..600 => TimeDelta::seconds(3),
        _ => TimeDelta::seconds(30),
    }
}

async fn reschedule(tx: &mut PgConnection, order_id: Uuid, to: &str, run_at: DateTime<Utc>) -> ApiResult<()> {
    sqlx::query(
        "UPDATE dispatch_queue SET state = $2, run_at = $3, attempts = attempts + 1 WHERE order_id = $1",
    )
    .bind(order_id)
    .bind(to)
    .bind(run_at)
    .execute(tx)
    .await?;
    Ok(())
}

/// Offers the order to the best rider who has a slot free, if anyone does.
async fn choose(
    state: &AppState,
    tx: &mut PgConnection,
    order: &Order,
    waited: TimeDelta,
) -> ApiResult<Option<offers::New>> {
    let config = &state.config;
    let zone_surge = state.surge.at(order.pickup());
    // Wider the longer the order waits, and where riders are short.
    let patience = 1.0 + waited.num_seconds().max(0) as f64 / 40.0;
    let radius_m = (config.radius_m * patience * zone_surge.sqrt()).min(config.max_radius_m);

    let nearby = state.locations.nearby(order.pickup(), radius_m, config.rider_timeout).await?;
    let candidates = offers::candidates(state, tx, order, &nearby).await?;
    let limits = rank::Limits { max_detour_m: surge::max_detour_m(zone_surge), zone_surge };
    let task = Task { order_id: order.id, pickup: Some(order.pickup()), drop: order.drop() };
    let ranked = rank::rank(task, &candidates, limits);

    for pick in &ranked {
        // Between reading and claiming, another worker may have filled this rider up.
        if !offers::claim_slot(tx, pick.rider_id, order.id).await? {
            continue;
        }
        let decision = json!({
            "reason": reason(pick),
            "radius_m": radius_m.round(),
            "zone_surge": zone_surge,
            "waited_seconds": waited.num_seconds(),
            "in_radius": nearby.len(),
            "available": ranked.len(),
            "candidates": ranked.iter().take(5).collect::<Vec<_>>(),
        });
        let offer = offers::insert(tx, order.id, pick, &decision, config.offer_ttl).await?;
        let data = json!({ "offer_id": offer.id, "rider_id": pick.rider_id, "distance_m": pick.distance_m });
        orders::record(tx, order.id, "OFFERED", Actor::DISPATCH, data).await?;
        return Ok(Some(offer));
    }
    Ok(None)
}

fn reason(pick: &rank::Ranked) -> String {
    let base = match pick.batch_with.len() {
        0 => format!("Nearest available rider, {} m from the restaurant", pick.distance_m),
        n => format!("Already going that way with {n} order(s), which saves {} m", pick.batch_saves_m),
    };
    match (pick.offered_before, pick.own_fleet) {
        (0, true) => base,
        (0, false) => format!("{base}. Borrowed from another fleet, as this one has nobody free"),
        (n, _) => format!("{base}. Asked again after letting it go by {n} time(s), as nobody else is free"),
    }
}
