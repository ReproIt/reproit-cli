//! The golden-flow app. `REPROIT_E2E_FIXED` at compile time turns on the fix.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use redis::AsyncCommands;
use reproit::ReproitLayer;
use serde_json::{Value, json};

struct App {
    pg: tokio_postgres::Client,
    redis: redis::aio::MultiplexedConnection,
    http: reqwest::Client,
    mock: String,
}

const FIXED: bool = option_env!("REPROIT_E2E_FIXED").is_some();

async fn order(State(app): State<Arc<App>>, Path(id): Path<i32>) -> Json<Value> {
    let at = reproit::time::now();
    let request_id = reproit::uuid::new_v4();
    let sql = reproit::tag_sql("SELECT id, item, price_cents FROM orders WHERE id = $1");
    let row = app.pg.query_one(&sql, &[&id]).await.unwrap();
    let price: Option<i32> = row.get(2);
    let discount: Option<String> = app.redis.clone().get(format!("discount:{id}")).await.unwrap();
    let mut rates = app.http.get(format!("{}/rates", app.mock));
    if let Some((name, op)) = reproit::op_header() {
        rates = rates.header(name, op);
    }
    let rate: Value = rates.send().await.unwrap().json().await.unwrap();
    // The bug comes last, so the recorded calls are the same before and after the fix.
    let cents = if FIXED { price.unwrap_or(0) } else { price.expect("price_cents is NULL") };
    let item: String = row.get(1);
    Json(json!({
        "id": id, "item": item, "price_cents": cents, "discount": discount,
        "rate": rate["rate"], "request_id": request_id, "at": format!("{at:?}"),
    }))
}

/// The buggy build hangs after its query, so the test can kill the process with the request
/// open. It writes `crash.pid` in its working directory to say that the query is done.
async fn crash(State(app): State<Arc<App>>, Path(id): Path<i32>) -> Json<Value> {
    let sql = reproit::tag_sql("SELECT item FROM orders WHERE id = $1");
    let item: String = app.pg.query_one(&sql, &[&id]).await.unwrap().get(0);
    if !FIXED {
        std::fs::write("crash.pid", std::process::id().to_string()).unwrap();
        std::future::pending::<()>().await;
    }
    Json(json!({ "id": id, "item": item }))
}

/// For authored captures: Redis and the mock, no Postgres. A missing discount panics until the
/// fix.
async fn discount(State(app): State<Arc<App>>, Path(id): Path<i32>) -> Json<Value> {
    let discount: Option<String> = app.redis.clone().get(format!("discount:{id}")).await.unwrap();
    let rate = app.http.get(format!("{}/rates", app.mock)).send().await.unwrap();
    let rate: Value = rate.json().await.unwrap();
    let percent = if FIXED { discount.unwrap_or_default() } else { discount.expect("no discount") };
    Json(json!({ "id": id, "percent": percent, "rate": rate["rate"] }))
}

#[tokio::main]
async fn main() {
    let var = |name: &str| std::env::var(name).unwrap();
    let (pg, conn) =
        tokio_postgres::connect(&var("DATABASE_URL"), tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(conn);
    let redis = redis::Client::open(var("REDIS_URL")).unwrap();
    // reqwest honors HTTP_PROXY from the environment, loopback targets included.
    let app = App {
        pg,
        redis: redis.get_multiplexed_async_connection().await.unwrap(),
        http: reqwest::Client::new(),
        mock: var("MOCK_URL"),
    };
    let router = Router::new()
        .route("/orders/{id}", get(order))
        .route("/crash/{id}", get(crash))
        .route("/discount/{id}", get(discount))
        .with_state(Arc::new(app))
        .layer(ReproitLayer::from_env());
    let listener =
        tokio::net::TcpListener::bind(("127.0.0.1", var("PORT").parse().unwrap())).await.unwrap();
    axum::serve(listener, router).await.unwrap();
}
