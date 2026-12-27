use reqwest::Method;
use serde_json::{Value, json};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::app::{App, code};

/// Without a model, so these check what is true of every answer, whoever words it.
#[sqlx::test]
async fn answers_come_from_the_order_as_it_is(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let city = app.city(0, 2, 1).await;
    let customer = &city.customers[0];
    let ask = async |token: &str, body: Value| app.call(Method::POST, "/api/support/ask", token, body).await;

    let (status, answer) = ask(&customer.token, json!({ "question": "Where is my order?" })).await;
    assert_eq!((status, answer["order_id"].is_null()), (200, true), "there is none yet");

    let order = app.ready(&city, 1_000.0).await;
    let about = json!({ "question": "Why is it late?", "order_id": order });
    let (status, answer) = ask(&customer.token, about.clone()).await;
    assert_eq!((status, answer["status"].as_str()), (200, Some("READY")));
    assert_eq!(answer["delay"]["late"], false, "it isn't late, and saying so is the truth");
    let tools: Vec<&str> =
        answer["tool_calls"].as_array().unwrap().iter().map(|call| call["name"].as_str().unwrap()).collect();
    assert_eq!(tools, ["get_order_status", "explain_delay"]);

    // Long past its promise, with nobody to carry it.
    sqlx::query(
        "UPDATE orders SET accepted_at = now() - interval '70 minutes', ready_at = now() - interval '55 minutes',
                           promised_at = now() - interval '30 minutes'",
    )
    .execute(&app.servers[0].1.db)
    .await
    .unwrap();
    let (_, answer) = ask(&customer.token, about.clone()).await;
    assert_eq!(
        (answer["delay"]["late"].as_bool(), answer["delay"]["reason"].as_str()),
        (Some(true), Some("NO_RIDER_AVAILABLE"))
    );
    let delays = app.get("/api/ops/delays", &city.kitchen.token).await;
    assert_eq!(delays["by_reason"], json!({ "NO_RIDER_AVAILABLE": 1 }));
    assert_eq!(delays["orders"][0]["order_id"], order.as_str());

    let (status, answer) = ask(&city.customers[1].token, about).await;
    assert_eq!((status, code(&answer)), (403, "forbidden"));
}
