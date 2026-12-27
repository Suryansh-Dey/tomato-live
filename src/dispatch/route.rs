//! The shortest way round a rider's stops: every food picked up before it is dropped.

use uuid::Uuid;

use crate::geo::Point;

/// An order a rider carries, or would.
#[derive(Clone, Copy, Debug)]
pub struct Task {
    pub order_id: Uuid,
    /// `None` once the food is on the bike.
    pub pickup: Option<Point>,
    pub drop: Point,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum StopKind {
    Pickup,
    Drop,
}

#[derive(Clone, Copy, Debug)]
pub struct Stop {
    pub order_id: Uuid,
    pub kind: StopKind,
    pub at: Point,
}

#[derive(Clone, Debug, Default)]
pub struct Route {
    pub stops: Vec<Stop>,
    pub metres: f64,
}

/// Up to this many orders, every sequence is tried: 4 orders have at most 2,520.
const EXHAUSTIVE: usize = 4;

pub fn best(start: Point, tasks: &[Task]) -> Route {
    if tasks.len() > EXHAUSTIVE {
        return nearest_next(start, tasks);
    }
    let mut search = Search { best: Route { stops: vec![], metres: f64::INFINITY }, path: vec![] };
    search.visit(start, 0.0, &mut tasks.to_vec());
    search.best
}

struct Search {
    best: Route,
    path: Vec<Stop>,
}

impl Search {
    fn visit(&mut self, at: Point, metres: f64, left: &mut Vec<Task>) {
        if metres >= self.best.metres {
            return;
        }
        if left.is_empty() {
            self.best = Route { stops: self.path.clone(), metres };
            return;
        }
        for i in 0..left.len() {
            let task = left[i];
            let stop = next_stop(&task);
            self.path.push(stop);
            match stop.kind {
                StopKind::Pickup => {
                    left[i].pickup = None;
                    self.visit(stop.at, metres + at.distance_m(stop.at), left);
                    left[i] = task;
                }
                StopKind::Drop => {
                    left.remove(i);
                    self.visit(stop.at, metres + at.distance_m(stop.at), left);
                    left.insert(i, task);
                }
            }
            self.path.pop();
        }
    }
}

fn next_stop(task: &Task) -> Stop {
    match task.pickup {
        Some(at) => Stop { order_id: task.order_id, kind: StopKind::Pickup, at },
        None => Stop { order_id: task.order_id, kind: StopKind::Drop, at: task.drop },
    }
}

fn nearest_next(start: Point, tasks: &[Task]) -> Route {
    let (mut at, mut left, mut route) = (start, tasks.to_vec(), Route::default());
    while let Some((i, stop)) = left
        .iter()
        .map(next_stop)
        .enumerate()
        .min_by(|(_, a), (_, b)| at.distance_m(a.at).total_cmp(&at.distance_m(b.at)))
    {
        route.metres += at.distance_m(stop.at);
        route.stops.push(stop);
        at = stop.at;
        match stop.kind {
            StopKind::Pickup => left[i].pickup = None,
            StopKind::Drop => drop(left.remove(i)),
        }
    }
    route
}

impl Route {
    /// Metres ridden, and stops made on the way, before `order_id`'s food is dropped.
    pub fn until_drop(&self, start: Point, order_id: Uuid) -> Option<(f64, usize)> {
        let (mut at, mut metres) = (start, 0.0);
        for (before, stop) in self.stops.iter().enumerate() {
            metres += at.distance_m(stop.at);
            at = stop.at;
            if stop.order_id == order_id && stop.kind == StopKind::Drop {
                return Some((metres, before));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::DEFAULT_CENTER as KITCHEN;

    fn task(pickup: Option<Point>, drop: Point) -> Task {
        Task { order_id: Uuid::now_v7(), pickup, drop }
    }

    #[test]
    fn two_orders_the_same_way_cost_little_more_than_one() {
        let near = task(Some(KITCHEN), KITCHEN.offset(2_000.0, 0.0));
        let far = task(Some(KITCHEN), KITCHEN.offset(3_000.0, 0.0));
        let route = best(KITCHEN, &[far, near]);
        assert!((route.metres - 3_000.0).abs() < 5.0, "{}", route.metres);
        let drops: Vec<_> = route.stops[2..].iter().map(|stop| stop.order_id).collect();
        assert_eq!(drops, [near.order_id, far.order_id], "the near one is dropped on the way");
    }

    #[test]
    fn food_is_picked_up_before_it_is_dropped() {
        // The rider stands at the drop, so only the rule keeps them from "delivering" first.
        let order = task(Some(KITCHEN), KITCHEN.offset(1_000.0, 0.0));
        let route = best(order.drop, &[order]);
        assert_eq!(route.stops[0].kind, StopKind::Pickup);
        assert!((route.metres - 2_000.0).abs() < 5.0);
    }

    #[test]
    fn a_drop_after_another_counts_the_ride_through_it() {
        let first = task(None, KITCHEN.offset(1_000.0, 0.0));
        let second = task(None, KITCHEN.offset(1_500.0, 0.0));
        let route = best(KITCHEN, &[first, second]);
        let (metres, before) = route.until_drop(KITCHEN, second.order_id).unwrap();
        assert!((metres - 1_500.0).abs() < 5.0);
        assert_eq!(before, 1);
    }

    #[test]
    fn a_full_bike_still_gets_a_complete_route() {
        let tasks: Vec<_> =
            (1..=6).map(|i| task(Some(KITCHEN), KITCHEN.offset(f64::from(i) * 300.0, 0.0))).collect();
        assert_eq!(best(KITCHEN, &tasks).stops.len(), 12);
    }
}
