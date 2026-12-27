use axum::{Json, Router, extract::State, routing::post};
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tomato_live::config::Config;

use crate::app::{App, code, config};

/// Plays the model's provider: looks the order up, then answers with this. Returns its address.
async fn model(answer: Value) -> String {
    async fn reply(State(answer): State<Value>, Json(request): Json<Value>) -> Json<Value> {
        let messages = request["messages"].as_array().unwrap();
        let order_id =
            messages[1]["content"].as_str().unwrap().lines().next().unwrap().replace("Order id: ", "");
        let call = |name: &str, arguments: Value| json!({ "id": name, "function": { "name": name, "arguments": arguments.to_string() } });
        let calls = if messages.len() == 2 {
            let about = json!({ "order_id": order_id });
            vec![call("get_order_status", about.clone()), call("explain_delay", about)]
        } else {
            let mut answer = answer;
            answer["order_id"] = order_id.into();
            vec![call("submit_answer", answer)]
        };
        Json(json!({ "choices": [{ "message": { "tool_calls": calls } }] }))
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route("/chat/completions", post(reply)).with_state(answer);
    tokio::spawn(async { axum::serve(listener, app).await });
    url
}

async fn app_with(db: PgConnectOptions, answer: Value) -> App {
    let openrouter_url = model(answer).await;
    App::with(db, 1, Config { openrouter_key: Some("key".to_owned()), openrouter_url, ..config() }).await
}

#[sqlx::test]
async fn an_answer_that_matches_the_order_is_sent_with_the_facts(_: PgPoolOptions, db: PgConnectOptions) {
    let app = app_with(db, json!({ "status": "READY", "answer": "Your food is ready." })).await;
    let city = app.city(0, 2, 1).await;
    let customer = &city.customers[0];
    let ask = async |token: &str, body: Value| app.call(Method::POST, "/api/support/ask", token, body).await;

    let order = app.ready(&city, 1_000.0).await;
    let about = json!({ "question": "Why is it late?", "order_id": order });
    let (status, answer) = ask(&customer.token, about.clone()).await;
    assert_eq!((status, answer["status"].as_str()), (200, Some("READY")), "{answer}");
    assert_eq!(answer["answer"], "Your food is ready.");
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

#[sqlx::test]
async fn a_made_up_status_never_reaches_the_customer(_: PgPoolOptions, db: PgConnectOptions) {
    let app = app_with(db, json!({ "status": "DELIVERED", "answer": "It was delivered at 5 pm." })).await;
    let city = app.city(0, 1, 1).await;
    let order = app.ready(&city, 1_000.0).await;
    let about = json!({ "question": "Where is it?", "order_id": order });
    let (status, answer) = app.call(Method::POST, "/api/support/ask", &city.customers[0].token, about).await;
    assert_eq!((status, code(&answer)), (503, "support_unavailable"));
    assert!(!answer.to_string().contains("delivered"), "{answer}");
}

#[sqlx::test]
async fn without_a_model_support_says_so(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let city = app.city(0, 1, 1).await;
    let about = json!({ "question": "Where is my order?" });
    let (status, answer) = app.call(Method::POST, "/api/support/ask", &city.customers[0].token, about).await;
    assert_eq!((status, code(&answer)), (503, "support_unavailable"));
}
