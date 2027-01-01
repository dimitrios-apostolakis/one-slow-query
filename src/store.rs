use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use deadpool_postgres::{
    Client, Manager, ManagerConfig, Object, Pool, PoolError, RecyclingMethod, Runtime, Transaction,
};
use serde::Serialize;
use tokio::time::{Instant, timeout, timeout_at};
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;
use tokio_postgres::{CancelToken, Config as PgConfig, NoTls, Row};

use crate::config::QueryMode;

/// Maximum number of concurrent PostgreSQL connections for payments.
pub const PAYMENT_POOL_SIZE: usize = 10;
/// Maximum number of concurrent PostgreSQL connections for health, products, and orders.
pub const GENERAL_POOL_SIZE: usize = 5;
/// Total deadline for one payment request, including waiting for a pooled connection.
pub const PAYMENT_DEADLINE: Duration = Duration::from_secs(8);
/// Deadline for health, products, and order requests, including pool wait.
pub const GENERAL_QUERY_TIMEOUT: Duration = Duration::from_secs(8);
/// Short bound for cancelling an expired query and rolling back its transaction.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(1);

/// Slow spending-limit check: casting hides `customer_id` from its B-tree index.
pub const SLOW_SPEND_SQL: &str = "SELECT count(*), coalesce(sum(amount_cents), 0)::bigint FROM payments WHERE customer_id::text = $1";
/// Fixed spending-limit check: uses the index on `customer_id` directly.
pub const FIXED_SPEND_SQL: &str =
    "SELECT count(*), coalesce(sum(amount_cents), 0)::bigint FROM payments WHERE customer_id = $1";

const HEALTH_SQL: &str = "SELECT 1";
const PRODUCTS_SQL: &str = "SELECT id, name, price_cents FROM products ORDER BY id";
const CREATE_ORDER_SQL: &str = "\
    INSERT INTO orders (customer_id, product_id, amount_cents) \
    SELECT $1, p.id, p.price_cents FROM products p WHERE p.id = $2 \
    RETURNING id";
const SET_TIMEOUT_SQL: &str = "SELECT set_config('statement_timeout', $1, true)";
const ORDER_FOR_UPDATE_SQL: &str = "\
    SELECT o.customer_id, o.amount_cents, \
           EXISTS(SELECT 1 FROM payments p WHERE p.order_id = o.id) \
    FROM orders o \
    WHERE o.id = $1 \
    FOR UPDATE";
const INSERT_PAYMENT_SQL: &str = "\
    INSERT INTO payments (customer_id, order_id, amount_cents) \
    VALUES ($1, $2, $3) \
    RETURNING id";

/// Product row returned by `GET /products`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Product {
    pub id: i64,
    pub name: String,
    pub price_cents: i64,
}

/// Failures returned by database operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    TimedOut,
    OrderNotFound,
    AlreadyPaid,
    UnknownReference,
    Database(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => write!(f, "payment timed out"),
            Self::OrderNotFound => write!(f, "order not found"),
            Self::AlreadyPaid => write!(f, "order already paid"),
            Self::UnknownReference => write!(f, "unknown customer or product"),
            Self::Database(detail) => write!(f, "database error: {detail}"),
        }
    }
}

impl std::error::Error for StoreError {}

/// PostgreSQL-backed shop data store with separate pools for payments (10) and general calls (5).
#[derive(Clone)]
pub struct Store {
    payment_pool: Pool,
    general_pool: Pool,
    query_mode: QueryMode,
}

impl Store {
    /// Builds the payment and general connection pools without opening connections eagerly.
    pub fn new(db_conn: &str, query_mode: QueryMode) -> Result<Self, StoreError> {
        let pg_config = PgConfig::from_str(db_conn)
            .map_err(|err| StoreError::Database(format!("invalid connection string: {err}")))?;
        let payment_pool = build_pool(&pg_config, PAYMENT_POOL_SIZE, None)?;
        let general_pool = build_pool(&pg_config, GENERAL_POOL_SIZE, Some(GENERAL_QUERY_TIMEOUT))?;
        Ok(Self {
            payment_pool,
            general_pool,
            query_mode,
        })
    }

    /// Returns the configured spending-limit query mode.
    pub fn query_mode(&self) -> QueryMode {
        self.query_mode
    }

    /// Verifies that the database accepts a simple query.
    pub async fn health(&self) -> Result<(), StoreError> {
        let rows = query_general(&self.general_pool, HEALTH_SQL, &[]).await?;
        if rows.len() == 1 {
            Ok(())
        } else {
            Err(StoreError::Database(format!(
                "health query returned {} rows, expected 1",
                rows.len()
            )))
        }
    }

    /// Lists all shop products sorted by id.
    pub async fn products(&self) -> Result<Vec<Product>, StoreError> {
        let rows = query_general(&self.general_pool, PRODUCTS_SQL, &[]).await?;
        let mut products = Vec::with_capacity(rows.len());
        for row in rows {
            products.push(Product {
                id: row.try_get(0).map_err(map_pg_error)?,
                name: row.try_get(1).map_err(map_pg_error)?,
                price_cents: row.try_get(2).map_err(map_pg_error)?,
            });
        }
        Ok(products)
    }

    /// Inserts a new order for an existing customer and product.
    pub async fn create_order(&self, customer_id: i64, product_id: i64) -> Result<i64, StoreError> {
        let rows = query_general(
            &self.general_pool,
            CREATE_ORDER_SQL,
            &[&customer_id, &product_id],
        )
        .await?;
        let Some(order_row) = rows.into_iter().next() else {
            return Err(StoreError::UnknownReference);
        };
        order_row.try_get(0).map_err(map_pg_error)
    }

    /// Checks prior spend and stores a payment within one shared 8-second deadline.
    pub async fn pay_order(&self, order_id: i64) -> Result<i64, StoreError> {
        let deadline = Instant::now() + PAYMENT_DEADLINE;
        let (mut client, cancel) = acquire_client(&self.payment_pool, deadline).await?;
        let (outcome, conn_state) =
            run_payment(&mut client, order_id, self.query_mode, deadline).await;
        finalize_conn(client, cancel, outcome, conn_state).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnState {
    Reusable,
    Discard,
}

fn build_pool(
    pg_config: &PgConfig,
    max_size: usize,
    wait_timeout: Option<Duration>,
) -> Result<Pool, StoreError> {
    let manager_config = ManagerConfig {
        recycling_method: RecyclingMethod::Verified,
    };
    let manager = Manager::from_config(pg_config.clone(), NoTls, manager_config);
    let mut builder = Pool::builder(manager).max_size(max_size);
    if let Some(wait) = wait_timeout {
        builder = builder.runtime(Runtime::Tokio1).wait_timeout(Some(wait));
    }
    builder
        .build()
        .map_err(|err| StoreError::Database(format!("pool build failed: {err}")))
}

async fn acquire_client(
    pool: &Pool,
    deadline: Instant,
) -> Result<(Object, CancelToken), StoreError> {
    let client = timeout_at(deadline, pool.get())
        .await
        .map_err(|_| StoreError::TimedOut)?
        .map_err(map_pool_error)?;
    let cancel = client.cancel_token();
    Ok((client, cancel))
}

async fn query_general(
    pool: &Pool,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Vec<Row>, StoreError> {
    let deadline = Instant::now() + GENERAL_QUERY_TIMEOUT;
    let (client, cancel) = acquire_client(pool, deadline).await?;
    // On timeout, cancel runs before returning 503 so Postgres aborts an in-flight INSERT;
    // a statement already committed before cancel arrives (or a failed cancel) can remain stored.
    let (outcome, conn_state) = run_with_conn_state(
        deadline,
        async { client.query(sql, params).await.map_err(map_pg_error) },
        |err| matches!(err, StoreError::UnknownReference),
    )
    .await;
    finalize_conn(client, cancel, outcome, conn_state).await
}

async fn run_with_conn_state<T>(
    deadline: Instant,
    work: impl Future<Output = Result<T, StoreError>>,
    reusable_error: impl FnOnce(&StoreError) -> bool,
) -> (Result<T, StoreError>, ConnState) {
    match timeout_at(deadline, work).await {
        Ok(Ok(value)) => (Ok(value), ConnState::Reusable),
        Ok(Err(err)) => {
            let state = if reusable_error(&err) {
                ConnState::Reusable
            } else {
                ConnState::Discard
            };
            (Err(err), state)
        }
        Err(_) => (Err(StoreError::TimedOut), ConnState::Discard),
    }
}

async fn cancel_if_discard<T, F>(
    outcome: Result<T, StoreError>,
    conn_state: ConnState,
    on_discard: impl FnOnce() -> F,
) -> Result<T, StoreError>
where
    F: Future<Output = ()>,
{
    if conn_state == ConnState::Discard {
        on_discard().await;
    }
    outcome
}

async fn finalize_conn<T>(
    client: Object,
    cancel: CancelToken,
    outcome: Result<T, StoreError>,
    conn_state: ConnState,
) -> Result<T, StoreError> {
    cancel_if_discard(outcome, conn_state, || async move {
        let _ = timeout(CANCEL_TIMEOUT, cancel.cancel_query(NoTls)).await;
        let _ = Object::take(client);
    })
    .await
}

async fn run_payment(
    client: &mut Client,
    order_id: i64,
    query_mode: QueryMode,
    deadline: Instant,
) -> (Result<i64, StoreError>, ConnState) {
    let tx = match timeout_at(deadline, client.transaction()).await {
        Ok(Ok(tx)) => tx,
        Ok(Err(err)) => return (Err(map_pg_error(err)), ConnState::Discard),
        Err(_) => return (Err(StoreError::TimedOut), ConnState::Discard),
    };

    let Some(ms) = remaining_timeout_ms(deadline, Instant::now()) else {
        return (Err(StoreError::TimedOut), ConnState::Discard);
    };
    let timeout_arg = format!("{ms}ms");
    if let Err(err) = query_one_before(deadline, &tx, SET_TIMEOUT_SQL, &[&timeout_arg]).await {
        return (Err(err), ConnState::Discard);
    }

    let order_row =
        match timeout_at(deadline, tx.query_opt(ORDER_FOR_UPDATE_SQL, &[&order_id])).await {
            Ok(Ok(row)) => row,
            Ok(Err(err)) => return (Err(map_pg_error(err)), ConnState::Discard),
            Err(_) => return (Err(StoreError::TimedOut), ConnState::Discard),
        };
    let Some(row) = order_row else {
        return rollback_refusal(tx, StoreError::OrderNotFound).await;
    };
    let (customer_id, amount_cents, already_paid): (i64, i64, bool) =
        match (row.try_get(0), row.try_get(1), row.try_get(2)) {
            (Ok(c), Ok(a), Ok(p)) => (c, a, p),
            (Err(err), _, _) | (_, Err(err), _) | (_, _, Err(err)) => {
                return (Err(map_pg_error(err)), ConnState::Discard);
            }
        };
    if already_paid {
        return rollback_refusal(tx, StoreError::AlreadyPaid).await;
    }

    let spend_res = match query_mode {
        QueryMode::Slow => {
            let customer_text = customer_id.to_string();
            query_one_before(deadline, &tx, SLOW_SPEND_SQL, &[&customer_text]).await
        }
        QueryMode::Fixed => query_one_before(deadline, &tx, FIXED_SPEND_SQL, &[&customer_id]).await,
    };
    let spend_row = match spend_res {
        Ok(row) => row,
        Err(err) => return (Err(err), ConnState::Discard),
    };
    if let Err(err) = spend_row
        .try_get::<_, i64>(0)
        .and_then(|_| spend_row.try_get::<_, i64>(1))
    {
        return (Err(map_pg_error(err)), ConnState::Discard);
    }

    if remaining_timeout_ms(deadline, Instant::now()).is_none() {
        return (Err(StoreError::TimedOut), ConnState::Discard);
    }
    let payment_row = match query_one_before(
        deadline,
        &tx,
        INSERT_PAYMENT_SQL,
        &[&customer_id, &order_id, &amount_cents],
    )
    .await
    {
        Ok(row) => row,
        Err(err) => return (Err(err), ConnState::Discard),
    };
    let payment_id: i64 = match payment_row.try_get(0) {
        Ok(id) => id,
        Err(err) => return (Err(map_pg_error(err)), ConnState::Discard),
    };

    if remaining_timeout_ms(deadline, Instant::now()).is_none() {
        return (Err(StoreError::TimedOut), ConnState::Discard);
    }
    // If commit hits the deadline, the payment may be stored although 503 is returned.
    match timeout_at(deadline, tx.commit()).await {
        Ok(Ok(())) => (Ok(payment_id), ConnState::Reusable),
        Ok(Err(err)) => (Err(map_pg_error(err)), ConnState::Discard),
        Err(_) => (Err(StoreError::TimedOut), ConnState::Discard),
    }
}

async fn query_one_before(
    deadline: Instant,
    tx: &Transaction<'_>,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Row, StoreError> {
    timeout_at(deadline, tx.query_one(sql, params))
        .await
        .map_err(|_| StoreError::TimedOut)?
        .map_err(map_pg_error)
}

async fn rollback_refusal(
    tx: Transaction<'_>,
    err: StoreError,
) -> (Result<i64, StoreError>, ConnState) {
    let state = if matches!(timeout(CANCEL_TIMEOUT, tx.rollback()).await, Ok(Ok(()))) {
        ConnState::Reusable
    } else {
        ConnState::Discard
    };
    (Err(err), state)
}

/// Returns remaining milliseconds before `deadline`, clamped to at least 1 ms because
/// PostgreSQL treats `statement_timeout = '0ms'` as disabled.
fn remaining_timeout_ms(deadline: Instant, now: Instant) -> Option<u64> {
    if now >= deadline {
        return None;
    }
    let millis = deadline.saturating_duration_since(now).as_millis();
    let clamped = millis.clamp(1, u128::from(u64::MAX));
    u64::try_from(clamped).ok()
}

fn map_sql_state(code: &SqlState) -> Option<StoreError> {
    if *code == SqlState::QUERY_CANCELED {
        Some(StoreError::TimedOut)
    } else if *code == SqlState::UNIQUE_VIOLATION {
        Some(StoreError::AlreadyPaid)
    } else if *code == SqlState::FOREIGN_KEY_VIOLATION {
        Some(StoreError::UnknownReference)
    } else {
        None
    }
}

fn map_pg_error(err: tokio_postgres::Error) -> StoreError {
    if let Some(mapped) = err.code().and_then(map_sql_state) {
        return mapped;
    }
    StoreError::Database(err.to_string())
}

fn map_pool_error(err: PoolError) -> StoreError {
    match err {
        PoolError::Timeout(_) => StoreError::TimedOut,
        PoolError::Backend(inner) => map_pg_error(inner),
        other => StoreError::Database(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spend_sql_differs_only_in_cast() {
        assert_ne!(SLOW_SPEND_SQL, FIXED_SPEND_SQL);
        assert_eq!(SLOW_SPEND_SQL.replace("::text", ""), FIXED_SPEND_SQL);
        assert!(SLOW_SPEND_SQL.contains("customer_id::text = $1"));
        assert!(FIXED_SPEND_SQL.contains("customer_id = $1"));
    }

    #[test]
    fn remaining_timeout_never_emits_zero_ms() {
        let base = Instant::now();
        let deadline = base + Duration::from_secs(8);
        assert_eq!(remaining_timeout_ms(deadline, base), Some(8000));
        assert_eq!(
            remaining_timeout_ms(deadline, deadline - Duration::from_micros(200)),
            Some(1)
        );
        assert_eq!(remaining_timeout_ms(deadline, deadline), None);
        assert_eq!(
            remaining_timeout_ms(deadline, deadline + Duration::from_millis(5)),
            None
        );
    }

    #[test]
    fn builds_separate_payment_and_general_pools() {
        let store = Store::new(
            "host=127.0.0.1 port=55432 user=shop dbname=shop",
            QueryMode::Fixed,
        )
        .unwrap();
        assert_eq!(store.payment_pool.status().max_size, 10);
        assert_eq!(store.general_pool.status().max_size, 5);
        assert_eq!(store.payment_pool.timeouts().wait, None);
        assert_eq!(
            store.general_pool.timeouts().wait,
            Some(GENERAL_QUERY_TIMEOUT)
        );
    }

    #[tokio::test]
    async fn test_run_with_conn_state_marks_timeout_and_errors_for_discard() {
        let now = Instant::now();
        let expired = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
        let is_refusal = |err: &StoreError| matches!(err, StoreError::UnknownReference);

        let timed_out = run_with_conn_state(
            expired,
            std::future::pending::<Result<i64, StoreError>>(),
            is_refusal,
        )
        .await;
        assert_eq!(timed_out, (Err(StoreError::TimedOut), ConnState::Discard));

        let later = now + GENERAL_QUERY_TIMEOUT;
        let completed = run_with_conn_state(later, async { Ok(7_i64) }, is_refusal).await;
        assert_eq!(completed, (Ok(7), ConnState::Reusable));

        let refused = run_with_conn_state(
            later,
            async { Err::<i64, _>(StoreError::UnknownReference) },
            is_refusal,
        )
        .await;
        assert_eq!(
            refused,
            (Err(StoreError::UnknownReference), ConnState::Reusable)
        );

        let db_err = run_with_conn_state(
            later,
            async { Err::<i64, _>(StoreError::Database("boom".to_owned())) },
            is_refusal,
        )
        .await;
        assert_eq!(
            db_err,
            (
                Err(StoreError::Database("boom".to_owned())),
                ConnState::Discard
            )
        );
    }

    #[tokio::test]
    async fn test_cancel_if_discard_runs_callback_only_on_discard() {
        let mut cancelled = 0_u32;
        let ok = cancel_if_discard(Ok(42_i64), ConnState::Reusable, || {
            cancelled += 1;
            async {}
        })
        .await;
        assert_eq!(ok, Ok(42));
        assert_eq!(cancelled, 0);

        let err: Result<i64, StoreError> = Err(StoreError::TimedOut);
        let timed_out = cancel_if_discard(err, ConnState::Discard, || {
            cancelled += 1;
            async {}
        })
        .await;
        assert_eq!(timed_out, Err(StoreError::TimedOut));
        assert_eq!(cancelled, 1);
    }

    #[test]
    fn maps_sql_states_to_payment_errors() {
        assert_eq!(
            map_sql_state(&SqlState::QUERY_CANCELED),
            Some(StoreError::TimedOut)
        );
        assert_eq!(
            map_sql_state(&SqlState::UNIQUE_VIOLATION),
            Some(StoreError::AlreadyPaid)
        );
        assert_eq!(
            map_sql_state(&SqlState::FOREIGN_KEY_VIOLATION),
            Some(StoreError::UnknownReference)
        );
        assert_eq!(map_sql_state(&SqlState::SYNTAX_ERROR), None);
    }
}
