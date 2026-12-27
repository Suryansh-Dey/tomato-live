use std::collections::HashSet;

use futures::future::join_all;
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::app::{App, code, config, order_body, text};

#[sqlx::test]
async fn one_key_makes_one_order_however_often_it_is_sent(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::with(db, 2, config()).await;
    let city = app.city(0, 2, 1).await;
    let body = order_body(&city, 1_000.0);
    let send = |server| app.place_with(server, &city.customers[0], Some("key-1"), body.clone());
    let answers = join_all((0..30).map(send)).await;

    assert_eq!(answers.iter().filter(|(status, _)| *status == 201).count(), 1);
    assert!(answers.iter().all(|(status, _)| matches!(status, 200 | 201)));
    let ids: HashSet<String> = answers.iter().map(|(_, order)| text(&order["id"])).collect();
    assert_eq!(ids.len(), 1);

    let other_body = order_body(&city, 2_000.0);
    let (status, answer) = app.place_with(0, &city.customers[0], Some("key-1"), other_body).await;
    assert_eq!((status, code(&answer)), (422, "idempotency_key_reused"));
    // Keys are each customer's own.
    let (status, theirs) = app.place_with(0, &city.customers[1], Some("key-1"), body.clone()).await;
    assert_eq!(status, 201);
    assert!(!ids.contains(&text(&theirs["id"])));
    let (status, answer) = app.place_with(0, &city.customers[0], None, body).await;
    assert_eq!((status, code(&answer)), (400, "idempotency_key_required"));
}

#[sqlx::test]
async fn an_order_goes_through_its_states_in_order_only(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let city = app.city(1, 1, 1).await;
    let (kitchen, rider) = (&city.kitchen, &city.riders[0]);
    let order = app.place(&city, 1_000.0).await;

    let refused = async |status: &str, by, expected: (u16, &str)| {
        let (got, body) = app.move_to(&order, status, by).await;
        assert_eq!((got, code(&body)), expected, "to {status}: {body}");
    };
    refused("ACCEPTED", kitchen, (409, "payment_required")).await;
    refused("READY", kitchen, (409, "illegal_transition")).await;
    refused("DELIVERED", kitchen, (409, "illegal_transition")).await;
    refused("COOKED", kitchen, (422, "validation_failed")).await;

    assert_eq!(app.webhook("evt", &order, 250.0).await.0, 200);
    assert_eq!(app.move_to(&order, "ACCEPTED", kitchen).await.0, 200, "the kitchen may confirm once");
    refused("ACCEPTED", kitchen, (409, "illegal_transition")).await;
    refused("PLACED", kitchen, (409, "illegal_transition")).await;
    refused("PICKED_UP", kitchen, (409, "illegal_transition")).await;
    refused("READY", &city.customers[0], (403, "forbidden")).await;
    refused("READY", rider, (403, "forbidden")).await;
    assert_eq!(app.move_to(&order, "ready", kitchen).await.0, 200);
    refused("READY", kitchen, (409, "illegal_transition")).await;

    let (_, offer) = app.offered(&city, &order).await;
    refused("PICKED_UP", rider, (403, "forbidden")).await;
    assert_eq!(app.accept(rider, &offer).await.0, 200);
    refused("DELIVERED", rider, (409, "illegal_transition")).await;
    assert_eq!(app.move_to(&order, "PICKED_UP", rider).await.0, 200);
    refused("CANCELLED", &city.customers[0], (409, "illegal_transition")).await;
    let (status, view) = app.move_to(&order, "DELIVERED", rider).await;
    assert_eq!((status, view["status"].as_str(), view["eta"].is_null()), (200, Some("DELIVERED"), true));
    refused("DELIVERED", rider, (409, "illegal_transition")).await;
    refused("CANCELLED", kitchen, (409, "illegal_transition")).await;

    let history = app.get(&format!("/api/orders/{order}/events"), &city.customers[0].token).await;
    let kinds: Vec<&str> =
        history["events"].as_array().unwrap().iter().map(|event| event["kind"].as_str().unwrap()).collect();
    let expected = [
        "PLACED",
        "PAID",
        "STATUS",
        "KITCHEN_CONFIRMED",
        "STATUS",
        "OFFERED",
        "RIDER_ASSIGNED",
        "STATUS",
        "STATUS",
    ];
    assert_eq!(kinds, expected);
}

#[sqlx::test]
async fn cancelling_depends_on_how_far_the_order_is(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let city = app.city(0, 1, 1).await;
    let customer = &city.customers[0];

    let unpaid = app.place(&city, 1_000.0).await;
    let (status, view) = app.move_to(&unpaid, "CANCELLED", customer).await;
    assert_eq!((status, view["payment_status"].as_str()), (200, Some("PENDING")));
    // The money comes anyway, and is owed back.
    let (status, receipt) = app.webhook("late", &unpaid, 250.0).await;
    assert_eq!((status, receipt["outcome"].as_str()), (200, Some("refund_due")));
    assert_eq!(receipt["order_status"], "CANCELLED");

    let paid = app.paid(&city, 1_000.0).await;
    let (status, view) = app.move_to(&paid, "CANCELLED", customer).await;
    assert_eq!((status, view["payment_status"].as_str()), (200, Some("REFUND_DUE")));

    let ready = app.ready(&city, 1_000.0).await;
    assert_eq!(app.move_to(&ready, "CANCELLED", customer).await.0, 403, "the food is made");
    assert_eq!(app.move_to(&ready, "CANCELLED", &city.kitchen).await.0, 200);
}

#[sqlx::test]
async fn people_see_only_their_own_orders(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let city = app.city(1, 2, 1).await;
    let order = app.place(&city, 1_000.0).await;
    let path = format!("/api/orders/{order}");
    let read = async |token: &str| app.call(Method::GET, &path, token, Value::Null).await.0;
    assert_eq!(read(&city.customers[0].token).await, 200);
    assert_eq!(read(&city.kitchen.token).await, 200);
    assert_eq!(read(&city.customers[1].token).await, 403);
    assert_eq!(read(&city.riders[0].token).await, 403);
    assert_eq!(read("").await, 401);
    assert_eq!(read("not.a.token").await, 401);
    let unknown = "/api/orders/0199f0c2-7a5e-7c11-9a51-3f1f0c0a7b52";
    assert_eq!(app.call(Method::GET, unknown, &city.kitchen.token, Value::Null).await.0, 404);
    let mine = app.get("/api/orders", &city.customers[1].token).await;
    assert_eq!(mine["orders"], json!([]));
}

#[sqlx::test]
async fn accounts_can_be_made_and_used(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let post = async |path: &str, body| app.call(Method::POST, path, "", body).await;
    let asha =
        json!({ "name": "Asha", "email": "Asha@Example.com", "password": "correct horse", "role": "rider" });
    let (status, session) = post("/api/auth/register", asha.clone()).await;
    assert_eq!((status, session["user"]["capacity"].as_i64()), (201, Some(2)));
    assert_eq!(post("/api/auth/register", asha).await.0, 409);
    let admin =
        json!({ "name": "Eve", "email": "eve@example.com", "password": "correct horse", "role": "admin" });
    assert_eq!(post("/api/auth/register", admin).await.0, 422, "nobody can make themselves an admin");

    let login = async |password: &str| {
        post("/api/auth/login", json!({ "email": "asha@example.com", "password": password })).await
    };
    assert_eq!(login("wrong").await.0, 401);
    let (status, session) = login("correct horse").await;
    assert_eq!(status, 200);
    let me = app.get("/api/auth/me", session["token"].as_str().unwrap()).await;
    assert_eq!((me["email"].as_str(), me["role"].as_str()), (Some("asha@example.com"), Some("rider")));
}

#[sqlx::test]
async fn every_error_has_the_same_shape(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let city = app.city(0, 1, 1).await;
    let token = &city.customers[0].token;
    for (method, path, body, expected) in [
        (Method::GET, "/nowhere", Value::Null, 404),
        (Method::DELETE, "/api/orders", Value::Null, 405),
        (Method::GET, "/api/orders/not-an-id", Value::Null, 404),
        (Method::POST, "/api/support/ask", json!([]), 400),
        (Method::POST, "/api/support/ask", json!({}), 422),
        (Method::GET, "/api/ops/delays", Value::Null, 403),
    ] {
        let (status, body) = app.call(method, path, token, body).await;
        assert_eq!(status, expected, "{path}");
        assert!(body["error"]["code"].is_string() && body["error"]["message"].is_string(), "{path}: {body}");
        assert!(body["request_id"].is_string(), "{path}: {body}");
    }
}

#[sqlx::test]
async fn a_flood_of_requests_is_slowed_down(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let wrong = json!({ "email": "nobody@example.com", "password": "guess" });
    let tries = (0..30).map(|_| app.call(Method::POST, "/api/auth/login", "", wrong.clone()));
    let answers = join_all(tries).await;
    let limited = answers.iter().filter(|(status, _)| *status == 429).count();
    assert!((5..=10).contains(&limited), "{limited} of 30 were refused, with a burst of 20");
}
