CREATE TABLE IF NOT EXISTS customers (
    id bigint PRIMARY KEY
);

CREATE TABLE IF NOT EXISTS products (
    id bigint PRIMARY KEY,
    name text NOT NULL,
    price_cents bigint NOT NULL CHECK (price_cents > 0)
);

CREATE TABLE IF NOT EXISTS orders (
    id bigserial PRIMARY KEY,
    customer_id bigint NOT NULL REFERENCES customers(id),
    product_id bigint NOT NULL REFERENCES products(id),
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS payments (
    id bigserial PRIMARY KEY,
    customer_id bigint NOT NULL REFERENCES customers(id),
    order_id bigint UNIQUE REFERENCES orders(id),
    amount_cents bigint NOT NULL CHECK (amount_cents >= 0),
    paid_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS payments_customer_id_idx ON payments (customer_id);

INSERT INTO customers (id)
SELECT gs
FROM generate_series(1, 100000) AS gs
WHERE NOT EXISTS (SELECT 1 FROM customers LIMIT 1);

INSERT INTO products (id, name, price_cents)
SELECT v.id, v.name, v.price_cents
FROM (
    VALUES
        (1::bigint, 'Wooden Train', 4200::bigint),
        (2::bigint, 'Spinning Top', 1800::bigint),
        (3::bigint, 'Tin Robot', 4800::bigint),
        (4::bigint, 'Paper Kite', 2400::bigint),
        (5::bigint, 'Building Blocks', 5200::bigint),
        (6::bigint, 'Pocket Puzzle', 1900::bigint),
        (7::bigint, 'Paint Box', 3200::bigint),
        (8::bigint, 'Jump Rope', 1500::bigint),
        (9::bigint, 'Plush Bear', 4000::bigint),
        (10::bigint, 'Marble Bag', 2200::bigint),
        (11::bigint, 'Toy Boat', 3600::bigint),
        (12::bigint, 'Windmill Pin', 1600::bigint)
) AS v(id, name, price_cents)
WHERE NOT EXISTS (SELECT 1 FROM products LIMIT 1);

INSERT INTO payments (customer_id, order_id, amount_cents, paid_at)
SELECT
    c,
    NULL,
    1500 + ((c * 31 + k * 97) % 8500),
    TIMESTAMPTZ '2026-01-01 00:00:00+00' + ((c * 17 + k * 3600) * INTERVAL '1 second')
FROM generate_series(1, 100000) AS c
CROSS JOIN generate_series(1, 20) AS k
WHERE NOT EXISTS (SELECT 1 FROM payments LIMIT 1);

ANALYZE customers;
ANALYZE products;
ANALYZE orders;
ANALYZE payments;
