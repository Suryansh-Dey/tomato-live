//! Whole-service tests: real HTTP against real servers, each test with a database of its own.
//! They need `DATABASE_URL` and `REDIS_URL`.

mod app;
mod dispatch;
mod orders;
mod payments;
mod support;
mod tracking;
