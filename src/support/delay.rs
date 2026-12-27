//! Why an order is late, worked out from its timestamps. No model is involved: ops act on this,
//! and it has to be the same answer every time.

use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use utoipa::ToSchema;

use crate::{
    orders::{Order, status::Status},
    tracking::{Live, eta},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Reason {
    /// Nothing is behind.
    OnTime,
    /// The payment hasn't come through, so the kitchen hasn't started.
    AwaitingPayment,
    /// The food took longer to cook than it should.
    KitchenDelay,
    /// The food was ready, but no rider nearby had room for it.
    NoRiderAvailable,
    /// Riders were asked, and let it go by or said no.
    RidersNotResponding,
    /// The rider took long to reach the restaurant.
    RiderSlowToPickup,
    /// The ride to the customer took long.
    SlowInTransit,
    /// The rider is delivering another order on the same route.
    BatchedRoute,
    /// The rider hasn't moved for minutes.
    RiderStationary,
    /// The rider's phone has gone silent.
    RiderOffline,
    /// It was cancelled, so it isn't coming.
    Cancelled,
}

impl Reason {
    /// In words, for a customer.
    pub fn explain(self) -> &'static str {
        match self {
            Self::OnTime => "Everything is going to plan",
            Self::AwaitingPayment => {
                "The payment hasn't been confirmed yet, so the restaurant hasn't started"
            }
            Self::KitchenDelay => "The restaurant is taking longer than usual to prepare the food",
            Self::NoRiderAvailable => "The food is ready, but every rider nearby is busy",
            Self::RidersNotResponding => "The food is ready, but the riders asked so far haven't taken it",
            Self::RiderSlowToPickup => "The rider is taking longer than usual to reach the restaurant",
            Self::SlowInTransit => "The ride is taking longer than usual",
            Self::BatchedRoute => "The rider is dropping off another order on the same route",
            Self::RiderStationary => "The rider hasn't moved for a few minutes",
            Self::RiderOffline => {
                "The rider's phone has lost its connection, so their position isn't updating"
            }
            Self::Cancelled => "The order was cancelled",
        }
    }
}

/// A part of the journey, against what it should take.
#[derive(Clone, Copy, Debug, Serialize, ToSchema)]
pub struct Leg {
    pub leg: LegKind,
    #[schema(example = 22)]
    pub took_minutes: i64,
    #[schema(example = 15)]
    pub planned_minutes: i64,
    /// Whether it is still going on.
    pub ongoing: bool,
    #[serde(skip)]
    over_secs: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LegKind {
    Cooking,
    FindingRider,
    RiderToRestaurant,
    RiderToCustomer,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct Delay {
    /// Whether it did, or will, arrive after the promised time.
    pub late: bool,
    pub minutes_late: i64,
    /// What held it up most. Can be set before the order is late, if something is already behind.
    pub reason: Reason,
    pub explanation: &'static str,
    pub legs: Vec<Leg>,
}

/// What offers were made for the order.
#[derive(Clone, Copy, Debug, Default, sqlx::FromRow)]
pub struct Asked {
    /// Riders who let it go by or said no.
    pub refused: i64,
}

/// A leg this far over its plan is worth naming.
const NOTABLE_SECS: f64 = 60.0;
const STATIONARY: TimeDelta = TimeDelta::minutes(4);

pub fn classify(live: &Live, asked: Asked, now: DateTime<Utc>) -> Delay {
    let order = &live.order;
    let arrival = match order.status {
        Status::Delivered => order.delivered_at,
        Status::Cancelled => None,
        _ => live.eta().map(|eta| eta.at),
    };
    let behind = order.promised_at.zip(arrival).map_or(TimeDelta::zero(), |(promised, at)| at - promised);
    let late = behind > TimeDelta::zero();
    let legs = legs(order, now);
    let reason = reason(live, asked, &legs, late, now);
    Delay {
        late,
        minutes_late: if late { (behind.num_seconds() + 59) / 60 } else { 0 },
        reason,
        explanation: reason.explain(),
        legs,
    }
}

fn reason(live: &Live, asked: Asked, legs: &[Leg], late: bool, now: DateTime<Utc>) -> Reason {
    match live.order.status {
        Status::Cancelled => return Reason::Cancelled,
        Status::Placed => return Reason::AwaitingPayment,
        _ => {}
    }
    // Trouble with the rider right now matters more than which leg is over its plan.
    if matches!(live.order.status, Status::Ready | Status::PickedUp)
        && let Some(rider) = live.rider()
        && let Some(last) = live.last
    {
        if !rider.online {
            return Reason::RiderOffline;
        }
        if now - last.still_since > STATIONARY {
            return Reason::RiderStationary;
        }
    }
    let worst = legs.iter().max_by(|a, b| a.over_secs.total_cmp(&b.over_secs));
    let Some(worst) = worst.filter(|leg| leg.over_secs >= NOTABLE_SECS || (late && leg.over_secs > 0.0))
    else {
        return if late { Reason::SlowInTransit } else { Reason::OnTime };
    };
    match worst.leg {
        LegKind::Cooking => Reason::KitchenDelay,
        LegKind::FindingRider if asked.refused > 0 => Reason::RidersNotResponding,
        LegKind::FindingRider => Reason::NoRiderAvailable,
        _ if live.tasks.len() > 1 => Reason::BatchedRoute,
        LegKind::RiderToRestaurant => Reason::RiderSlowToPickup,
        LegKind::RiderToCustomer => Reason::SlowInTransit,
    }
}

fn legs(order: &Order, now: DateTime<Utc>) -> Vec<Leg> {
    let ended = order.cancelled_at;
    let trip = eta::ride_secs(order.pickup().distance_m(order.drop())) + eta::PER_STOP_SECS;
    [
        (LegKind::Cooking, order.accepted_at, order.ready_at, f64::from(order.prep_minutes) * 60.0),
        (LegKind::FindingRider, order.ready_at, order.assigned_at, eta::FIND_RIDER_SECS),
        (
            LegKind::RiderToRestaurant,
            order.assigned_at,
            order.picked_up_at,
            eta::TYPICAL_APPROACH_SECS + eta::PER_STOP_SECS,
        ),
        (LegKind::RiderToCustomer, order.picked_up_at, order.delivered_at, trip),
    ]
    .into_iter()
    .filter_map(|(leg, from, to, planned)| {
        let took = (to.or(ended).unwrap_or(now) - from?).as_seconds_f64();
        Some(Leg {
            leg,
            took_minutes: (took / 60.0).round() as i64,
            planned_minutes: (planned / 60.0).ceil() as i64,
            ongoing: to.is_none() && ended.is_none(),
            over_secs: took - planned,
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{geo::DEFAULT_CENTER, riders::location::Last};
    use uuid::Uuid;

    fn ago(minutes: i64) -> DateTime<Utc> {
        Utc::now() - TimeDelta::minutes(minutes)
    }

    fn classify_order(order: Order, last: Option<Last>, refused: i64) -> Delay {
        classify(&Live::sample(order, last), Asked { refused }, Utc::now())
    }

    /// Accepted 20 minutes ago, cooked in time, and promised within half an hour.
    fn ready() -> Order {
        let mut order = Order::sample(Status::Ready);
        order.accepted_at = Some(ago(20));
        order.ready_at = Some(ago(5));
        order.promised_at = Some(ago(-30));
        order
    }

    #[test]
    fn a_fresh_order_is_on_time() {
        let mut order = Order::sample(Status::Accepted);
        order.promised_at = Some(eta::promise(order.prep_minutes, order.pickup(), order.drop(), Utc::now()));
        let delay = classify_order(order, None, 0);
        assert_eq!((delay.late, delay.minutes_late, delay.reason), (false, 0, Reason::OnTime));
    }

    #[test]
    fn a_slow_kitchen_is_named() {
        let mut order = Order::sample(Status::Accepted);
        order.accepted_at = Some(ago(40));
        order.promised_at = Some(ago(5));
        let delay = classify_order(order, None, 0);
        assert!(delay.late && delay.minutes_late > 5);
        assert_eq!(delay.reason, Reason::KitchenDelay);
    }

    #[test]
    fn having_no_rider_is_told_from_riders_not_answering() {
        assert_eq!(classify_order(ready(), None, 0).reason, Reason::NoRiderAvailable);
        assert_eq!(classify_order(ready(), None, 2).reason, Reason::RidersNotResponding);
    }

    #[test]
    fn a_silent_or_parked_rider_is_noticed_before_the_order_is_late() {
        let mut order = ready();
        order.rider_id = Some(Uuid::now_v7());
        order.assigned_at = Some(ago(4));
        let last = |seen, still_since| {
            Some(Last { at: DEFAULT_CENTER, seen: ago(seen), still_since: ago(still_since) })
        };
        let silent = classify_order(order.clone(), last(3, 3), 0);
        assert_eq!((silent.late, silent.reason), (false, Reason::RiderOffline));
        assert_eq!(classify_order(order, last(0, 6), 0).reason, Reason::RiderStationary);
    }

    #[test]
    fn a_delivered_order_remembers_what_held_it_up() {
        let mut order = ready();
        order.status = Status::Delivered;
        order.accepted_at = Some(ago(60));
        order.ready_at = Some(ago(45));
        order.assigned_at = Some(ago(20));
        order.picked_up_at = Some(ago(16));
        order.delivered_at = Some(ago(2));
        order.promised_at = Some(ago(25));
        let delay = classify_order(order, None, 0);
        assert_eq!((delay.minutes_late, delay.reason), (23, Reason::NoRiderAvailable));
    }
}
