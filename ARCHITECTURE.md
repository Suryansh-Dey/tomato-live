# Architecture

How Tomato Live works, part by part, with the reasons behind the choices. The
[README](README.md) is the short version. Names in `code` are in the source, so you can search for them.

1. [The whole system](#1-the-whole-system)
2. [A request's path](#2-a-requests-path)
3. [What is stored where](#3-what-is-stored-where)
4. [Accounts and access](#4-accounts-and-access)
5. [Orders](#5-orders)
6. [Payments](#6-payments)
7. [Dispatch](#7-dispatch)
8. [Rider locations](#8-rider-locations)
9. [Live tracking and ETA](#9-live-tracking-and-eta)
10. [Support and delay reasons](#10-support-and-delay-reasons)
11. [Rate limits](#11-rate-limits)
12. [What happens when something fails](#12-what-happens-when-something-fails)
13. [Scaling](#13-scaling)
14. [How it is tested](#14-how-it-is-tested)
15. [Deployment](#15-deployment)
16. [Settings](#16-settings)
17. [Known limits](#17-known-limits)

## 1. The whole system

```mermaid
flowchart TB
  C[Customer] & K[Restaurant] & R[Rider] & P[Payment provider] --> CF[CloudFront]
  CF --> HTTP
  subgraph app [One Rust process]
    HTTP[HTTP API and SSE streams]
    HUB[Tracking hub]
    W[8 dispatch workers]
    L[Queue listener]
    SW[Offline sweeper, every 2 s]
    SU[Surge counter, every 3 s]
  end
  HTTP <--> PG[(Postgres)]
  HTTP <--> RD[(Redis)]
  RD -- pub/sub --> HUB --> HTTP
  PG -- NOTIFY --> L --> W
  W <--> PG
  W -- who is near? --> RD
  SW --> RD
  SU --> PG & RD
  HTTP -- support questions --> LLM[OpenRouter]
```

It is one binary: axum on tokio, sqlx for Postgres, and the `redis` crate. The API, dispatch, location
ingestion and tracking are separate modules that share one `AppState`. They run in one process because a
single city doesn't need more, and several copies can run side by side, because nothing that must be true
lives in memory.

Two rules shape the rest:

- **Postgres decides.** Every fact that must be right (who has the order, is it paid, was the offer in
  time) is settled by a constraint or a row lock in Postgres, by Postgres's clock.
- **Redis tells.** It holds what is only true for a moment: positions, announcements and rate limits. An
  announcement says "look again", never what the answer is, so losing one can't make anyone believe
  something false.

## 2. A request's path

[`src/http.rs`](src/http.rs) wraps every handler. In the order a request meets them:

| Step | What it does |
| --- | --- |
| `identify` | Takes the caller's `x-request-id`, or makes one. It is in the logs, the response header and every error body. The query string is never logged, as a stream's token can be in it |
| CORS | Any origin. Access depends on tokens, not cookies |
| `only_through_cdn` | With `ORIGIN_SECRET` set, refuses requests without CloudFront's `x-origin-secret`. `/healthz` is exempt |
| Compression | gzip |
| Panic catcher | A panic in one handler becomes a `500` for that request |
| `time_out` | 25 seconds until the response starts, then `504`. Dropping the handler drops its transaction, which undoes it. An open stream isn't affected |
| `limits::enforce` | [Rate limits](#11-rate-limits) |
| Body limit | 256 KB |

**Bodies** are read by field name from JSON, not into a fixed struct ([`src/input.rs`](src/input.rs)), so
`quantity` and `qty`, or `lat` and `latitude`, both work. A wrong field gets `422 validation_failed` with
`details.field`.

**Errors** all have one shape ([`src/error.rs`](src/error.rs)):

```json
{ "error": { "code": "offer_expired", "message": "…", "details": { } }, "request_id": "…" }
```

`code` is stable, for programs. A database error is logged in full and answered with a plain
`500 internal_error`, so nothing internal leaks.

The OpenAPI document at `/openapi.json` is generated from the handlers' own annotations, and `/docs` shows it.

## 3. What is stored where

### Postgres ([`migrations/0001_init.sql`](migrations/0001_init.sql))

| Table | Holds | Constraints that matter |
| --- | --- | --- |
| `users` | Customers, restaurants, riders, admins | A rider must have a capacity; a restaurant must have a place and a cooking time |
| `orders` | One row per order, with a timestamp for each step | `UNIQUE (customer_id, idempotency_key)`. Not `ACCEPTED` or later unless `PAID`. Not `PICKED_UP` or later without a rider |
| `rider_slots` | Exactly `capacity` rows per rider | `PRIMARY KEY (rider_id, slot)`, `UNIQUE (order_id)` |
| `offers` | Every offer made, and why that rider was chosen | `one_live_offer_per_order`: one `PENDING` or `ACCEPTED` offer per order |
| `dispatch_queue` | Orders the dispatcher must look at, and when | One row per order |
| `order_events` | The history of each order. Rows are only ever added | |
| `payment_events` | Webhook events already processed | The provider's event id is the primary key |

Money is stored as whole paise, so no sum is ever rounded. Ids are UUIDv7, which sort by time and keep
indexes compact.

### Redis (all keys start with `tomato:`)

| Key | Type | Holds |
| --- | --- | --- |
| `riders:geo` | GEO set | Where each rider on shift is |
| `riders:seen` | Sorted set | When each rider on shift last pinged |
| `riders:last` | Hash | Each rider's last position, its time, and since when they haven't moved. Kept after they go offline |
| `rider:<id>`, `order:<id>` | Pub/sub channels | A rider's moves; "this order changed" |
| `limit:<kind>:<caller>` | String | One time per caller, for rate limits |

Nothing in Redis is written to disk. If it is lost, riders reappear with their next ping, at most five
seconds later.

## 4. Accounts and access

Tokens are JWTs signed with HS256 and last 7 days ([`src/auth`](src/auth/mod.rs)). They carry the user's id and
role, so checking one reads no database. Only HS256 is accepted, so a token can't name a weaker algorithm.
Passwords are hashed with Argon2, on threads kept for blocking work. Nobody can sign up as an admin; the
one admin comes from the server's settings.

Two checks protect an order: the **role** (only restaurants mark food ready) and the **part** you have in it
(`Order::require_part`: your order, your kitchen, or you are its rider). A rider with an open offer may also
read that order, to decide on it. Riders can only ping, list offers and accept as themselves.

`POST /api/eval/actors` creates test riders, restaurants and customers with tokens. It answers `404` unless
`ENABLE_EVAL_HOOKS` is on. Each call is a **fleet** of its own, whose meaning is in
[choosing a rider](#choosing-a-rider).

## 5. Orders

### Creating one exactly once

`POST /api/orders` needs an `Idempotency-Key` ([`src/orders/create.rs`](src/orders/create.rs)):

1. The body is parsed and hashed with SHA-256. Its keys are sorted first, so the order they were written in
   doesn't matter.
2. `INSERT … ON CONFLICT (customer_id, idempotency_key) DO NOTHING`.
3. If a row went in, the answer is `201`. If not, the order that key made is read back: the same hash gets
   `200` with `Idempotency-Replayed: true`, another hash gets `422 idempotency_key_reused`.

There is no "check, then insert", so there is no gap for a second request to slip into. Of 30 at the same
moment, one inserts and the others wait for it.

### The state machine

```mermaid
stateDiagram-v2
  [*] --> PLACED
  PLACED --> ACCEPTED: payment succeeds
  ACCEPTED --> READY: restaurant
  READY --> PICKED_UP: its rider
  PICKED_UP --> DELIVERED: its rider
  PLACED --> CANCELLED: customer or restaurant
  ACCEPTED --> CANCELLED: customer or restaurant
  READY --> CANCELLED: restaurant only
  DELIVERED --> [*]
  CANCELLED --> [*]
```

`Status::next` lists every legal move, and anything else is `409 illegal_transition`, with the allowed moves
in `details`. Admins may make any legal move. Once the rider has the food, the order can only be delivered.

`orders::apply` is the only code that writes `orders.status`. In the caller's transaction, it also does what
must happen with the change:

| New status | In the same transaction |
| --- | --- |
| `ACCEPTED` | Sets the promised time |
| `READY` | Adds the order to the dispatch queue |
| `DELIVERED` | Frees the rider's slot |
| `CANCELLED` | Withdraws its offer, frees the slot, and marks a paid order `REFUND_DUE` |
| Any | Raises `version`, and adds to `order_events` |

So an order can't be ready without being queued, or cancelled while still taking up a rider.

Payment accepts an order by itself. The restaurant may also send `ACCEPTED` once, which is recorded as
`KITCHEN_CONFIRMED` and changes nothing else.

## 6. Payments

`POST /api/payments/webhook` ([`src/payments`](src/payments/mod.rs)) is how an order is accepted:

1. **Signature.** HMAC-SHA256 over `<t>.<raw body>`, on the bytes as they arrived, because parsing and
   rewriting JSON could change them. It is compared in constant time, so a forger can't find it byte by byte.
   Several `v1=` values are allowed, for when a secret is being replaced.
2. **Age.** `t` must be within 5 minutes of now. It is part of what is signed, so an old request can't be
   given a fresh time. Failing either check gets `401`.
3. **Lock the order,** so deliveries of the same event take turns.
4. **Seen before?** If the event id is in `payment_events`, the answer is `200` with `duplicate: true`.
   A `200` stops the provider retrying.
5. **Amount.** It must equal the total to the paisa, or `422 amount_mismatch`.
6. **Settle, and record the event, in one transaction.** A crash leaves both or neither.

A payment for an order that was cancelled first becomes `REFUND_DUE`. Other event types are acknowledged and
ignored.

## 7. Dispatch

### The queue

The queue is a Postgres table, not a separate service. Its row is written in the transaction that makes the
order `READY`. With a queue elsewhere, a crash between the two writes would lose the order, or dispatch one
that isn't ready.

A row doesn't say "offer this order". It says **"look at this order at `run_at`"**. Looking always means the
same step: read what is true now, and do the next thing. So doing it twice, or again after a crash, is
harmless.

**Waking up.** Writing a row also sends a Postgres `NOTIFY`, delivered when the transaction commits. One
listener per server wakes its workers, and they also look every 400 ms in case a message was missed.

**Sharing.** A worker takes the due row that has waited longest with `FOR UPDATE SKIP LOCKED`, so workers on
any server never take the same one. The lock lasts until the step is committed. If a worker dies, Postgres
drops the lock and the row is free at once.

### One step

`queue::step` ([`src/dispatch/queue.rs`](src/dispatch/queue.rs)), all in one transaction:

```mermaid
flowchart TD
  A[Take a due row, lock the order] --> B{Ready, with no rider?}
  B -- no --> C[Delete the row]
  B -- yes --> D{Pending offer?}
  D -- still in time --> E[Look again when it expires]
  D -- expired --> F[Close it, free its slot] --> G
  D -- none --> G[Rank the riders in range]
  G --> H{Someone with a free slot?}
  H -- yes --> I[Claim the slot, make the offer] --> E
  H -- no --> J[Look again soon]
```

"Soon" is 1 second for the first minute, 3 seconds until ten minutes, then 30 seconds. The longest waits also
get looked at right away when a delivery or cancellation frees a slot (`capacity_freed`).

### Choosing a rider

**Who is in range.** Redis returns the nearest 500 riders within the radius, and any who have been silent for
60 seconds are dropped. The radius starts at 6 km and grows with the wait and with surge, up to 12 km:

```text
radius = min(12 km, 6 km × (1 + seconds waited / 40) × √surge)
```

**Who can be asked.** They need a free slot, and must not have let this order go by in the last 20 seconds or
declined it in the last 5 minutes. A rider from another fleet qualifies only if they pinged in the last 15
seconds and joined before the order was placed. That keeps one test run's orders away from another run's riders.

**Who is best** ([`src/dispatch/rank.rs`](src/dispatch/rank.rs)). Sorted by:

1. The kitchen's own fleet first
2. Then whoever has been offered this order the fewest times
3. Then riders who have really pinged, before those only placed by the test hook
4. Then the lowest **cost**

Cost is the extra metres the whole fleet rides because of this choice:

| Rider | Cost |
| --- | --- |
| Carrying nothing | Distance to the kitchen. So the nearest wins |
| Carrying orders | Best route with this order − best route without it − the trip from kitchen to door |

The second is below zero when the rider is already collecting from that kitchen and going the same way, as
they share the ride. That is **batching**, from the same formula as everything else. Limits on it:

- If it would delay a customer the rider already has by more than 1.5 km of riding (up to 3 km in a surge),
  sharing earns no discount, and the detour is added to the cost.
- If the rider hasn't yet accepted everything they hold, sharing earns no discount, as they may not go that way.

Routes ([`src/dispatch/route.rs`](src/dispatch/route.rs)) always collect food before dropping it. For up to 4
orders every sequence is tried, giving up on one as soon as it is longer than the best so far. Beyond that,
the rider goes to the nearest next stop.

**Surge** ([`src/dispatch/surge.rs`](src/dispatch/surge.rs)) is counted every 3 seconds for zones of about 2.2 km:
orders needing a rider (ready ones count 1, cooking ones ½) divided by the free slots there. It runs from 1 to
3, and needs a demand of at least 3. Besides the radius and the detour, it adds 600 m of cost per point for
taking a rider out of a zone that is at least half a point busier than the kitchen's.

Each offer stores its reasoning: the radius, the surge, and the best five riders with their costs.
`GET /api/orders/{id}/dispatch` returns it, for the restaurant and admins.

### Offering and accepting

Claiming a slot and making the offer happen together. **An offer takes up a slot while it is pending**, so a
rider is never asked for more than they could carry.

```mermaid
sequenceDiagram
  participant K as Restaurant
  participant API
  participant PG as Postgres
  participant W as Worker
  participant R as Rider
  K->>API: READY
  API->>PG: status + queue row, one transaction
  PG-->>W: NOTIFY
  W->>PG: lock row and order, claim slot, insert offer (30 s)
  R->>API: GET offers
  R->>API: accept
  API->>PG: lock order, accept if pending and in time
  PG-->>API: 1 row changed
  API-->>R: 200
  Note over W,PG: No answer in 30 s: the worker expires it and asks the next rider
```

`offers::accept` ([`src/dispatch/offers.rs`](src/dispatch/offers.rs)) locks the order, then runs two updates in one
transaction:

```sql
UPDATE offers SET status = 'ACCEPTED' … WHERE id = $1 AND status = 'PENDING' AND expires_at > clock_timestamp();
UPDATE orders SET rider_id = $2 …       WHERE id = $1 AND rider_id IS NULL AND status = 'READY';
```

If the first changes no row, the rider gets a `409` saying why: `offer_expired`, `offer_already_accepted`,
`offer_revoked` or `offer_declined`. If the second doesn't, the transaction is dropped, which undoes the first.
`details.assigned_to_you` tells an app whose first answer got lost that the order is in fact its own.

### Why an order can't have two riders

| Layer | What it guarantees |
| --- | --- |
| `UNIQUE (order_id)` on `rider_slots` | An order sits in one slot, so with one rider |
| `PRIMARY KEY (rider_id, slot)`, and `capacity` rows per rider | No row exists to put a third order in for a rider who carries two |
| `one_live_offer_per_order` | Two riders can't both hold a live offer for an order |
| The order's row lock | Accepting, expiring and cancelling take turns, and whoever is second sees what the first did |
| `SKIP LOCKED` | Workers don't pick the same order or the same slot |

The first three are in the schema, so they hold even if the code has a bug.

**A late yes.** The deadline is checked inside the `UPDATE`. It uses `clock_timestamp()`, the time at that
instant, not `now()`, which is when the transaction began. With `now()`, a request that waited for a lock
could be judged by a time already past.

**No deadlocks.** Locks are always taken in the same sequence: queue row, order, offer, slot. Code that holds
an order never waits for its queue row: `push` creates the row, as an order becomes ready only once, and `poke`
runs after the transaction has ended.

`GET /api/ops/audit` reads the whole history in one snapshot and counts six things that must never happen,
such as an order given to two riders. For capacity, it replays each rider's load over time, so a moment of
overload in the past would show too.

## 8. Rider locations

`POST /api/riders/{id}/location` never touches Postgres. It is one Lua script in Redis
([`src/riders/location.rs`](src/riders/location.rs)), so one round trip, and no reader sees half of it:

1. `GEOADD` the position
2. `ZADD` the time
3. `HSET` the last ping. If the rider is within 75 m of where they last settled, the "hasn't moved since" time
   is kept
4. `PUBLISH` the move to anyone watching

**Going offline.** Every 2 seconds a sweeper takes riders silent for 60 seconds off the map, and tells their
watchers. It is one script too, so with many servers each rider is reported once. Searches also check the time
themselves, so a late sweep can't get a silent rider asked.

## 9. Live tracking and ETA

`GET /api/orders/{id}/track` is a Server-Sent Events stream ([`src/tracking`](src/tracking/routes.rs)). SSE rather
than WebSocket, because tracking only goes one way, browsers reconnect by themselves, and to a CDN it is plain
HTTP. `EventSource` can't send headers, so `?token=` works here, and only here.

**Opening.** The server subscribes to the order's channel and waits for Redis to confirm, and only then reads
the order. The other way round, a change between the two would be missed. The first event is a `snapshot`.

**While it runs**, whichever comes first is sent:

| Cause | Event | Reads Postgres? |
| --- | --- | --- |
| The rider pinged | `location` | No, the message has the position |
| The order changed | `status` or `rider_assigned` | Yes |
| 5 seconds passed | `eta` | Yes. This also makes up for a lost message |

Every event carries the whole picture, so a client can draw any one without having seen the rest. After
`final: true` the stream closes. A comment every 10 seconds keeps quiet connections open.

**The hub** ([`src/tracking/hub.rs`](src/tracking/hub.rs)) holds one Redis subscription connection per server, however many
streams are open. It joins a channel for the first watcher and leaves after the last, so a server hears only
about the riders its own clients watch. A client that falls 32 messages behind skips ahead and reads the order
again.

**ETA** ([`src/tracking/eta.rs`](src/tracking/eta.rs)) adds up only what is still to happen:

| Part | Estimate |
| --- | --- |
| Payment, if not in yet | 60 s |
| Cooking | What is left of the kitchen's usual time, never under a minute |
| Finding a rider | 30 s |
| Their ride to the kitchen, before we know who | 240 s |
| Riding | Straight line × 1.35, at 22 km/h |
| Each stop | 60 s |

Once there is a rider, the ETA follows their real position and their route, with every stop before this
customer's. The **promised time** is set at acceptance as the full estimate plus 5 minutes, and lateness is
measured against it.

## 10. Support and delay reasons

`POST /api/support/ask` ([`src/support`](src/support/mod.rs)) lets a model choose what to look up and word the
answer. It doesn't decide what is true.

1. An order named in the question is checked first. If it isn't yours you get `403`, and the model never hears of it.
2. The model must call tools: `list_my_orders`, `get_order_status`, `explain_delay`. They run as the caller, so
   it sees only what the caller may.
3. It finishes with `submit_answer`, giving the order, its status and the text.
4. That is **checked against what the tools returned**: the order must be one it looked up, the status must
   match, every number in the text must come from a tool, and phrases such as "was delivered" must be true.
5. A wrong answer goes back with what is wrong. If none passes in 5 rounds or 20 seconds, the caller gets
   `503 support_unavailable`. Nothing is made up in its place.

`status`, `eta_minutes` and `delay` in the response are read from the database after the model has finished.

**Delay reasons** ([`src/support/delay.rs`](src/support/delay.rs)) use no model, because ops act on them and the same order
must give the same reason every time. Trouble with the rider now comes first (`RIDER_OFFLINE`, or
`RIDER_STATIONARY` after 4 minutes). Otherwise the time each leg took is compared with its plan, and the one
furthest over names the reason:

| Leg | Reason |
| --- | --- |
| Cooking | `KITCHEN_DELAY` |
| Finding a rider | `RIDERS_NOT_RESPONDING` if some were asked, otherwise `NO_RIDER_AVAILABLE` |
| To the kitchen | `RIDER_SLOW_TO_PICKUP` |
| To the customer | `SLOW_IN_TRANSIT` |
| Either ride, while carrying other orders | `BATCHED_ROUTE` |

`GET /api/ops/delays` gives these for the 200 oldest orders under way: the whole city for an admin, its own
orders for a restaurant.

## 11. Rate limits

Each caller has a budget per kind of request ([`src/limits.rs`](src/limits.rs)): their account if signed in, otherwise
their address.

| Kind | At once | Then, per second |
| --- | --- | --- |
| Placing orders | 400 | 10 |
| Pings | 60 | 20 |
| Webhook | 2,000 | 200 |
| Support | 20 | 0.5 |
| Login | 20 | 0.5 |
| Register | 60 | 1 |
| Test actors | 30 | 1 |
| Everything else under `/api/` | 600 | 100 |

The method is GCRA. It stores one time per caller, the moment their budget will be full again, so there is no
window whose edge allows a double burst. It is one Redis script, shared by all servers. Over budget gets `429`
with `Retry-After`.

Behind CloudFront, the address is the last one in `X-Forwarded-For`, which CloudFront adds itself. Anything
before it is only what the client claims.

## 12. What happens when something fails

| Failure | What happens |
| --- | --- |
| A dispatch worker dies mid-step | Its transaction rolls back, and the next worker takes the row |
| A `NOTIFY` is lost | Workers look again within 400 ms |
| A tracking message is lost | The stream reads the order again within 5 seconds |
| The client retries a request | Same key, same order. Same event id, no second effect. A second accept gets `409` with `assigned_to_you` |
| A rider goes silent before answering | The offer expires and the next rider is asked |
| A rider goes silent after accepting | They keep the order. Ops see `RIDER_OFFLINE` |
| The model is slow, wrong or unreachable | `503` from support. Nothing else depends on it |
| Postgres is down | Requests fail. `/readyz` says so. Nothing is accepted that can't be saved |
| The server stops | Streams end, open requests finish, and browsers reconnect to a fresh snapshot |

**Redis down** needs more detail. A command to it gives up after one quick retry, so nothing hangs.

- Placing, paying for and cooking an order carry on. Rate limits let everything through.
- Pings get `503`, and dispatch waits, as nobody knows where the riders are. The queue is in Postgres, so
  waiting orders go out once Redis is back.
- Reading an order that a rider has and hasn't delivered yet gets `503`, because its answer includes the
  rider's position. An accept or a pickup at that moment **is saved**, but its answer is a `503` as well.
- New tracking streams can't open.

## 13. Scaling

50,000 orders a day is about 0.6 a second. If a fifth of them came in one hour, that would be about 3 a second.
The simulator's rush is 7.5 a second.

| Load | What limits it | Next step |
| --- | --- | --- |
| Pings: 5,000 riders every 5 s is 1,000 a second | One Redis, comfortably | Split the keys by zone, as a dispatch only asks about one neighbourhood |
| Open streams | Memory and sockets per server | Add servers. Each hears only its own riders |
| Dispatch | Postgres row locks | Add workers or servers. `SKIP LOCKED` keeps them apart |
| Orders and history | One Postgres | One database per city |

Several servers can share one Postgres and one Redis with no coordination between them. The race tests run
two. Only the surge counts are kept per server, and each works them out from the same data.

## 14. How it is tested

- **51 unit tests**, beside the code: ranking, routes, ETA, signatures, the state machine, the answer checker.
- **28 integration tests** in [`tests/it`](tests/it), over real HTTP against real Postgres and Redis, each with a database
  of its own. They include 40 accepts at once on two servers, a yes at the very moment an offer runs out, a yes
  racing a cancellation, and Redis cut off halfway through an order.
- **Mutation checks**, done by hand: one protection removed at a time, to see that a test fails. This found that
  the silent-rider test passed even without the check it was for, so that check got a test of its own.
- **A simulator** ([`src/bin/simulate.rs`](src/bin/simulate.rs)): riders who move, hesitate, decline, and tap accept three
  times at once. It keeps its own record of who was told yes, so it doesn't take the server's word for it.
- **The control room** at `/` runs seven attacks from the browser, through the public API.

CI runs the formatter, the linter and every test, then starts the compose file and runs a rush of 200 orders
against it.

## 15. Deployment

```mermaid
flowchart LR
  U[Anyone] -- HTTPS --> CF[CloudFront] -- "HTTP over IPv6, port 8080, secret header" --> S
  subgraph S [t4g.small, Mumbai]
    A[tomato-app] --> B[(Postgres 18)] & D[(Redis 8)]
  end
  G[GitHub Actions] -- image --> E[ECR] --> S
  G -- run the deploy document --> M[Systems Manager] --> S
```

Two CloudFormation templates in [`infra`](infra): the server in Mumbai, and CloudFront in front of it.

- **No way round CloudFront.** The firewall admits only CloudFront's address list, on one port. The server has
  no public IPv4 address and no SSH. The app also checks the secret header, as other people's CloudFront
  distributions share those addresses.
- **Postgres and Redis** listen only to the machine itself.
- **Secrets** are in Parameter Store. The server's role can read only parameters under `/tomato/`. The JWT and
  database secrets are made on the server and never leave it.
- **The image** has no shell and no package manager. It runs as a normal user, with a read-only disk and no
  Linux capabilities.

A push to `main` that passes CI is deployed. GitHub signs in with a short-lived token that works only for this
repository's main branch, pushes an arm64 image, and runs one fixed script on the server, whose only input is a
commit id. The script starts the new version and waits for it to answer. If it doesn't, the previous version is
started again.

CloudFront caches nothing, and its 60 second read timeout is well over the stream's 10 second keep-alive.

## 16. Settings

Environment variables, read once at startup ([`src/config.rs`](src/config.rs)). A missing required one stops the
server with its name.

| Variable | Default | |
| --- | --- | --- |
| `DATABASE_URL`, `REDIS_URL` | required | |
| `JWT_SECRET` | required | At least 32 characters |
| `WEBHOOK_SECRET` | required | |
| `PORT` | 8080 | |
| `REDIS_PREFIX` | `tomato:` | |
| `WEBHOOK_TOLERANCE_SECS` | 300 | How old a webhook may be |
| `ENABLE_EVAL_HOOKS` | false | |
| `ADMIN_EMAIL`, `ADMIN_PASSWORD` | none | Creates the admin |
| `OFFER_TTL_SECS` | 30 | Time to accept |
| `RIDER_TIMEOUT_SECS` | 60 | Silence before a rider is offline |
| `DISPATCH_WORKERS` | 8 | Per server |
| `DISPATCH_RADIUS_M`, `DISPATCH_MAX_RADIUS_M` | 6000, 12000 | |
| `OPENROUTER_API_KEY` | none | Without it, support answers `503` |
| `OPENROUTER_URL`, `SUPPORT_MODEL` | OpenRouter, DeepSeek V4.1 Flash | |
| `SUPPORT_TIMEOUT_SECS` | 20 | |
| `ORIGIN_SECRET` | none | Only CloudFront may call |

## 17. Known limits

- **Straight lines, not streets.** Distances are as the crow flies, times a road factor. A routing engine would
  go in `eta.rs` and `route.rs`.
- **One machine.** Postgres, Redis and the app share one server, so if it goes, the service is down until it is
  back. The design allows several app servers, but this deployment has one.
- **No backups** of the live database. It holds test data only.
- **Refunds stop at `REFUND_DUE`.** Paying the money back is the payment provider's part, and isn't connected.
- **A rider who vanishes after accepting keeps the order** until a person steps in.
- **No metrics endpoint.** There are logs, `/api/ops/stats` and the audit, but nothing that raises an alarm.
