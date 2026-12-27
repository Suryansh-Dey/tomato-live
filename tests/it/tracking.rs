use std::time::Duration;

use reqwest::Method;
use serde_json::Value;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::{sync::mpsc::UnboundedReceiver, time::timeout};

use crate::app::{App, KITCHEN, config};

/// The next event for which `wanted` holds, skipping others.
async fn next(events: &mut UnboundedReceiver<Value>, wanted: impl Fn(&Value) -> bool) -> Value {
    let search = async {
        loop {
            let event = events.recv().await.expect("the stream ended early");
            if wanted(&event) {
                return event;
            }
        }
    };
    timeout(Duration::from_secs(8), search).await.expect("the event never came")
}

#[sqlx::test]
async fn a_customer_sees_every_step_and_the_rider_move(_: PgPoolOptions, db: PgConnectOptions) {
    // Pings reach one server and the stream is on another only through Redis.
    let app = App::with(db, 2, config()).await;
    let city = app.city(1, 1, 1).await;
    let rider = &city.riders[0];
    app.ping(rider, 500.0).await;
    let order = app.paid(&city, 3_000.0).await;
    let mut events = app.track(&order, &city.customers[0]).await;

    let first = next(&mut events, |_| true).await;
    assert_eq!((first["type"].as_str(), first["status"].as_str()), (Some("snapshot"), Some("ACCEPTED")));
    app.move_to(&order, "READY", &city.kitchen).await;
    next(&mut events, |event| event["status"] == "READY").await;
    let (_, offer) = app.offered(&city, &order).await;
    app.accept_on(1, rider, &offer).await;
    let assigned = next(&mut events, |event| event["type"] == "rider_assigned").await;
    assert_eq!(assigned["rider"]["id"], rider.id.as_str());
    app.move_to(&order, "PICKED_UP", rider).await;
    next(&mut events, |event| event["status"] == "PICKED_UP").await;

    let mut last_eta = i64::MAX;
    for north_m in [500.0, 1_500.0, 2_500.0] {
        app.ping(rider, north_m).await;
        let moved = next(&mut events, |event| event["type"] == "location").await;
        let lat = moved["location"]["lat"].as_f64().unwrap();
        assert!((lat - (KITCHEN.0 + north_m / 111_195.0)).abs() < 1e-9);
        let eta = moved["eta_seconds"].as_i64().unwrap();
        assert!(eta < last_eta, "closer, yet the ETA went from {last_eta} to {eta}");
        last_eta = eta;
    }

    app.move_to(&order, "DELIVERED", rider).await;
    let last = next(&mut events, |event| event["final"] == true).await;
    assert_eq!((last["status"].as_str(), last["eta_seconds"].is_null()), (Some("DELIVERED"), true));
    let closed = timeout(Duration::from_secs(2), events.recv()).await.expect("the stream stayed open");
    assert!(closed.is_none());
}

#[sqlx::test]
async fn a_rider_going_silent_shows_on_the_stream(_: PgPoolOptions, db: PgConnectOptions) {
    let short = tomato_live::config::Config { rider_timeout: Duration::from_secs(1), ..config() };
    let app = App::with(db, 1, short).await;
    let city = app.city(1, 1, 1).await;
    app.ping(&city.riders[0], 500.0).await;
    let order = app.ready(&city, 2_000.0).await;
    let (rider, offer) = app.offered(&city, &order).await;
    app.accept(rider, &offer).await;
    app.ping(rider, 400.0).await;
    let mut events = app.track(&order, &city.customers[0]).await;
    next(&mut events, |event| event["rider"]["online"] == true).await;
    let silent = next(&mut events, |event| event["rider"]["online"] == false).await;
    assert!(silent["location"].is_object(), "the last known position is still shown");
}

#[sqlx::test]
async fn a_stream_is_for_those_in_the_order(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let city = app.city(0, 2, 1).await;
    let order = app.place(&city, 1_000.0).await;
    let path = format!("/api/orders/{order}/track");
    let open = async |path: &str, token: &str| app.call(Method::GET, path, token, Value::Null).await.0;
    assert_eq!(open(&path, "").await, 401);
    assert_eq!(open(&path, &city.customers[1].token).await, 403);
    let by_query = format!("{path}?token={}", city.customers[1].token);
    assert_eq!(open(&by_query, "").await, 403);

    // A finished order's stream says so and closes, so this ends by itself.
    app.move_to(&order, "CANCELLED", &city.customers[0]).await;
    let by_query = format!("{path}?token={}", city.customers[0].token);
    assert_eq!(timeout(Duration::from_secs(2), open(&by_query, "")).await, Ok(200));
}

/// A status change whose announcement never arrives, while the rider keeps moving.
#[sqlx::test]
async fn a_lost_announcement_is_made_up_for(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let city = app.city(1, 1, 1).await;
    let order = app.ready(&city, 2_000.0).await;
    let (rider, offer) = app.offered(&city, &order).await;
    app.accept(rider, &offer).await;
    let mut events = app.track(&order, &city.customers[0]).await;
    // Written behind the service's back, so nothing is announced.
    sqlx::query("UPDATE orders SET status = 'PICKED_UP', picked_up_at = now()")
        .execute(&app.servers[0].1.db)
        .await
        .unwrap();
    let keep_moving = async {
        for i in 0..40 {
            app.ping(rider, f64::from(i) * 20.0).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("eight seconds later, the stream still doesn't know");
    };
    tokio::select! {
        _ = next(&mut events, |event| event["status"] == "PICKED_UP") => {}
        () = keep_moving => {}
    }
}
