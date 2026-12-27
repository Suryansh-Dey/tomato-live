//! Where riders are short.
//!
//! Every few seconds the city is counted by zone: orders that need a rider now or soon, against
//! free slots of riders on shift. The dispatcher uses the ratio three ways. Where riders are
//! short it searches wider and accepts longer batches, and it avoids pulling riders out of a
//! zone that is busier than the kitchen's.

use std::{
    collections::HashMap,
    sync::{PoisonError, RwLock},
    time::Duration,
};

use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{error::ApiResult, geo::Point, state::AppState};

/// About 2.2 km.
const ZONE_DEGREES: f64 = 0.02;
/// Fewer orders than this in a zone isn't a rush, whatever the ratio.
const MIN_DEMAND: f64 = 3.0;
const MAX_SURGE: f64 = 3.0;

type ZoneKey = (i32, i32);

fn zone(at: Point) -> ZoneKey {
    ((at.lat / ZONE_DEGREES).floor() as i32, (at.lng / ZONE_DEGREES).floor() as i32)
}

#[derive(Clone, Copy, Debug, Serialize, ToSchema)]
pub struct Zone {
    pub center: Point,
    /// Orders that need a rider: ready ones, and half of those still cooking.
    #[schema(example = 12.0)]
    pub demand: f64,
    /// Free slots of riders on shift here.
    #[schema(example = 4)]
    pub supply: i64,
    /// 1 is calm, 3 is the most.
    #[schema(example = 2.2)]
    pub surge: f64,
}

#[derive(Default)]
pub struct Surge(RwLock<HashMap<ZoneKey, Zone>>);

impl Surge {
    pub fn at(&self, at: Point) -> f64 {
        let zones = self.0.read().unwrap_or_else(PoisonError::into_inner);
        zones.get(&zone(at)).map_or(1.0, |zone| zone.surge)
    }

    /// The busiest zones first.
    pub fn zones(&self) -> Vec<Zone> {
        let zones = self.0.read().unwrap_or_else(PoisonError::into_inner);
        let mut zones: Vec<Zone> = zones.values().copied().collect();
        zones.sort_by(|a, b| b.surge.total_cmp(&a.surge).then(b.demand.total_cmp(&a.demand)));
        zones
    }

    fn set(&self, zones: HashMap<ZoneKey, Zone>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = zones;
    }
}

fn ratio(demand: f64, supply: i64) -> f64 {
    if demand < MIN_DEMAND {
        return 1.0;
    }
    let ratio = demand / (supply.max(1) as f64);
    (ratio.clamp(1.0, MAX_SURGE) * 100.0).round() / 100.0
}

/// How much longer a waiting customer's trip may get for a batch: more when riders are short.
pub fn max_detour_m(surge: f64) -> f64 {
    1_500.0 * surge.min(2.0)
}

pub async fn run(state: AppState) {
    let mut ticks = tokio::time::interval(Duration::from_secs(3));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    while state.running(ticks.tick()).await.is_some() {
        match count(&state).await {
            Ok(zones) => state.surge.set(zones),
            Err(error) => tracing::warn!(%error, "couldn't count zones"),
        }
    }
}

async fn count(state: &AppState) -> ApiResult<HashMap<ZoneKey, Zone>> {
    let orders: Vec<(f64, f64, bool)> = sqlx::query_as(
        "SELECT pickup_lat, pickup_lng, status = 'READY' FROM orders
         WHERE rider_id IS NULL AND status IN ('ACCEPTED', 'READY') AND placed_at > now() - interval '3 hours'",
    )
    .fetch_all(&state.db)
    .await?;
    let on_shift = state.locations.on_shift().await?;
    let ids: Vec<Uuid> = on_shift.keys().copied().collect();
    let free: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT rider_id, count(*) FROM rider_slots
         WHERE order_id IS NULL AND rider_id = ANY($1) GROUP BY rider_id",
    )
    .bind(&ids)
    .fetch_all(&state.db)
    .await?;

    let mut tally: HashMap<ZoneKey, (f64, i64)> = HashMap::new();
    for (lat, lng, ready) in orders {
        tally.entry(zone(Point { lat, lng })).or_default().0 += if ready { 1.0 } else { 0.5 };
    }
    for (rider, slots) in free {
        tally.entry(zone(on_shift[&rider])).or_default().1 += slots;
    }
    let zones = tally.into_iter().map(|(key, (demand, supply))| {
        let center = Point {
            lat: (f64::from(key.0) + 0.5) * ZONE_DEGREES,
            lng: (f64::from(key.1) + 0.5) * ZONE_DEGREES,
        };
        (key, Zone { center, demand, supply, surge: ratio(demand, supply) })
    });
    Ok(zones.collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surge_needs_real_demand_and_has_a_ceiling() {
        assert_eq!(ratio(2.0, 0), 1.0, "two orders aren't a rush");
        assert_eq!(ratio(10.0, 20), 1.0, "plenty of riders");
        assert_eq!(ratio(10.0, 5), 2.0);
        assert_eq!(ratio(100.0, 0), MAX_SURGE);
    }
}
