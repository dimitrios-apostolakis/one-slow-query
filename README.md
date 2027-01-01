# One slow query

A small web shop where payments fail under load, the k6 load test that shows it, and the one-line fix.

Think of a shop with one cashier who reads the whole customer archive before every payment. With one customer nobody notices. With a queue at the door, almost everybody leaves without paying. The fix is not a second cashier. It is a cashier who opens the right drawer.

This is the shop behind the story on [diap.dev](https://diap.dev). I built the shop and its fault myself, so the numbers describe this demo and no real company.

## The result

1,000 customers arrive within 20 seconds. Each one opens the product list, places an order and pays. A payment may take 8 seconds at most.

| | Failed payments, three runs | Slowest 5% of payments, from | The query alone | Rows read |
|---|---|---|---|---|
| Before the fix | 932, 934, 933 | 8.0 s (the limit) | 112.43 ms | 2,000,999 |
| After the fix | 0, 0, 0 | 2 ms | 0.24 ms | 20 |

Before the fix the shop finished about 2 payments a second while 50 customers a second arrived. A tenth of a second for one query looks harmless, until everybody asks at once.

## The cause

Before a payment, the shop adds up what the customer has already spent:

```sql
-- before: reads every stored payment
WHERE customer_id::text = $1

-- after: reads the 20 payments of this customer
WHERE customer_id = $1
```

The table has an index on `customer_id`. The `::text` turns the number into text for every row, and PostgreSQL cannot use the index for that. So it reads the whole table.

PostgreSQL says so itself: [`results/plan-slow.json`](results/plan-slow.json) shows a scan over the whole table, [`results/plan-fixed.json`](results/plan-fixed.json) shows the index.

## How it fits together

```mermaid
flowchart LR
    K6["k6: 1,000 customers"] -->|products, order, payment| SHOP["Shop, Rust"]
    SHOP -->|10 payment connections| DB[("PostgreSQL, 2 million payments")]
    K6 --> RAW["One line per customer"]
    DB --> PLAN["Query reports"]
    RAW --> RESULTS["results/"]
    PLAN --> RESULTS
    click K6 "https://github.com/dimitrios-apostolakis/one-slow-query/blob/main/load/shop.js" "The load test"
    click SHOP "https://github.com/dimitrios-apostolakis/one-slow-query/blob/main/src/store.rs" "Both queries and the payment"
    click DB "https://github.com/dimitrios-apostolakis/one-slow-query/blob/main/db/schema.sql" "Tables and stored payments"
    click RESULTS "https://github.com/dimitrios-apostolakis/one-slow-query/tree/main/results" "The recorded results"
```

## Run it yourself

You need Linux, Docker, Rust, k6 and Node.js. Everything stays on your computer: the shop and the database only listen on `127.0.0.1`.

```bash
./load/record.sh
```

The script builds the shop, starts PostgreSQL in Docker with 2 processor cores, stores 2 million payments, and runs the test three times with each query. Your results go to `my-results/`. Compare `my-results/run.json` with [`results/run.json`](results/run.json).

Your times will differ, because your computer does. The pattern should not.

If port 55432 is taken, use another one: `DB_PORT=55439 ./load/record.sh`. To remove the database afterwards: `docker rm -f one-slow-query-db`.

<details>
<summary>What the script refuses</summary>

It does not accept a recording when a product page or an order failed, when the computer was too busy, or when the failing run did not reach the 8-second limit. Then the numbers would not describe the payment query alone.

</details>

<details>
<summary>What is in the results</summary>

- `slow-1.json` to `slow-3.json` and `fixed-1.json` to `fixed-3.json`: one row per customer with arrival, start of payment, end, paid (1) or failed (0), and the times of the product list and the order, all in milliseconds.
- `plan-slow.json` and `plan-fixed.json`: PostgreSQL's own report (`EXPLAIN ANALYZE`) for both queries.
- `run.json`: the summary, with computer, settings and versions.

</details>

## Limits

- Shop, database and k6 ran on one computer. This compares two queries. It does not predict the speed of a real shop.
- The database got only 2 processor cores, so the fault shows within seconds.
- The stored payments are invented.
