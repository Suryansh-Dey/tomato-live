use chrono::{TimeDelta, Utc};
use futures::future::join_all;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tomato_live::payments::signature::sign;

use crate::app::{App, SECRET, code, config, payment};

#[sqlx::test]
async fn an_event_delivered_many_times_counts_once(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::with(db, 2, config()).await;
    let city = app.city(0, 1, 1).await;
    let order = app.place(&city, 1_000.0).await;
    let body = payment("evt_1", &order, 250.0);
    let signature = sign(SECRET, body.as_bytes(), Utc::now());
    let answers = join_all((0..20).map(|i| app.webhook_raw(i, body.clone(), Some(&signature)))).await;

    assert!(answers.iter().all(|(status, _)| *status == 200));
    assert_eq!(answers.iter().filter(|(_, receipt)| receipt["duplicate"] == false).count(), 1);
    let view = app.get(&format!("/api/orders/{order}"), &city.customers[0].token).await;
    // Placed is version 1. Accepted once is version 2.
    assert_eq!((view["status"].as_str(), view["version"].as_i64()), (Some("ACCEPTED"), Some(2)));
    let (status, receipt) = app.webhook("evt_2", &order, 250.0).await;
    assert_eq!((status, receipt["outcome"].as_str()), (200, Some("already_paid")));
    app.assert_audit().await;
}

#[sqlx::test]
async fn forged_altered_and_replayed_events_change_nothing(_: PgPoolOptions, db: PgConnectOptions) {
    let app = App::start(db).await;
    let city = app.city(0, 1, 1).await;
    let order = app.place(&city, 1_000.0).await;
    let body = payment("evt_1", &order, 250.0);
    let now = Utc::now();
    let genuine = sign(SECRET, body.as_bytes(), now);
    let old = sign(SECRET, body.as_bytes(), now - TimeDelta::minutes(6));

    for signature in [
        None,
        Some("nonsense".to_owned()),
        Some(sign("a guess", body.as_bytes(), now)),
        Some(old.clone()),
        Some(old.replace(
            &format!("t={}", (now - TimeDelta::minutes(6)).timestamp()),
            &format!("t={}", now.timestamp()),
        )),
        Some(sign(SECRET, payment("evt_1", &order, 1.0).as_bytes(), now)),
    ] {
        let (status, answer) = app.webhook_raw(0, body.clone(), signature.as_deref()).await;
        assert_eq!((status, code(&answer)), (401, "unauthorized"), "{signature:?}");
    }
    let altered = body.replace("250", "251");
    assert_eq!(app.webhook_raw(0, altered, Some(&genuine)).await.0, 401);

    let (status, answer) = app.webhook("evt_2", &order, 1.0).await;
    assert_eq!((status, code(&answer)), (422, "amount_mismatch"));
    assert_eq!(app.webhook("evt_3", "0199f0c2-7a5e-7c11-9a51-3f1f0c0a7b52", 250.0).await.0, 404);

    let view = app.get(&format!("/api/orders/{order}"), &city.customers[0].token).await;
    assert_eq!((view["status"].as_str(), view["payment_status"].as_str()), (Some("PLACED"), Some("PENDING")));
    assert_eq!(app.webhook_raw(0, body, Some(&genuine)).await.0, 200, "the genuine one still works");
}
