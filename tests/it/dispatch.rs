use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use futures::future::join_all;
use reqwest::Method;
use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tomato_live::config::Config;

use crate::app::{App, City, KITCHEN, Wire, code, config, eventually};

#[sqlx::test]
async fn of_forty_simultaneous_accepts_on_two_servers_one_wins(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::with(db, 2, config()).await;
    let city = app.city(1, 1, 2).await;
    let order = app.ready(&city, 2_000.0).await;
    let (rider, offer) = app.offered(&city, &order).await;

    let answers = join_all((0..40).map(|i| app.accept_on(i, rider, &offer))).await;

    let won = answers.iter().filter(|(status, _)| *status == 200).count();
    assert_eq!(won, 1);
    for (status, body) in answers.iter().filter(|(status, _)| *status != 200) {
        assert_eq!((*status, code(body)), (409, "offer_already_accepted"));
        assert_eq!(body["error"]["details"]["assigned_to_you"], true);
    }
    app.assert_audit().await;
}

#[sqlx::test]
async fn an_unanswered_offer_moves_on_and_its_late_yes_is_refused(_: PgPoolOptions, db: PgConnectOptions) {
    let quick = tomato_live::config::Config { offer_ttl: Duration::from_millis(700), ..config() };
    let app = App::with(db, 1, quick).await;
    let city = app.city(2, 1, 1).await;
    app.ping(&city.riders[0], 300.0).await;
    app.ping(&city.riders[1], 900.0).await;
    let order = app.ready(&city, 2_000.0).await;

    let (first, first_offer) = app.offered(&city, &order).await;
    assert_eq!(first.id, city.riders[0].id, "the nearest is asked first");
    let moved_on = eventually(Duration::from_secs(3), async || {
        app.offers(&city.riders[1]).await.into_iter().next().map(|(offer, _)| offer)
    });
    let second_offer = moved_on.await.expect("the next rider was never asked");

    let (status, body) = app.accept(first, &first_offer).await;
    assert_eq!((status, code(&body)), (409, "offer_expired"));
    assert_eq!(app.accept(&city.riders[1], &second_offer).await.0, 200);
    let (status, body) = app.accept(first, &first_offer).await;
    assert_eq!((status, code(&body)), (409, "offer_expired"), "still too late once someone has it");
    let view = app.get(&format!("/api/orders/{order}"), &city.kitchen.token).await;
    assert_eq!(view["rider_id"], city.riders[1].id.as_str());
    app.assert_audit().await;
}

/// Riders say yes at the very moment their offers run out, over and over.
#[sqlx::test]
async fn a_yes_racing_the_clock_either_counts_or_doesnt(_: PgPoolOptions, db: PgConnectOptions) {
    let quick = tomato_live::config::Config { offer_ttl: Duration::from_millis(250), ..config() };
    let app = App::with(db, 2, quick).await;
    let city = app.city(6, 1, 2).await;
    let orders = join_all((0..12).map(|i| app.ready(&city, 1_000.0 + f64::from(i) * 100.0))).await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let wins = join_all(city.riders.iter().enumerate().map(async |(i, rider)| {
        let mut wins = vec![];
        while tokio::time::Instant::now() < deadline && wins.len() < 2 {
            for (offer, order) in app.offers(rider).await {
                tokio::time::sleep(Duration::from_millis(200 + 7 * i as u64)).await;
                match app.accept_on(i, rider, &offer).await {
                    (200, _) => wins.push((order, rider.id.clone())),
                    (status, body) => assert_eq!((status, code(&body)), (409, "offer_expired")),
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        wins
    }))
    .await
    .concat();

    // Whoever was told yes has the order, and nobody else was.
    let mut owners = HashMap::new();
    for (order, rider) in wins {
        assert!(owners.insert(order, rider).is_none(), "two riders were told yes");
    }
    for order in &orders {
        let view = app.get(&format!("/api/orders/{order}"), &city.kitchen.token).await;
        assert_eq!(view["rider_id"].as_str(), owners.get(order).map(String::as_str));
    }
    assert!(!owners.is_empty(), "the race never let anyone win, so it tested nothing");
    app.assert_audit().await;
}

#[sqlx::test]
async fn a_yes_racing_a_cancellation_leaves_one_truth(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::with(db, 2, config()).await;
    let city = app.city(10, 1, 1).await;
    let orders = join_all((0..10).map(|_| app.ready(&city, 1_500.0))).await;
    join_all(orders.iter().map(async |order| {
        let (rider, offer) = app.offered(&city, order).await;
        let (accepted, cancelled) =
            tokio::join!(app.accept_on(1, rider, &offer), app.move_to(order, "CANCELLED", &city.kitchen));
        // Cancelling is allowed either way round. The yes is what may come too late.
        assert_eq!(cancelled.0, 200, "{}", cancelled.1);
        assert!(accepted.0 == 200 || code(&accepted.1) == "offer_revoked", "{}", accepted.1);
    }))
    .await;
    for rider in &city.riders {
        let load = app.get(&format!("/api/riders/{}", rider.id), &rider.token).await["load"].clone();
        assert_eq!(load, 0, "a cancelled order still holds a slot");
    }
    app.assert_audit().await;
}

/// More orders than riders can carry, on two servers at once.
#[sqlx::test]
async fn nobody_is_ever_over_capacity_and_waiting_orders_get_the_next_slot(
    _: PgPoolOptions,
    db: PgConnectOptions,
) {
    let app = App::with(db, 2, config()).await;
    let city = app.city(5, 1, 2).await;
    let orders = join_all((0..16).map(|i| app.ready(&city, 1_000.0 + f64::from(i) * 50.0))).await;

    let held = eventually(Duration::from_secs(5), async || {
        let offers = join_all(city.riders.iter().map(|rider| app.offers(rider))).await;
        (offers.iter().map(Vec::len).sum::<usize>() == 10).then_some(offers)
    });
    let held = held.await.expect("ten slots should hold ten offers");
    assert!(held.iter().all(|offers| offers.len() == 2));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(count_offers(&app, &city).await, 10, "a full rider was offered another order");

    // Everyone works until all is delivered.
    let work = join_all(city.riders.iter().enumerate().map(async |(i, rider)| {
        for _ in 0..200 {
            for (offer, order) in app.offers(rider).await {
                if app.accept_on(i, rider, &offer).await.0 == 200 {
                    assert_eq!(app.move_to(&order, "PICKED_UP", rider).await.0, 200);
                    assert_eq!(app.move_to(&order, "DELIVERED", rider).await.0, 200);
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            if app.get("/api/ops/stats", "").await["orders"]["DELIVERED"] == orders.len() {
                return;
            }
        }
        panic!("orders were left behind");
    }));
    work.await;
    app.assert_audit().await;
}

async fn count_offers(app: &App, city: &City) -> usize {
    join_all(city.riders.iter().map(|rider| app.offers(rider))).await.iter().map(Vec::len).sum()
}

#[sqlx::test]
async fn a_no_asks_the_next_rider_at_once(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let city = app.city(2, 1, 1).await;
    app.ping(&city.riders[0], 200.0).await;
    app.ping(&city.riders[1], 800.0).await;
    let order = app.ready(&city, 2_000.0).await;
    let (rider, offer) = app.offered(&city, &order).await;
    let path = format!("/api/riders/{}/offers/{offer}/decline", rider.id);
    assert_eq!(app.call(Method::POST, &path, &rider.token, json!({})).await.0, 200);

    let (next, _) = app.offered(&city, &order).await;
    assert_eq!(next.id, city.riders[1].id);
    let (status, body) = app.accept(rider, &offer).await;
    assert_eq!((status, code(&body)), (409, "offer_declined"));
}

#[sqlx::test]
async fn an_order_on_the_way_joins_a_riders_route(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let city = app.city(2, 1, 2).await;
    app.ping(&city.riders[0], 100.0).await;
    app.ping(&city.riders[1], 150.0).await;
    let first = app.ready(&city, 3_000.0).await;
    let (rider, offer) = app.offered(&city, &first).await;
    assert_eq!(app.accept(rider, &offer).await.0, 200);

    // The other rider is idle and just as near, but this one is going there anyway.
    let second = app.ready(&city, 3_300.0).await;
    let (same, offer) = app.offered(&city, &second).await;
    assert_eq!(same.id, rider.id);
    assert_eq!(app.accept(same, &offer).await.0, 200);
    let view = app.get(&format!("/api/orders/{second}"), &city.customers[0].token).await;
    assert_eq!(view["batched_with"], json!([first]));
    let why = app.get(&format!("/api/orders/{second}/dispatch"), &city.kitchen.token).await;
    assert!(why["offers"][0]["decision"]["reason"].as_str().unwrap().contains("Already going that way"));
    let route = app.get(&format!("/api/riders/{}", rider.id), &rider.token).await;
    assert_eq!((route["load"].as_i64(), route["route"].as_array().unwrap().len()), (Some(2), 4));
}

#[sqlx::test]
async fn a_silent_rider_goes_offline_and_isnt_asked(_: PgPoolOptions, db: PgConnectOptions) {
    let short = tomato_live::config::Config { rider_timeout: Duration::from_millis(1_500), ..config() };
    let app = App::with(db, 1, short).await;
    let city = app.city(2, 1, 1).await;
    let (silent, talking) = (&city.riders[0], &city.riders[1]);
    app.ping(silent, 50.0).await;
    let status = app.get(&format!("/api/riders/{}", silent.id), &silent.token).await;
    assert_eq!(status["online"], true);
    for _ in 0..9 {
        app.ping(talking, 2_000.0).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let status = app.get(&format!("/api/riders/{}", silent.id), &silent.token).await;
    assert_eq!(status["online"], false);

    let order = app.ready(&city, 1_000.0).await;
    let (asked, _) = app.offered(&city, &order).await;
    assert_eq!(asked.id, talking.id, "the nearer rider is offline");
}

/// Another test run in the same place must not take this one's riders.
#[sqlx::test]
async fn each_eval_run_keeps_its_own_riders(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let abandoned = app.city(0, 1, 1).await;
    let left_over = app.ready(&abandoned, 1_000.0).await;
    let city = app.city(1, 1, 1).await;
    app.ping(&city.riders[0], 100.0).await;
    let order = app.ready(&city, 1_000.0).await;
    app.offered(&city, &order).await;
    let view = app.get(&format!("/api/orders/{left_over}"), &abandoned.kitchen.token).await;
    assert_eq!((view["status"].as_str(), view["rider_id"].as_str()), (Some("READY"), None));
}

#[sqlx::test]
async fn an_offer_belongs_to_its_rider(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let city = app.city(2, 1, 1).await;
    let order = app.ready(&city, 1_000.0).await;
    let (rider, offer) = app.offered(&city, &order).await;
    let other = city.riders.iter().find(|other| other.id != rider.id).unwrap();
    let path = format!("/api/orders/{order}");
    assert_eq!(app.call(Method::GET, &path, &rider.token, json!(null)).await.0, 200, "to decide on it");
    assert_eq!(app.call(Method::GET, &path, &other.token, json!(null)).await.0, 403);
    assert_eq!(app.accept(other, &offer).await.0, 403);
    let path = format!("/api/riders/{}/offers/{offer}/accept", rider.id);
    assert_eq!(app.call(Method::POST, &path, &other.token, json!({})).await.0, 403);
    assert_eq!(app.call(Method::POST, &path, "", json!({})).await.0, 401);
    assert_eq!(app.accept(rider, "0199f0c2-7a5e-7c11-9a51-3f1f0c0a7b52").await.0, 404);
}

/// Quiet riders are swept off the map every two seconds. Between two sweeps, the search itself
/// must leave them out. No workers run here, so there is no sweep.
#[sqlx::test]
async fn a_search_leaves_out_quiet_riders_before_any_sweep(_: PgPoolOptions, db: PgConnectOptions) {
    let pool = PgPoolOptions::new().connect_with(db).await.unwrap();
    let state = tomato_live::state::AppState::with_db(config(), pool).await.unwrap();
    let (at, rider) = (tomato_live::geo::DEFAULT_CENTER, uuid::Uuid::now_v7());
    state.locations.ping(rider, at).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let found = async |quiet_after| state.locations.nearby(at, 1_000.0, quiet_after).await.unwrap().len();
    assert_eq!(found(Duration::from_secs(60)).await, 1);
    assert_eq!(found(Duration::from_millis(100)).await, 0);
}

#[sqlx::test]
async fn an_order_made_while_redis_is_down_goes_out_when_it_is_back(_: PgPoolOptions, db: PgConnectOptions) {
    let mut wire = Wire::new(&config().redis_url).await;
    let app = App::with(db, 1, Config { redis_url: wire.url.clone(), ..config() }).await;
    let city = app.city(1, 1, 1).await;
    let rider = &city.riders[0];

    wire.cut().await;
    let started = Instant::now();
    let order = app.ready(&city, 1_000.0).await;
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "placed, paid and cooked without hanging, not in {took:?}");
    let at = json!({ "lat": KITCHEN.0, "lng": KITCHEN.1 });
    let path = format!("/api/riders/{}/location", rider.id);
    let (status, answer) = app.call(Method::POST, &path, &rider.token, at).await;
    assert_eq!((status, code(&answer)), (503, "unavailable"));
    assert!(app.offers(rider).await.is_empty());

    wire.mend().await;
    let (rider, offer) = app.offered(&city, &order).await;
    assert_eq!(app.accept(rider, &offer).await.0, 200);
    app.assert_audit().await;
}
