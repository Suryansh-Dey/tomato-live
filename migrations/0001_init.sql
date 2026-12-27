-- One table for every actor. Role-specific columns are checked, not trusted.
CREATE TABLE users (
    id            uuid PRIMARY KEY,
    role          text NOT NULL CHECK (role IN ('customer', 'restaurant', 'rider', 'admin')),
    name          text NOT NULL,
    email         text UNIQUE,
    password_hash text,
    lat           double precision CHECK (lat BETWEEN -90 AND 90),
    lng           double precision CHECK (lng BETWEEN -180 AND 180),
    -- A rider's home hub. Orders go to riders of the restaurant's own fleet first.
    fleet_id      uuid,
    capacity      smallint CHECK (capacity BETWEEN 1 AND 10),
    prep_minutes  smallint CHECK (prep_minutes BETWEEN 1 AND 120),
    created_at    timestamptz NOT NULL DEFAULT now(),
    CHECK (role <> 'rider' OR capacity IS NOT NULL),
    CHECK (role <> 'restaurant' OR (lat IS NOT NULL AND lng IS NOT NULL AND prep_minutes IS NOT NULL))
);

CREATE TABLE orders (
    id              uuid PRIMARY KEY,
    customer_id     uuid NOT NULL REFERENCES users (id),
    restaurant_id   uuid NOT NULL REFERENCES users (id),
    fleet_id        uuid,
    rider_id        uuid REFERENCES users (id),
    status          text NOT NULL DEFAULT 'PLACED'
                    CHECK (status IN ('PLACED', 'ACCEPTED', 'READY', 'PICKED_UP', 'DELIVERED', 'CANCELLED')),
    payment_status  text NOT NULL DEFAULT 'PENDING'
                    CHECK (payment_status IN ('PENDING', 'PAID', 'REFUND_DUE')),
    items           jsonb NOT NULL,
    total_paise     bigint NOT NULL CHECK (total_paise >= 0),
    address         text,
    pickup_lat      double precision NOT NULL,
    pickup_lng      double precision NOT NULL,
    drop_lat        double precision NOT NULL,
    drop_lng        double precision NOT NULL,
    prep_minutes    smallint NOT NULL,
    idempotency_key text NOT NULL,
    request_hash    text NOT NULL,
    version         integer NOT NULL DEFAULT 1,
    placed_at       timestamptz NOT NULL DEFAULT now(),
    accepted_at     timestamptz,
    confirmed_at    timestamptz,
    ready_at        timestamptz,
    assigned_at     timestamptz,
    picked_up_at    timestamptz,
    delivered_at    timestamptz,
    cancelled_at    timestamptz,
    promised_at     timestamptz,
    cancel_reason   text,
    -- The same key from the same customer can only ever make one order.
    UNIQUE (customer_id, idempotency_key),
    -- Food can't be on the road without a rider, or accepted without payment.
    CHECK (status NOT IN ('PICKED_UP', 'DELIVERED') OR rider_id IS NOT NULL),
    CHECK (status NOT IN ('ACCEPTED', 'READY', 'PICKED_UP', 'DELIVERED') OR payment_status = 'PAID')
);
CREATE INDEX orders_by_customer ON orders (customer_id, placed_at DESC);
CREATE INDEX orders_by_restaurant ON orders (restaurant_id, placed_at DESC);
CREATE INDEX orders_by_rider ON orders (rider_id) WHERE status IN ('READY', 'PICKED_UP');
CREATE INDEX orders_live ON orders (status) WHERE status NOT IN ('DELIVERED', 'CANCELLED');

-- What makes double assignment impossible to store. A rider owns exactly `capacity` rows, and an
-- offer or an assignment occupies one. The primary key caps a rider's load at their capacity, and
-- UNIQUE (order_id) means an order can sit with one rider at most, whatever the code does.
CREATE TABLE rider_slots (
    rider_id   uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    slot       smallint NOT NULL,
    order_id   uuid UNIQUE REFERENCES orders (id),
    claimed_at timestamptz,
    PRIMARY KEY (rider_id, slot)
);

CREATE TABLE offers (
    id           uuid PRIMARY KEY,
    order_id     uuid NOT NULL REFERENCES orders (id),
    rider_id     uuid NOT NULL REFERENCES users (id),
    status       text NOT NULL DEFAULT 'PENDING'
                 CHECK (status IN ('PENDING', 'ACCEPTED', 'EXPIRED', 'DECLINED', 'REVOKED')),
    distance_m   double precision NOT NULL,
    -- Why this rider: every candidate weighed and what each would have cost.
    decision     jsonb NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    expires_at   timestamptz NOT NULL,
    responded_at timestamptz
);
-- An order has at most one live offer: pending with one rider, or accepted by one rider.
CREATE UNIQUE INDEX one_live_offer_per_order ON offers (order_id) WHERE status IN ('PENDING', 'ACCEPTED');
CREATE INDEX offers_pending_by_rider ON offers (rider_id) WHERE status = 'PENDING';
CREATE INDEX offers_by_order ON offers (order_id, created_at);

-- The dispatch queue. A row means "look at this order at run_at". It is written in the same
-- transaction that makes the order READY, so an order can't be ready and forgotten.
CREATE TABLE dispatch_queue (
    order_id uuid PRIMARY KEY REFERENCES orders (id),
    state    text NOT NULL DEFAULT 'DUE' CHECK (state IN ('DUE', 'OFFERED', 'WAITING')),
    run_at   timestamptz NOT NULL DEFAULT now(),
    -- When the food was ready: the longest wait is served first.
    priority timestamptz NOT NULL DEFAULT now(),
    attempts integer NOT NULL DEFAULT 0
);
CREATE INDEX dispatch_queue_due ON dispatch_queue (run_at);

CREATE TABLE order_events (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    order_id    uuid NOT NULL REFERENCES orders (id),
    kind        text NOT NULL,
    from_status text,
    to_status   text,
    actor_role  text NOT NULL,
    actor_id    uuid,
    data        jsonb NOT NULL DEFAULT '{}',
    created_at  timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX order_events_by_order ON order_events (order_id, id);

-- The provider's event id is the key, so a webhook delivered twice is processed once.
CREATE TABLE payment_events (
    id           text PRIMARY KEY,
    order_id     uuid NOT NULL REFERENCES orders (id),
    amount_paise bigint NOT NULL,
    outcome      text NOT NULL,
    received_at  timestamptz NOT NULL DEFAULT now()
);
