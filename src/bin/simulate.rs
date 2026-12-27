//! A dinner rush against a running server: riders who move, ping, dawdle and sometimes ignore an
//! offer, and customers who watch. It believes nothing the server says about itself: it keeps its
//! own record of who was told yes, and compares.
//!
//! `cargo run --release --bin simulate -- http://localhost:8080 --riders 100 --orders 200 --secs 60`

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use chrono::Utc;
use futures::{StreamExt, future::join_all};
use rand::random_range;
use reqwest::Method;
use serde_json::{Value, json};
use tomato_live::{
    geo::{DEFAULT_CENTER, Point},
    payments::signature,
};

/// Riders go this many times faster than real ones, so a rush fits in a minute.
const HURRY: f64 = 60.0;
const RIDER_MPS: f64 = 6.0;
const PING_EVERY: Duration = Duration::from_secs(5);
const POLL_EVERY: Duration = Duration::from_millis(500);

struct Options {
    url: String,
    riders: usize,
    orders: usize,
    /// How long the orders take to come in.
    secs: u64,
    /// How many customers watch their order live.
    watchers: usize,
    secret: String,
}

impl Options {
    fn from_args() -> anyhow::Result<Self> {
        let mut options = Self {
            url: "http://localhost:8080".to_owned(),
            riders: 100,
            orders: 200,
            secs: 60,
            watchers: 50,
            secret: std::env::var("WEBHOOK_SECRET").unwrap_or_else(|_| "whsec_aiopen_r2_test".to_owned()),
        };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
            match arg.as_str() {
                "--riders" => options.riders = value()?.parse()?,
                "--orders" => options.orders = value()?.parse()?,
                "--secs" => options.secs = value()?.parse()?,
                "--watchers" => options.watchers = value()?.parse()?,
                url if url.starts_with("http") => options.url = url.trim_end_matches('/').to_owned(),
                _ => bail!("Unknown argument {arg}"),
            }
        }
        Ok(options)
    }
}

struct Actor {
    id: String,
    token: String,
}

/// What the simulator itself saw.
#[derive(Default)]
struct Book {
    /// Who was told yes for each order. Two entries for one order is a double assignment.
    winners: Mutex<HashMap<String, Vec<String>>>,
    ready: Mutex<HashMap<String, Instant>>,
    offered_after: Mutex<Vec<Duration>>,
    assigned_after: Mutex<Vec<Duration>>,
    /// From a rider's ping being sent to a customer seeing it.
    seen_after: Mutex<Vec<Duration>>,
    pings_sent: Mutex<HashMap<String, Instant>>,
    request_times: Mutex<Vec<Duration>>,
    unexpected: Mutex<Vec<String>>,
    over_capacity: AtomicUsize,
    delivered: AtomicUsize,
    refused_twins: AtomicUsize,
    moved_on: AtomicUsize,
    batched: AtomicUsize,
    events: AtomicUsize,
    finished: AtomicBool,
}

struct Sim {
    options: Options,
    http: reqwest::Client,
    book: Book,
}

impl Sim {
    async fn call(&self, method: Method, path: &str, token: &str, body: Value) -> (u16, Value) {
        let mut request = self.http.request(method, format!("{}{path}", self.options.url));
        if path == "/api/orders" {
            request = request.header("Idempotency-Key", uuid::Uuid::now_v7().to_string());
        }
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        if !body.is_null() {
            request = request.json(&body);
        }
        self.send(request).await
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> (u16, Value) {
        let started = Instant::now();
        let answer = match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                (status, response.json().await.unwrap_or(Value::Null))
            }
            Err(error) => (0, json!({ "error": error.to_string() })),
        };
        self.book.request_times.lock().unwrap().push(started.elapsed());
        answer
    }

    /// Records an answer that should have been a success.
    fn expect(&self, what: &str, (status, body): (u16, Value)) -> Option<Value> {
        if (200..300).contains(&status) {
            return Some(body);
        }
        self.book.unexpected.lock().unwrap().push(format!("{what}: {status} {body}"));
        None
    }

    /// Places, pays for and cooks an order.
    async fn order(&self, kitchen: &Actor, customer: &Actor) -> Option<String> {
        let drop = DEFAULT_CENTER.offset(random_range(-3_500.0..3_500.0), random_range(-3_500.0..3_500.0));
        let body = json!({
            "restaurant_id": kitchen.id,
            "items": [{ "name": "Thali", "quantity": random_range(1..4), "price": 180 }],
            "drop": drop,
        });
        let order =
            self.expect("place", self.call(Method::POST, "/api/orders", &customer.token, body).await)?;
        let id = order["id"].as_str()?.to_owned();

        let event = json!({ "id": format!("evt_{id}"), "type": "payment.succeeded",
                            "data": { "order_id": id, "amount": order["total"] } })
        .to_string();
        let signed = signature::sign(&self.options.secret, event.as_bytes(), Utc::now());
        let webhook = format!("{}/api/payments/webhook", self.options.url);
        self.expect(
            "pay",
            self.send(self.http.post(webhook).header("X-Signature", signed).body(event)).await,
        )?;

        tokio::time::sleep(Duration::from_millis(random_range(100..1_500))).await;
        self.book.ready.lock().unwrap().insert(id.clone(), Instant::now());
        let path = format!("/api/orders/{id}/status");
        let ready = json!({ "status": "READY" });
        self.expect("ready", self.call(Method::POST, &path, &kitchen.token, ready).await)?;
        Some(id)
    }

    /// A rider's shift: ping, answer offers, ride, hand over.
    async fn ride(&self, rider: &Actor, capacity: usize) {
        let mut at = DEFAULT_CENTER.offset(random_range(-2_500.0..2_500.0), random_range(-2_500.0..2_500.0));
        let mut carrying: Vec<Job> = vec![];
        let mut pinged = Instant::now() - random_range(Duration::ZERO..PING_EVERY);
        let mut last = Instant::now();
        while !self.book.finished.load(Relaxed) {
            if pinged.elapsed() >= PING_EVERY || !carrying.is_empty() {
                self.book.pings_sent.lock().unwrap().insert(rider.id.clone(), Instant::now());
                let path = format!("/api/riders/{}/location", rider.id);
                self.expect("ping", self.call(Method::POST, &path, &rider.token, json!(at)).await);
                pinged = Instant::now();
            }
            self.answer_offers(rider, &mut carrying).await;
            if carrying.len() > capacity {
                self.book.over_capacity.fetch_add(1, Relaxed);
            }

            let reach = last.elapsed().as_secs_f64() * RIDER_MPS * HURRY;
            last = Instant::now();
            if let Some(i) = nearest(at, &carrying) {
                let goal = carrying[i].goal();
                let distance = at.distance_m(goal);
                if distance <= reach {
                    at = goal;
                    self.arrive(rider, &mut carrying, i).await;
                } else {
                    let part = reach / distance;
                    at.lat += (goal.lat - at.lat) * part;
                    at.lng += (goal.lng - at.lng) * part;
                }
            }
            tokio::time::sleep(POLL_EVERY).await;
        }
    }

    async fn answer_offers(&self, rider: &Actor, carrying: &mut Vec<Job>) {
        let path = format!("/api/riders/{}/offers", rider.id);
        let Some(body) =
            self.expect("offers", self.call(Method::GET, &path, &rider.token, Value::Null).await)
        else {
            return;
        };
        for offer in body["offers"].as_array().into_iter().flatten() {
            let (Some(offer_id), Some(order_id)) = (offer["offer_id"].as_str(), offer["order_id"].as_str())
            else {
                continue;
            };
            let waited = self.book.ready.lock().unwrap().get(order_id).map(Instant::elapsed);
            self.book.offered_after.lock().unwrap().extend(waited);
            // One in ten riders says no.
            if random_range(0..10) == 0 {
                let path = format!("/api/riders/{}/offers/{offer_id}/decline", rider.id);
                self.expect("decline", self.call(Method::POST, &path, &rider.token, json!({})).await);
                self.book.moved_on.fetch_add(1, Relaxed);
                continue;
            }
            // An impatient thumb: three taps at once. One may count.
            let path = format!("/api/riders/{}/offers/{offer_id}/accept", rider.id);
            let taps = (0..3).map(|_| self.call(Method::POST, &path, &rider.token, json!({})));
            for (status, body) in join_all(taps).await {
                match status {
                    200 => {
                        let mut winners = self.book.winners.lock().unwrap();
                        winners.entry(order_id.to_owned()).or_default().push(rider.id.clone());
                        self.book.assigned_after.lock().unwrap().extend(waited);
                        let batched =
                            body["order"]["batched_with"].as_array().is_some_and(|with| !with.is_empty());
                        self.book.batched.fetch_add(usize::from(batched), Relaxed);
                        carrying.extend(Job::read(order_id, &body["order"]));
                    }
                    409 => drop(self.book.refused_twins.fetch_add(1, Relaxed)),
                    _ => drop(self.expect("accept", (status, body))),
                }
            }
        }
    }

    async fn arrive(&self, rider: &Actor, carrying: &mut Vec<Job>, i: usize) {
        let to = if carrying[i].picked_up { "DELIVERED" } else { "PICKED_UP" };
        let path = format!("/api/orders/{}/status", carrying[i].order_id);
        let done = self.call(Method::POST, &path, &rider.token, json!({ "status": to })).await;
        self.expect(to, done);
        if carrying[i].picked_up {
            carrying.remove(i);
            self.book.delivered.fetch_add(1, Relaxed);
        } else {
            carrying[i].picked_up = true;
        }
    }

    /// Watches an order until its stream says it is over.
    async fn watch(&self, order_id: &str, customer: &Actor) -> anyhow::Result<()> {
        let url = format!("{}/api/orders/{order_id}/track", self.options.url);
        let response = self.http.get(url).bearer_auth(&customer.token).send().await?.error_for_status()?;
        let (mut stream, mut buffer) = (response.bytes_stream(), String::new());
        while let Some(chunk) = stream.next().await {
            buffer.push_str(&String::from_utf8_lossy(&chunk?));
            while let Some((line, rest)) = buffer.split_once('\n') {
                let event = line.strip_prefix("data:").map(serde_json::from_str::<Value>).transpose()?;
                buffer = rest.to_owned();
                let Some(event) = event else { continue };
                self.book.events.fetch_add(1, Relaxed);
                if event["type"] == "location"
                    && let Some(rider) = event["rider"]["id"].as_str()
                {
                    let sent = self.book.pings_sent.lock().unwrap().get(rider).map(Instant::elapsed);
                    self.book.seen_after.lock().unwrap().extend(sent);
                }
                if event["final"] == true {
                    return Ok(());
                }
            }
        }
        bail!("the stream of {order_id} ended before its order did")
    }
}

/// An order a simulated rider has taken.
struct Job {
    order_id: String,
    pickup: Point,
    drop: Point,
    picked_up: bool,
}

impl Job {
    fn read(order_id: &str, order: &Value) -> Option<Self> {
        let point = |value: &Value| Point::new(value["lat"].as_f64()?, value["lng"].as_f64()?);
        Some(Self {
            order_id: order_id.to_owned(),
            pickup: point(&order["pickup"])?,
            drop: point(&order["drop"])?,
            picked_up: false,
        })
    }

    fn goal(&self) -> Point {
        if self.picked_up { self.drop } else { self.pickup }
    }
}

fn nearest(at: Point, jobs: &[Job]) -> Option<usize> {
    let distance = |job: &Job| at.distance_m(job.goal());
    (0..jobs.len()).min_by(|&a, &b| distance(&jobs[a]).total_cmp(&distance(&jobs[b])))
}

fn actors(body: &Value, kind: &str) -> Vec<Actor> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let list = body[kind].as_array().into_iter().flatten();
    list.map(|actor| Actor { id: text(&actor["id"]), token: text(&actor["token"]) }).collect()
}

fn percentiles(times: &Mutex<Vec<Duration>>) -> String {
    let mut times = times.lock().unwrap().clone();
    if times.is_empty() {
        return "none".to_owned();
    }
    times.sort();
    let at = |part: f64| times[((times.len() - 1) as f64 * part) as usize].as_millis();
    format!("p50 {} ms, p95 {} ms, p99 {} ms ({} samples)", at(0.5), at(0.95), at(0.99), times.len())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let options = Options::from_args()?;
    let (riders, orders) = (options.riders, options.orders);
    const CAPACITY: usize = 2;
    let http = reqwest::Client::builder().timeout(Duration::from_secs(600)).build()?;
    let sim = Arc::new(Sim { options, http, book: Book::default() });

    let request = json!({ "riders": riders, "restaurants": 8, "customers": 40,
                          "near": DEFAULT_CENTER, "rider_capacity": CAPACITY });
    let (status, city) = sim.call(Method::POST, "/api/eval/actors", "", request).await;
    if status != 200 {
        bail!("couldn't create actors: {status} {city}");
    }
    let riders = Arc::new(actors(&city, "riders"));
    let (kitchens, customers) =
        (Arc::new(actors(&city, "restaurants")), Arc::new(actors(&city, "customers")));
    println!("{} riders on the road, {orders} orders over {} s", riders.len(), sim.options.secs);

    let shifts: Vec<_> = (0..riders.len())
        .map(|i| {
            let (sim, riders) = (sim.clone(), riders.clone());
            tokio::spawn(async move { sim.ride(&riders[i], CAPACITY).await })
        })
        .collect();
    let started = Instant::now();
    let placed: Vec<_> = (0..orders)
        .map(|i| {
            let (sim, kitchens, customers) = (sim.clone(), kitchens.clone(), customers.clone());
            tokio::spawn(async move {
                let come_in = Duration::from_secs(sim.options.secs).mul_f64(i as f64 / orders as f64);
                tokio::time::sleep(come_in).await;
                let customer = &customers[i % customers.len()];
                let id = sim.order(&kitchens[i % kitchens.len()], customer).await?;
                if i < sim.options.watchers
                    && let Err(error) = sim.watch(&id, customer).await
                {
                    sim.book.unexpected.lock().unwrap().push(format!("watch: {error:#}"));
                }
                Some(id)
            })
        })
        .collect();

    let give_up = Duration::from_secs(sim.options.secs + 120);
    while sim.book.delivered.load(Relaxed) < orders && started.elapsed() < give_up {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let (won, delivered) = (sim.book.winners.lock().unwrap().len(), sim.book.delivered.load(Relaxed));
        println!("{:>4} s  assigned {won:>4}  delivered {delivered:>4}", started.elapsed().as_secs());
    }
    let took = started.elapsed();
    sim.book.finished.store(true, Relaxed);
    join_all(shifts).await;
    if sim.book.delivered.load(Relaxed) == orders {
        join_all(placed).await;
    }

    let book = &sim.book;
    let winners = book.winners.lock().unwrap().clone();
    let doubled = winners.values().filter(|riders| riders.len() > 1).count();
    let (over, delivered) = (book.over_capacity.load(Relaxed), book.delivered.load(Relaxed));
    let unexpected = book.unexpected.lock().unwrap().clone();
    let (_, audit) = sim.call(Method::GET, "/api/ops/audit", "", Value::Null).await;

    println!("\nDelivered            {delivered} of {orders} in {} s", took.as_secs());
    println!("Double assignments   {doubled}");
    println!("Riders over capacity {over}");
    println!("Second taps refused  {}", book.refused_twins.load(Relaxed));
    println!("Declined, moved on   {}", book.moved_on.load(Relaxed));
    println!("Batched              {}", book.batched.load(Relaxed));
    println!("Ready to offer seen  {}", percentiles(&book.offered_after));
    println!("Ready to assigned    {}", percentiles(&book.assigned_after));
    println!("Ping to customer     {}", percentiles(&book.seen_after));
    println!("Requests             {}", percentiles(&book.request_times));
    println!("Live events          {}", book.events.load(Relaxed));
    println!("Unexpected answers   {}", unexpected.len());
    for problem in unexpected.iter().take(5) {
        println!("  {problem}");
    }
    println!("Server's own audit   {}", if audit["ok"] == true { "clean" } else { "VIOLATIONS" });

    if delivered < orders || doubled + over + unexpected.len() > 0 || audit["ok"] != true {
        bail!("the rush did not go as it should: {audit}");
    }
    println!("\nEverything as it should be.");
    Ok(())
}
