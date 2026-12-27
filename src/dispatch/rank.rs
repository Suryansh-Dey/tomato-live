//! Who should carry an order.
//!
//! Every candidate is priced in one unit: the extra metres the fleet rides because of this
//! choice, beyond the trip from kitchen to door that someone has to make anyway.
//!
//! - For an idle rider that is exactly their distance to the kitchen, so the nearest wins.
//! - For a rider already collecting from the same kitchen and going the same way it is below
//!   zero, as the trip itself is shared. That is batching, with no special case for it.

use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use super::route::{self, Task};
use crate::geo::Point;

/// A rider in range with a free slot.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub rider_id: Uuid,
    pub at: Point,
    pub distance_m: f64,
    pub free_slots: i64,
    pub own_fleet: bool,
    pub pinged: bool,
    /// How often this order was offered to them already.
    pub offered_before: i64,
    pub carrying: Vec<Task>,
    /// Whether they have said yes to everything they carry.
    pub committed: bool,
    /// Demand over supply where they are now.
    pub zone_surge: f64,
}

/// A candidate with a price.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct Ranked {
    pub rider_id: Uuid,
    /// Straight-line metres to the kitchen.
    #[schema(example = 420)]
    pub distance_m: i64,
    /// Extra metres the fleet rides if this rider takes it. The lowest wins.
    #[schema(example = 420)]
    pub cost_m: i64,
    pub free_slots: i64,
    /// Orders they already carry that this one would share a ride with.
    pub batch_with: Vec<Uuid>,
    /// Metres saved over sending someone just for this order.
    pub batch_saves_m: i64,
    /// Added when taking them would drain a busier zone than the kitchen's.
    pub surge_penalty_m: i64,
    pub offered_before: i64,
    pub own_fleet: bool,
    pub pinged: bool,
}

/// The kitchen's side of the decision.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The longest detour a batch may add for a customer whose food is already with the rider.
    pub max_detour_m: f64,
    pub zone_surge: f64,
}

/// A rider worth this many times more surge than the kitchen's zone costs this much extra.
const SURGE_PENALTY_M: f64 = 600.0;

/// Best first.
pub fn rank(order: Task, candidates: &[Candidate], limits: Limits) -> Vec<Ranked> {
    let pickup = order.pickup.unwrap_or(order.drop);
    let trip = pickup.distance_m(order.drop);
    let mut ranked: Vec<(Ranked, f64)> = candidates
        .iter()
        .map(|candidate| {
            let (cost, saves) = price(order, candidate, trip, limits);
            // Taking a rider out of a busier zone than this one leaves that zone shorter still.
            let drained = (candidate.zone_surge - limits.zone_surge).max(0.0);
            let penalty = if drained >= 0.5 { drained * SURGE_PENALTY_M } else { 0.0 };
            let batched = saves > 0.0;
            let ranked = Ranked {
                rider_id: candidate.rider_id,
                distance_m: candidate.distance_m.round() as i64,
                cost_m: (cost + penalty).round() as i64,
                free_slots: candidate.free_slots,
                batch_with: if batched {
                    candidate.carrying.iter().map(|task| task.order_id).collect()
                } else {
                    vec![]
                },
                batch_saves_m: saves.round() as i64,
                surge_penalty_m: penalty.round() as i64,
                offered_before: candidate.offered_before,
                own_fleet: candidate.own_fleet,
                pinged: candidate.pinged,
            };
            (ranked, cost + penalty)
        })
        .collect();
    ranked.sort_by(|(a, a_cost), (b, b_cost)| {
        // The kitchen's own riders first. Then whoever hasn't let this order go by already, so a
        // timed-out offer moves on to someone new before it comes round again.
        (b.own_fleet.cmp(&a.own_fleet))
            .then(a.offered_before.cmp(&b.offered_before))
            .then(b.pinged.cmp(&a.pinged))
            .then(a_cost.total_cmp(b_cost))
    });
    ranked.into_iter().map(|(ranked, _)| ranked).collect()
}

/// Extra metres for the fleet, and metres saved by sharing a ride.
fn price(order: Task, candidate: &Candidate, trip: f64, limits: Limits) -> (f64, f64) {
    if candidate.carrying.is_empty() {
        return (candidate.distance_m, 0.0);
    }
    let without = route::best(candidate.at, &candidate.carrying);
    let mut tasks = candidate.carrying.clone();
    tasks.push(order);
    let with = route::best(candidate.at, &tasks);
    let cost = with.metres - without.metres - trip;

    // How much longer the others wait.
    let until = |route: &route::Route, id| route.until_drop(candidate.at, id).map_or(0.0, |(m, _)| m);
    let detour = (candidate.carrying.iter())
        .map(|task| until(&with, task.order_id) - until(&without, task.order_id))
        .fold(0.0, f64::max);
    if detour > limits.max_detour_m {
        return (cost.max(candidate.distance_m) + detour, 0.0);
    }
    // Someone still deciding on another order may not be going that way at all.
    if !candidate.committed {
        return (cost.max(candidate.distance_m), 0.0);
    }
    let saves = candidate.distance_m - cost;
    if saves < trip * 0.25 { (cost, 0.0) } else { (cost, saves) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::DEFAULT_CENTER as KITCHEN;

    const LIMITS: Limits = Limits { max_detour_m: 2_500.0, zone_surge: 1.0 };

    fn order(north_m: f64) -> Task {
        Task { order_id: Uuid::now_v7(), pickup: Some(KITCHEN), drop: KITCHEN.offset(north_m, 0.0) }
    }

    fn rider(east_m: f64) -> Candidate {
        let at = KITCHEN.offset(0.0, east_m);
        Candidate {
            rider_id: Uuid::now_v7(),
            at,
            distance_m: at.distance_m(KITCHEN),
            free_slots: 2,
            own_fleet: true,
            pinged: true,
            offered_before: 0,
            carrying: vec![],
            committed: true,
            zone_surge: 1.0,
        }
    }

    fn winner(order: Task, candidates: &[Candidate]) -> Ranked {
        rank(order, candidates, LIMITS).remove(0)
    }

    #[test]
    fn among_idle_riders_the_nearest_wins() {
        let riders = [rider(900.0), rider(200.0), rider(500.0)];
        let ranked = rank(order(2_000.0), &riders, LIMITS);
        let ids: Vec<_> = ranked.iter().map(|ranked| ranked.rider_id).collect();
        assert_eq!(ids, [riders[1].rider_id, riders[2].rider_id, riders[0].rider_id]);
        assert_eq!(ranked[0].cost_m, 200);
    }

    #[test]
    fn an_order_going_the_same_way_joins_the_ride() {
        let mut busy = rider(600.0);
        busy.free_slots = 1;
        busy.carrying = vec![order(2_000.0)];
        let idle = rider(100.0);
        let best = winner(order(2_300.0), &[idle, busy.clone()]);
        assert_eq!(best.rider_id, busy.rider_id);
        assert_eq!(best.batch_with, [busy.carrying[0].order_id]);
        assert!(best.cost_m < 0 && best.batch_saves_m > 2_000, "{best:?}");
    }

    #[test]
    fn an_order_going_the_other_way_does_not() {
        let mut busy = rider(100.0);
        busy.carrying = vec![order(2_000.0)];
        let idle = rider(800.0);
        assert_eq!(winner(order(-2_000.0), &[busy, idle.clone()]).rider_id, idle.rider_id);
    }

    #[test]
    fn a_batch_never_costs_a_waiting_customer_a_long_detour() {
        let mut busy = rider(50.0);
        busy.carrying = vec![Task { pickup: None, ..order(1_000.0) }];
        let limits = Limits { max_detour_m: 10.0, ..LIMITS };
        let ranked = rank(order(1_200.0), &[busy], limits);
        assert!(ranked[0].batch_with.is_empty());
    }

    #[test]
    fn a_rider_still_deciding_gets_no_batch_bonus() {
        let mut deciding = rider(400.0);
        deciding.carrying = vec![order(2_000.0)];
        deciding.committed = false;
        let idle = rider(300.0);
        assert_eq!(winner(order(2_000.0), &[deciding, idle.clone()]).rider_id, idle.rider_id);
    }

    #[test]
    fn a_timed_out_offer_moves_to_someone_new() {
        let mut ignored_it = rider(100.0);
        ignored_it.offered_before = 1;
        let next = rider(900.0);
        assert_eq!(winner(order(1_000.0), &[ignored_it, next.clone()]).rider_id, next.rider_id);
    }

    #[test]
    fn a_busier_zone_keeps_its_riders() {
        let mut in_rush = rider(300.0);
        in_rush.zone_surge = 2.5;
        let calm = rider(800.0);
        let best = winner(order(1_000.0), &[in_rush, calm.clone()]);
        assert_eq!(best.rider_id, calm.rider_id);
    }

    #[test]
    fn the_kitchens_own_fleet_comes_first() {
        let mut visitor = rider(100.0);
        visitor.own_fleet = false;
        let own = rider(1_500.0);
        assert_eq!(winner(order(1_000.0), &[visitor, own.clone()]).rider_id, own.rider_id);
    }
}
