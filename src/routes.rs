use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::config::QueryMode;
use crate::store::{Store, StoreError};

#[derive(Serialize)]
struct HealthBody {
    status: &'static str,
}

#[derive(Serialize)]
struct ModeBody {
    query: QueryMode,
}

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
}

#[derive(Deserialize)]
struct CreateOrderRequest {
    customer_id: i64,
    product_id: i64,
}

#[derive(Serialize)]
struct OrderBody {
    order_id: i64,
}

#[derive(Deserialize)]
struct CreatePaymentRequest {
    order_id: i64,
}

#[derive(Serialize)]
struct PaymentBody {
    payment_id: i64,
}

/// Builds the HTTP router for the demo shop API.
pub fn router(store: Store) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/mode", get(mode))
        .route("/products", get(products))
        .route("/orders", post(create_order))
        .route("/payments", post(create_payment))
        .with_state(store)
}

async fn health(State(store): State<Store>) -> Response {
    match store.health().await {
        Ok(()) => (StatusCode::OK, Json(HealthBody { status: "ok" })).into_response(),
        Err(err) => {
            eprintln!("health check failed: {err}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorBody {
                    error: "database_unavailable",
                }),
            )
                .into_response()
        }
    }
}

async fn mode(State(store): State<Store>) -> Json<ModeBody> {
    Json(ModeBody {
        query: store.query_mode(),
    })
}

async fn products(State(store): State<Store>) -> Response {
    match store.products().await {
        Ok(items) => (StatusCode::OK, Json(items)).into_response(),
        Err(err) => store_error_response(&err),
    }
}

async fn create_order(
    State(store): State<Store>,
    Json(body): Json<CreateOrderRequest>,
) -> Response {
    match store.create_order(body.customer_id, body.product_id).await {
        Ok(order_id) => (StatusCode::CREATED, Json(OrderBody { order_id })).into_response(),
        Err(err) => store_error_response(&err),
    }
}

async fn create_payment(
    State(store): State<Store>,
    Json(body): Json<CreatePaymentRequest>,
) -> Response {
    match store.pay_order(body.order_id).await {
        Ok(payment_id) => (StatusCode::CREATED, Json(PaymentBody { payment_id })).into_response(),
        Err(err) => store_error_response(&err),
    }
}

fn error_status_and_code(err: &StoreError) -> (StatusCode, &'static str) {
    match err {
        StoreError::TimedOut => (StatusCode::SERVICE_UNAVAILABLE, "payment_timed_out"),
        StoreError::OrderNotFound => (StatusCode::NOT_FOUND, "order_not_found"),
        StoreError::AlreadyPaid => (StatusCode::CONFLICT, "order_already_paid"),
        StoreError::UnknownReference => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown_customer_or_product",
        ),
        StoreError::Database(_) => (StatusCode::INTERNAL_SERVER_ERROR, "database_error"),
    }
}

fn store_error_response(err: &StoreError) -> Response {
    let (status, error) = error_status_and_code(err);
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        eprintln!("{err}");
    }
    (status, Json(ErrorBody { error })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_store_errors_to_contract_status_codes() {
        assert_eq!(
            error_status_and_code(&StoreError::TimedOut),
            (StatusCode::SERVICE_UNAVAILABLE, "payment_timed_out")
        );
        assert_eq!(
            error_status_and_code(&StoreError::OrderNotFound),
            (StatusCode::NOT_FOUND, "order_not_found")
        );
        assert_eq!(
            error_status_and_code(&StoreError::AlreadyPaid),
            (StatusCode::CONFLICT, "order_already_paid")
        );
        assert_eq!(
            error_status_and_code(&StoreError::UnknownReference),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "unknown_customer_or_product"
            )
        );
    }
}
