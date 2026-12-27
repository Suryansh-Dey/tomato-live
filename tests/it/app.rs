use std::time::{Duration, Instant};

use chrono::Utc;
use futures::StreamExt;
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::sync::mpsc;
use tomato_live::{config::Config, http, payments::signature, state::AppState};
use uuid::Uuid;

pub const SECRET: &str = "whsec_test";
pub const KITCHEN: (f64, f64) = (12.9716, 77.5946);

/// One or more servers sharing a database and Redis, as behind a load balancer.
pub struct App {
    pub servers: Vec<(String, AppState)>,
    client: reqwest::Client,
}

pub fn config() -> Config {
    let env = |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_owned());
    Config {
        port: 0,
        database_url: String::new(),
        redis_url: env("REDIS_URL", "redis://localhost:56379"),
        redis_prefix: format!("test:{}:", Uuid::now_v7()),
        jwt_secret: "a-secret-only-the-tests-know-0123456789".to_owned(),
        webhook_secret: SECRET.to_owned(),
        webhook_tolerance: Duration::from_secs(300),
        eval_hooks: true,
        admin: None,
        offer_ttl: Duration::from_secs(30),
        rider_timeout: Duration::from_secs(60),
        dispatch_workers: 4,
        radius_m: 6_000.0,
        max_radius_m: 12_000.0,
        openrouter_key: None,
        openrouter_url: String::new(),
        support_model: String::new(),
        support_timeout: Duration::from_secs(1),
        origin_secret: None,
    }
}

impl App {
    pub async fn start(db: PgConnectOptions) -> Self {
        Self::with(db, 1, config()).await
    }

    pub async fn with(db: PgConnectOptions, servers: usize, config: Config) -> Self {
        let mut started = vec![];
        for _ in 0..servers {
            // Not from the pool sqlx hands each test: those share 20 connections between them all.
            let pool = PgPoolOptions::new().max_connections(10).connect_with(db.clone()).await.unwrap();
            let state = AppState::with_db(config.clone(), pool).await.unwrap();
            state.start_workers();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(http::serve(state.clone(), listener));
            started.push((url, state));
        }
        Self { servers: started, client: reqwest::Client::new() }
    }

    fn url(&self, server: usize, path: &str) -> String {
        format!("{}{path}", self.servers[server % self.servers.len()].0)
    }

    pub async fn call(&self, method: Method, path: &str, token: &str, body: Value) -> (u16, Value) {
        self.call_on(0, method, path, token, body).await
    }

    pub async fn call_on(
        &self,
        server: usize,
        method: Method,
        path: &str,
        token: &str,
        body: Value,
    ) -> (u16, Value) {
        let mut request = self.client.request(method, self.url(server, path));
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        if !body.is_null() {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.json().await.unwrap_or(Value::Null))
    }

    pub async fn get(&self, path: &str, token: &str) -> Value {
        let (status, body) = self.call(Method::GET, path, token, Value::Null).await;
        assert_eq!(status, 200, "GET {path}: {body}");
        body
    }

    pub async fn city(&self, riders: usize, customers: usize, capacity: usize) -> City {
        let request = json!({
            "riders": riders, "restaurants": 1, "customers": customers, "rider_capacity": capacity,
            "near": { "lat": KITCHEN.0, "lng": KITCHEN.1 },
        });
        let (status, body) = self.call(Method::POST, "/api/eval/actors", "", request).await;
        assert_eq!(status, 200, "{body}");
        let actors = |kind: &str| {
            let actor = |actor: &Value| Actor { id: text(&actor["id"]), token: text(&actor["token"]) };
            body[kind].as_array().unwrap().iter().map(actor).collect::<Vec<_>>()
        };
        let kitchen = actors("restaurants").remove(0);
        City { riders: actors("riders"), kitchen, customers: actors("customers") }
    }

    /// Puts a rider this many metres north of the kitchen.
    pub async fn ping(&self, rider: &Actor, north_m: f64) {
        let at = json!({ "lat": KITCHEN.0 + north_m / 111_195.0, "lng": KITCHEN.1 });
        let path = format!("/api/riders/{}/location", rider.id);
        let (status, body) = self.call(Method::POST, &path, &rider.token, at).await;
        assert_eq!(status, 200, "{body}");
    }

    pub async fn place_with(
        &self,
        server: usize,
        customer: &Actor,
        key: Option<&str>,
        body: Value,
    ) -> (u16, Value) {
        let mut request =
            self.client.post(self.url(server, "/api/orders")).bearer_auth(&customer.token).json(&body);
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.json().await.unwrap())
    }

    /// A new order for 250 rupees, delivered this far north of the kitchen.
    pub async fn place(&self, city: &City, north_m: f64) -> String {
        let body = order_body(city, north_m);
        let key = Uuid::now_v7().to_string();
        let (status, order) = self.place_with(0, &city.customers[0], Some(&key), body).await;
        assert_eq!(status, 201, "{order}");
        text(&order["id"])
    }

    pub async fn webhook(&self, event_id: &str, order: &str, amount: f64) -> (u16, Value) {
        let body = payment(event_id, order, amount);
        let signature = signature::sign(SECRET, body.as_bytes(), Utc::now());
        self.webhook_raw(0, body, Some(&signature)).await
    }

    pub async fn webhook_raw(&self, server: usize, body: String, signature: Option<&str>) -> (u16, Value) {
        let mut request = self.client.post(self.url(server, "/api/payments/webhook")).body(body);
        if let Some(signature) = signature {
            request = request.header("X-Signature", signature);
        }
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.json().await.unwrap())
    }

    pub async fn move_to(&self, order: &str, status: &str, by: &Actor) -> (u16, Value) {
        let path = format!("/api/orders/{order}/status");
        self.call(Method::POST, &path, &by.token, json!({ "status": status })).await
    }

    pub async fn paid(&self, city: &City, north_m: f64) -> String {
        let order = self.place(city, north_m).await;
        let (status, body) = self.webhook(&Uuid::now_v7().to_string(), &order, 250.0).await;
        assert_eq!(status, 200, "{body}");
        order
    }

    /// An order with its food ready, so the dispatcher is looking for a rider.
    pub async fn ready(&self, city: &City, north_m: f64) -> String {
        let order = self.paid(city, north_m).await;
        let (status, body) = self.move_to(&order, "READY", &city.kitchen).await;
        assert_eq!(status, 200, "{body}");
        order
    }

    /// A rider's open offers, as (offer, order).
    pub async fn offers(&self, rider: &Actor) -> Vec<(String, String)> {
        let body = self.get(&format!("/api/riders/{}/offers", rider.id), &rider.token).await;
        let offers = body["offers"].as_array().unwrap().iter();
        offers.map(|offer| (text(&offer["offer_id"]), text(&offer["order_id"]))).collect()
    }

    /// Waits until the order is offered to someone. Returns who, and the offer.
    pub async fn offered<'a>(&self, city: &'a City, order: &str) -> (&'a Actor, String) {
        let found = eventually(Duration::from_secs(5), async || {
            for rider in &city.riders {
                let offers = self.offers(rider).await;
                if let Some((offer, _)) = offers.into_iter().find(|(_, offered)| offered == order) {
                    return Some((rider, offer));
                }
            }
            None
        });
        found.await.expect("nobody was offered the order")
    }

    pub async fn accept_on(&self, server: usize, rider: &Actor, offer: &str) -> (u16, Value) {
        let path = format!("/api/riders/{}/offers/{offer}/accept", rider.id);
        self.call_on(server, Method::POST, &path, &rider.token, json!({})).await
    }

    pub async fn accept(&self, rider: &Actor, offer: &str) -> (u16, Value) {
        self.accept_on(0, rider, offer).await
    }

    /// Opens the live stream, and returns its events as they come. The channel closes with it.
    pub async fn track(&self, order: &str, by: &Actor) -> mpsc::UnboundedReceiver<Value> {
        let request = self.client.get(self.url(0, &format!("/api/orders/{order}/track")));
        let response = request.bearer_auth(&by.token).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert!(response.headers()["content-type"].to_str().unwrap().starts_with("text/event-stream"));
        let (events, received) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (mut stream, mut buffer) = (response.bytes_stream(), String::new());
            while let Some(Ok(chunk)) = stream.next().await {
                buffer.push_str(std::str::from_utf8(&chunk).unwrap());
                while let Some((line, rest)) = buffer.split_once('\n') {
                    if let Some(data) = line.strip_prefix("data:") {
                        let _ = events.send(serde_json::from_str(data).unwrap());
                    }
                    buffer = rest.to_owned();
                }
            }
        });
        received
    }

    /// The service's own check that nothing impossible ever happened.
    pub async fn assert_audit(&self) {
        let audit = self.get("/api/ops/audit", "").await;
        assert_eq!(audit["ok"], true, "{audit}");
    }
}

#[derive(Clone, Debug)]
pub struct Actor {
    pub id: String,
    pub token: String,
}

pub struct City {
    pub riders: Vec<Actor>,
    pub kitchen: Actor,
    pub customers: Vec<Actor>,
}

pub fn order_body(city: &City, north_m: f64) -> Value {
    json!({
        "restaurant_id": city.kitchen.id,
        "items": [{ "name": "Pizza", "quantity": 2, "price": 125 }],
        "drop": { "lat": KITCHEN.0 + north_m / 111_195.0, "lng": KITCHEN.1 },
    })
}

pub fn payment(event_id: &str, order: &str, amount: f64) -> String {
    json!({ "id": event_id, "type": "payment.succeeded", "data": { "order_id": order, "amount": amount } })
        .to_string()
}

pub fn text(value: &Value) -> String {
    value.as_str().unwrap_or_else(|| panic!("not text: {value}")).to_owned()
}

pub fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

/// Tries until there is an answer or the time is up.
pub async fn eventually<T>(limit: Duration, mut attempt: impl AsyncFnMut() -> Option<T>) -> Option<T> {
    let started = Instant::now();
    loop {
        if let Some(found) = attempt().await {
            return Some(found);
        }
        if started.elapsed() > limit {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A way to Redis that can be cut and mended.
pub struct Wire {
    pub url: String,
    redis: String,
    at: std::net::SocketAddr,
    carrying: Option<tokio::task::JoinHandle<()>>,
}

impl Wire {
    pub async fn new(redis_url: &str) -> Self {
        let redis = redis_url.trim_start_matches("redis://").trim_end_matches('/').to_owned();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let mut wire = Self { url: format!("redis://{at}"), redis, at, carrying: None };
        wire.carry(listener);
        wire
    }

    fn carry(&mut self, listener: tokio::net::TcpListener) {
        let redis = self.redis.clone();
        self.carrying = Some(tokio::spawn(async move {
            // Dropped with this task, which closes every connection.
            let mut open = tokio::task::JoinSet::new();
            while let Ok((mut near, _)) = listener.accept().await {
                let mut far = tokio::net::TcpStream::connect(&redis).await.unwrap();
                open.spawn(async move { tokio::io::copy_bidirectional(&mut near, &mut far).await });
            }
        }));
    }

    pub async fn cut(&mut self) {
        let carrying = self.carrying.take().unwrap();
        carrying.abort();
        let _ = carrying.await;
    }

    pub async fn mend(&mut self) {
        self.carry(tokio::net::TcpListener::bind(self.at).await.unwrap());
    }
}
