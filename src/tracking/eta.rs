//! When the food arrives. The estimate adds up only what is still to happen: cooking, finding a
//! rider, the ride to the kitchen, the ride to the door, and any stop in between.

use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use utoipa::ToSchema;

use crate::{
    dispatch::route::{self, Task},
    geo::Point,
    orders::{Order, status::Status},
};

/// How a two-wheeler moves in city traffic, signals included.
const CITY_SPEED_MPS: f64 = 22.0 / 3.6;
/// Streets are longer than straight lines.
const ROAD_FACTOR: f64 = 1.35;
/// Parking, stairs, handing food over.
pub const PER_STOP_SECS: f64 = 60.0;
/// Paying takes a moment, if it hasn't happened.
const PAYMENT_SECS: f64 = 60.0;
/// Finding a rider and their ride to the kitchen, before we know who it is.
pub const FIND_RIDER_SECS: f64 = 30.0;
pub const TYPICAL_APPROACH_SECS: f64 = 240.0;
/// What a promise adds to the estimate, so a normal day keeps it.
const PROMISE_SLACK_SECS: f64 = 300.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    AwaitingPayment,
    Cooking,
    FindingRider,
    RiderToRestaurant,
    RiderToCustomer,
}

#[derive(Clone, Copy, Debug, Serialize, ToSchema)]
pub struct Eta {
    /// Seconds from now.
    #[schema(example = 840)]
    pub seconds: i64,
    /// Whole minutes from now, rounded up.
    #[schema(example = 14)]
    pub minutes: i64,
    /// The time it arrives.
    pub at: DateTime<Utc>,
    /// What the order is waiting on now.
    pub stage: Stage,
}

pub fn ride_secs(straight_line_m: f64) -> f64 {
    straight_line_m * ROAD_FACTOR / CITY_SPEED_MPS
}

/// The rider with the order: where they are, and everything they carry, this order included.
pub struct Carrier<'a> {
    pub at: Point,
    pub tasks: &'a [Task],
}

/// `None` once the order is delivered or cancelled.
pub fn estimate(order: &Order, carrier: Option<Carrier>, now: DateTime<Utc>) -> Option<Eta> {
    let trip = ride_secs(order.pickup().distance_m(order.drop())) + PER_STOP_SECS;
    // Cooking and finding a rider overlap with nothing, as a rider is only sought once it's ready.
    let after_cooking = FIND_RIDER_SECS + TYPICAL_APPROACH_SECS + PER_STOP_SECS + trip;
    let cooking = f64::from(order.prep_minutes) * 60.0;

    let (stage, seconds) = match order.status {
        Status::Delivered | Status::Cancelled => return None,
        Status::Placed => (Stage::AwaitingPayment, PAYMENT_SECS + cooking + after_cooking),
        Status::Accepted => {
            let cooked = order.accepted_at.map_or(0.0, |since| (now - since).as_seconds_f64());
            // Overdue food is still a minute away, never ready by itself.
            (Stage::Cooking, (cooking - cooked).max(60.0) + after_cooking)
        }
        Status::Ready | Status::PickedUp => {
            let stage = match (order.status, order.rider_id) {
                (Status::PickedUp, _) => Stage::RiderToCustomer,
                (_, Some(_)) => Stage::RiderToRestaurant,
                (_, None) => Stage::FindingRider,
            };
            let ridden = carrier
                .and_then(|carrier| route::best(carrier.at, carrier.tasks).until_drop(carrier.at, order.id));
            let seconds = match (ridden, stage) {
                (Some((metres, stops)), _) => ride_secs(metres) + PER_STOP_SECS * (stops + 1) as f64,
                // The rider's phone hasn't said where it is yet.
                (None, Stage::RiderToCustomer) => trip,
                (None, Stage::RiderToRestaurant) => after_cooking - FIND_RIDER_SECS,
                (None, _) => after_cooking,
            };
            (stage, seconds)
        }
    };
    let seconds = seconds.round() as i64;
    Some(Eta { seconds, minutes: (seconds + 59) / 60, at: now + TimeDelta::seconds(seconds), stage })
}

/// The time to promise a customer as their order is accepted.
pub fn promise(prep_minutes: i16, pickup: Point, drop: Point, now: DateTime<Utc>) -> DateTime<Utc> {
    let seconds = f64::from(prep_minutes) * 60.0
        + FIND_RIDER_SECS
        + TYPICAL_APPROACH_SECS
        + ride_secs(pickup.distance_m(drop))
        + 2.0 * PER_STOP_SECS
        + PROMISE_SLACK_SECS;
    now + TimeDelta::seconds(seconds as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn order(status: Status, rider: bool) -> Order {
        let mut order = Order::sample(status);
        order.rider_id = rider.then(Uuid::now_v7);
        order
    }

    fn eta_from(order: &Order, at: Point) -> i64 {
        let pickup = (order.status == Status::Ready).then(|| order.pickup());
        let tasks = [Task { order_id: order.id, pickup, drop: order.drop() }];
        estimate(order, Some(Carrier { at, tasks: &tasks }), Utc::now()).unwrap().seconds
    }

    #[test]
    fn the_eta_falls_as_the_rider_comes_closer() {
        let order = order(Status::PickedUp, true);
        let far = eta_from(&order, order.pickup());
        let near = eta_from(&order, order.drop().offset(200.0, 0.0));
        let here = eta_from(&order, order.drop());
        assert!(far > near && near > here, "{far} > {near} > {here}");
        assert_eq!(here, 60, "at the door, only the handover is left");
    }

    #[test]
    fn a_rider_still_fetching_the_food_rides_both_legs() {
        let (fetching, carrying) = (order(Status::Ready, true), order(Status::PickedUp, true));
        let at = fetching.pickup().offset(500.0, 0.0);
        assert!(eta_from(&fetching, at) > eta_from(&carrying, at));
    }

    #[test]
    fn each_stage_is_closer_than_the_one_before() {
        let now = Utc::now();
        let seconds = |order: &Order| estimate(order, None, now).unwrap().seconds;
        let placed = seconds(&order(Status::Placed, false));
        let accepted = seconds(&order(Status::Accepted, false));
        let ready = seconds(&order(Status::Ready, false));
        let on_the_way = seconds(&order(Status::PickedUp, true));
        assert!(placed > accepted && accepted > ready && ready > on_the_way);
        assert!(placed < 2 * 3600);
    }

    #[test]
    fn finished_orders_have_no_eta() {
        for status in [Status::Delivered, Status::Cancelled] {
            assert!(estimate(&order(status, true), None, Utc::now()).is_none());
        }
    }

    #[test]
    fn a_promise_leaves_room_over_the_estimate() {
        let order = order(Status::Accepted, false);
        let now = order.accepted_at.unwrap();
        let promised = promise(order.prep_minutes, order.pickup(), order.drop(), now);
        assert!(promised > estimate(&order, None, now).unwrap().at);
    }
}
