# Tomato Live

Order dispatch and live tracking for food delivery, in Rust. A paid order goes to the kitchen, the
nearest rider with room is asked the moment the food is ready, and the customer watches them come.

**An order can't have two riders, because the database has nowhere to store the second one.**
[Try to break that yourself](https://d1gemkgmq9gehc.cloudfront.net).

**Live:** [control room](https://d1gemkgmq9gehc.cloudfront.net) ·
[API docs](https://d1gemkgmq9gehc.cloudfront.net/docs/) ·
[audit](https://d1gemkgmq9gehc.cloudfront.net/api/ops/audit). The test hooks are on.

## Try it

The [live control room](https://d1gemkgmq9gehc.cloudfront.net) has a city to watch, the reasoning
behind each choice of rider, and a lab with seven attacks to run against it. To run it yourself:

```sh
export OPENROUTER_API_KEY=...       # for the support answers, everything else runs without it
docker compose up --build          # then open http://localhost:8080
```

The whole journey with `curl` and `jq`:

```sh
API=http://localhost:8080 SECRET=whsec_aiopen_r2_test
post() { curl -s -X POST "$API$1" -H "Authorization: Bearer $2" -H 'Content-Type: application/json' -d "$3" "${@:4}"; }

CITY=$(post /api/eval/actors '' '{"riders": 3, "restaurants": 1, "customers": 1, "near": {"lat": 12.9716, "lng": 77.5946}, "rider_capacity": 2}')
KITCHEN=$(jq -r '.restaurants[0].token' <<< "$CITY") CUSTOMER=$(jq -r '.customers[0].token' <<< "$CITY")

ORDER=$(post /api/orders "$CUSTOMER" "$(jq '{restaurant_id: .restaurants[0].id, items: [{name: "Dosa", quantity: 2, price: 90}]}' <<< "$CITY")" \
  -H "Idempotency-Key: $RANDOM$RANDOM" | jq -r .id)

# The payment provider's signed webhook is what accepts the order.
EVENT="{\"id\":\"evt_$RANDOM\",\"type\":\"payment.succeeded\",\"data\":{\"order_id\":\"$ORDER\",\"amount\":180}}" T=$(date +%s)
SIGNATURE=$(printf '%s.%s' "$T" "$EVENT" | openssl dgst -sha256 -hmac "$SECRET" | awk '{print $NF}')
post /api/payments/webhook '' "$EVENT" -H "X-Signature: t=$T,v1=$SIGNATURE"

post "/api/orders/$ORDER/status" "$KITCHEN" '{"status": "READY"}' | jq '{status, eta}'
post /api/support/ask "$CUSTOMER" "{\"question\": \"Where is my order?\", \"order_id\": \"$ORDER\"}" | jq '{answer, status}'
curl -N "$API/api/orders/$ORDER/track?token=$CUSTOMER"     # Live. Ctrl-C to stop.
```

## How it fits together

```mermaid
flowchart LR
  C[Customer] & K[Restaurant] & R[Rider] -->|HTTP| API
  P[Payment provider] -->|signed webhook| API
  subgraph app [One Rust binary, as many copies as needed]
    API[Order API]
    LOC[Location ingestion]
    W[Dispatch workers]
    H[Realtime gateway, SSE]
  end
  R -->|ping every 5 s| LOC
  API -->|order, history and queue row in one transaction| PG[(Postgres)]
  W -->|SKIP LOCKED| PG
  LOC -->|one script| RD[(Redis GEO and pub/sub)]
  W -->|who is near?| RD
  RD --> H -->|status, position, ETA| C
```

Postgres holds everything that must be true: orders, offers, who carries what, and the dispatch
queue. Redis holds what is only true for a moment: positions, announcements and rate limits. Losing
Redis loses no order.

| Module | Does |
| --- | --- |
| [`orders`](src/orders) | Idempotent creation and the state machine. One function writes `orders.status` |
| [`payments`](src/payments) | The webhook: signature, replay window, exactly-once effect |
| [`dispatch`](src/dispatch) | Queue and workers, offers, ranking with batching, surge by zone |
| [`riders`](src/riders) | Positions in Redis, and taking silent riders off shift |
| [`tracking`](src/tracking) | The SSE stream, its pub/sub hub, and the ETA |
| [`support`](src/support) | Answers from tool calls, checked before they are sent, and delay reasons |
| [`ops`](src/ops.rs) | What is late and why, surge, and the audit |

[ARCHITECTURE.md](ARCHITECTURE.md) has every part in detail.

## The hard questions

### What stops two riders getting one order?

Four things. The first two are in the schema, so they hold even where the code is wrong:

1. **The schema.** A rider has exactly `capacity` rows in `rider_slots`, and an offer or an
   assignment occupies one. `UNIQUE (order_id)` means an order sits in one slot at most, and there is
   no row to put a third order in for a rider who can carry two.
2. **One live offer.** A partial unique index allows one `PENDING` or `ACCEPTED` offer per order.
3. **One lock.** Accepting, expiring and cancelling all lock the order's row first, so they take
   turns, and whoever comes second sees what the first one did. Taking locks in the same sequence
   everywhere (order, offer, slot) also means they can't deadlock.
4. **`SKIP LOCKED`.** Workers never pick the same queue row, or the same free slot.

[`GET /api/ops/audit`](src/ops.rs) reads the whole history and counts what must never have happened.
It also replays every rider's load over time, not just as it is now.

### What if a rider accepts after the 30 seconds?

They get `409 offer_expired`, and nothing changes. The deadline is checked inside the `UPDATE` that
accepts, by the database's clock, so it doesn't matter which server they reach, or whether a worker
has got round to expiring the offer. The offer then goes to someone who hasn't let it go by.

### What if a worker dies halfway?

Its transaction rolls back and the row is free for the next worker at once. A queue row says only
"look at this order at this time", and looking always means reading what is true now and doing the
next thing. So doing it twice is harmless, and forgetting an order is impossible: the row is written
in the transaction that makes the order `READY`.

### What if Redis goes down?

Placing, paying for and cooking an order carry on, because none of them needs it. Pings get a `503`, and
dispatch waits, as nobody knows where the riders are. An accept or a pickup is saved, but answered with a
`503`, because the answer includes the rider's position. The queue is in Postgres, so when Redis is back
the waiting orders go out, longest wait first. [A test](tests/it/dispatch.rs) cuts it off halfway
through an order.

### How do location writes scale?

A ping never touches Postgres. It is one Redis script: a GEO set for "who is near", a sorted set for
"who has gone quiet", and a publish on that rider's channel. A city with 50,000 orders a day has
around 5,000 riders on shift at its peak, which is 1,000 pings a second, well within one Redis. Past
that, the keys split by city zone, as a dispatch only ever asks about one neighbourhood.

A server subscribes only to the riders its own customers are watching. So adding servers adds
capacity, and doesn't make every server hear everything.

### Who gets the order?

Whoever adds the fewest metres to the fleet's riding. For an idle rider that is their distance to the
kitchen, so the nearest wins. For someone already collecting there and going the same way it is below
zero, as they ride there anyway: that is batching, with no special case for it. A batch that would
delay a waiting customer by more than a set detour is priced so high that it only happens when nobody
better is free. Where riders are short, the search widens and longer batches are allowed, and riders
aren't pulled out of a zone that is busier than the kitchen's.

`GET /api/orders/{id}/dispatch` shows the decision behind every offer, with the runners-up.

## AI, and where it isn't used

The model has one job: choosing what to look up and wording the answer. It never decides what is true.

- Its tools run as the caller, so it can see only what they can.
- Its answer has to match what the tools returned: the order's status, and every number in the text.
  A mismatch goes back to it with what is wrong, and an answer that never matches is never sent.
- `status`, `eta_minutes` and `delay` in the response are read from the database, not from the model.
- Without a key, or if no answer passes in time, the caller gets a `503` that says so. Nothing is made
  up in its place.

Delay reasons are worked out by [plain code](src/support/delay.rs) from timestamps, because ops act on
them and the same order has to give the same reason every time. Dispatch, ETAs and payments use no
model either.

The code was written with Claude Code, and the commits say so. What kept it honest was checking it
from outside: tests that race two servers over real HTTP, a simulator that keeps its own record of who
was told yes, and removing protections one at a time to see that a test fails.

## Tests

```sh
docker compose up -d postgres redis
export DATABASE_URL=postgres://tomato:tomato@localhost:55432/tomato REDIS_URL=redis://localhost:56379
cargo test
```

[`tests/it`](tests/it) starts real servers, two of them wherever order matters. 40 simultaneous
accepts, a yes racing the clock and a yes racing a cancellation are all in
[`dispatch.rs`](tests/it/dispatch.rs).

The simulator is a dinner rush with riders who move, dawdle, say no, and tap accept three times at once:

```sh
cargo run --release --bin simulate -- http://localhost:8080 --riders 100 --orders 300 --secs 45
```

With 100 riders and 300 orders in 40 to 45 seconds, median and 95th percentile:

| | Laptop | Live server, over the internet |
| --- | --- | --- |
| Double assignments, riders over capacity | 0, 0 | 0, 0 |
| Delivered | 300 of 300 | 300 of 300 |
| Extra taps on accept, refused | 600 of 600 | 600 of 600 |
| Food ready to first offer, on the server | 9 ms, 38 ms | 10 ms, 16 ms |
| Rider's ping to the customer's screen | 1 ms, 2 ms | 58 ms, 76 ms |
| Any request | 1 ms, 4 ms | 53 ms, 77 ms |

The live server is a `t4g.small`: 2 shared vCPUs and 2 GB, with Postgres and Redis on it too.

CI runs all of it on every push, and then a rush against the compose file.

## API notes

- **Errors** all look like `{"error": {"code", "message", "details"?}, "request_id"}`. Match on `code`.
- **Creating an order** needs an `Idempotency-Key`. The first request gets `201`, a repeat gets `200`
  with the same order and `Idempotency-Replayed: true`, and the same key with another body gets `422`.
- **Payment accepts the order.** The restaurant may also confirm it once with `ACCEPTED`, and marks it
  `READY`. The rider marks `PICKED_UP` and `DELIVERED`.
- **Cancelling:** the customer until the food is ready, the restaurant until it is picked up. A paid
  order becomes `REFUND_DUE`.
- **Webhook:** a bad signature or a timestamp more than 5 minutes off gets `401`. A repeated event
  gets `200` with `duplicate: true`, so the provider stops retrying, and has no second effect.
- **Tracking** is Server-Sent Events. Every event has the whole picture, and the last one says
  `final: true`. Browsers can't send headers with `EventSource`, so `?token=` works there too.
- **Rate limits** are per account, or per address without one. Over the limit gets `429` and
  `Retry-After`.
- **Test actors** from one `/api/eval/actors` call are a fleet. Its orders go to its own riders first,
  so two test runs don't take each other's.

Settings are environment variables, listed in [`.env.example`](.env.example).

## Deployment

[`infra`](infra) has it as two CloudFormation templates: one small arm64 server that only CloudFront
can reach, over IPv6, and the distribution in front of it. A push to `main` that passes CI builds the
image and rolls it out, and puts the previous version back if the new one doesn't start.

## Limits, on purpose

- **One Postgres.** A single city's orders are far below what one can take. A second city is a second
  database, not a shard.
- **Straight lines, not streets.** Distances are as the crow flies times a road factor. A routing
  engine would go in `eta.rs` and `route.rs`, and nowhere else.
- **A rider who vanishes after accepting keeps the order.** It shows up in `GET /api/ops/delays` as
  `RIDER_OFFLINE` for a person to act on. Taking food off a rider automatically needs a policy first.
