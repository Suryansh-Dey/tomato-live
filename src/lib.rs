//! Tomato Live: takes orders, finds each one a rider, and shows the customer where they are.
//!
//! Postgres is the truth: orders, offers, who carries what, and the dispatch queue. Redis holds
//! what is only true for a moment: positions, announcements and rate limits. Losing Redis loses
//! no order.

pub mod auth;
pub mod config;
pub mod dispatch;
pub mod error;
pub mod eval;
pub mod geo;
pub mod http;
pub mod input;
pub mod limits;
pub mod ops;
pub mod orders;
pub mod payments;
pub mod riders;
pub mod state;
pub mod support;
pub mod tracking;
