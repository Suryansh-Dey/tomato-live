//! Finding each ready order a rider.
//!
//! `queue` decides when to look at an order, `rank` who suits it best, and `offers` holds the
//! rules for offering, accepting and moving on. `surge` watches supply and demand by zone.

pub mod offers;
pub mod queue;
pub mod rank;
pub mod route;
pub mod routes;
pub mod surge;
