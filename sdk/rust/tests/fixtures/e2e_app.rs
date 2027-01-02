//! The golden-flow app. `REPROIT_E2E_FIXED` at compile time turns on the fix.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use redis::AsyncCommands;
use reproit::ReproitLayer;
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, Executor, PgConnection, PgPool};
use tokio::sync::Mutex;
use tokio_postgres::Statement;
use tokio_postgres::types::ToSql;

struct App {
    pg: tokio_postgres::Client,
    sqlx: PgPool,
    /// Its hooks give each connection to the op that checks it out, so its SQL has no tag.
    held: PgPool,
    redis: redis::aio::MultiplexedConnection,
    /// A small pool. Each connection keeps the statement that its first op prepared.
    pool: [Mutex<Option<(tokio_postgres::Client, Statement)>>; 2],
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

/// Transactions, whose `BEGIN`, savepoints, `COMMIT`, and `ROLLBACK` the driver writes without a
/// tag. `ok` commits. `commit` fails after its commit, `drop` drops an open transaction, `abort`
/// fails on an SQL error, `tokio` drops one of `tokio-postgres`, and `hang` waits for the client
/// to disconnect. `held` is `commit` with untagged SQL, as an ORM writes it.
async fn transaction(
    State(app): State<Arc<App>>,
    Path((kind, id)): Path<(String, i32)>,
) -> Json<i32> {
    let insert = reproit::tag_sql("INSERT INTO marks VALUES ($1)");
    if kind == "tokio" {
        let url = std::env::var("DATABASE_URL").unwrap();
        let (mut pg, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.unwrap();
        tokio::spawn(conn);
        let committed = pg.transaction().await.unwrap();
        committed.execute(&insert, &[&id]).await.unwrap();
        committed.commit().await.unwrap();
        let dropped = pg.transaction().await.unwrap();
        dropped.execute(&insert, &[&id]).await.unwrap();
        panic!("tokio {id}");
    }
    if kind == "held" {
        let mut tx = app.held.begin().await.unwrap();
        sqlx::query("INSERT INTO marks VALUES ($1)").bind(id).execute(&mut *tx).await.unwrap();
        sqlx::query("SELECT pg_sleep(0.02)::text").execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        panic!("held {id}");
    }
    let mut tx = app.sqlx.begin().await.unwrap();
    let mut nested = tx.begin().await.unwrap();
    sqlx::query(&insert).bind(id).execute(&mut *nested).await.unwrap();
    nested.commit().await.unwrap();
    let sql = match kind.as_str() {
        "abort" => "SELECT pg_sleep(0.02)::text, 1 / 0",
        "hang" => "SELECT pg_sleep(0.5)::text",
        _ => "SELECT pg_sleep(0.02)::text",
    };
    sqlx::query(&reproit::tag_sql(sql)).execute(&mut *tx).await.unwrap();
    assert!(kind != "drop", "drop {id}");
    tx.commit().await.unwrap();
    assert!(kind != "commit", "commit {id}");
    Json(id)
}

/// Two statements on a pooled connection. An odd ID fails.
async fn pooled(State(app): State<Arc<App>>, Path(id): Path<i32>) -> Json<i32> {
    let mut slot = app.pool[usize::from(id % 4 < 2)].lock().await;
    let hold = reproit::hold_sql().unwrap_or_default();
    if slot.is_none() {
        let url = std::env::var("DATABASE_URL").unwrap();
        let (pg, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.unwrap();
        tokio::spawn(conn);
        pg.batch_execute(&hold).await.unwrap();
        let statement = pg.prepare("SELECT $1::int4, pg_sleep(0.01)::text").await.unwrap();
        *slot = Some((pg, statement));
    }
    let (pg, statement) = slot.as_ref().unwrap();
    // The hold and the statement go in one write, in this order.
    let params: [&(dyn ToSql + Sync); 1] = [&id];
    let (sent, first) =
        tokio::join!(biased; pg.batch_execute(&hold), pg.query_one(statement, &params));
    sent.unwrap();
    assert_eq!(first.unwrap().get::<_, i32>(0), id);
    pg.query_one(statement, &[&id]).await.unwrap();
    assert!(id % 2 == 0, "pool {id}");
    Json(id)
}

async fn hold(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    if let Some(sql) = reproit::hold_sql() {
        conn.execute(sql.as_str()).await?;
    }
    Ok(())
}

fn held_pool(url: &str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(4)
        .after_connect(|conn, _| Box::pin(hold(conn)))
        .before_acquire(|conn, _| Box::pin(async move { hold(conn).await.map(|()| true) }))
        .connect_lazy(url)
        .unwrap()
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
        sqlx: PgPool::connect_lazy(&var("DATABASE_URL")).unwrap(),
        held: held_pool(&var("DATABASE_URL")),
        redis: redis.get_multiplexed_async_connection().await.unwrap(),
        pool: Default::default(),
        http: reqwest::Client::new(),
        mock: var("MOCK_URL"),
    };
    let router = Router::new()
        .route("/orders/{id}", get(order))
        .route("/crash/{id}", get(crash))
        .route("/discount/{id}", get(discount))
        .route("/tx/{kind}/{id}", get(transaction))
        .route("/pool/{id}", get(pooled))
        .with_state(Arc::new(app))
        .layer(ReproitLayer::from_env());
    let listener =
        tokio::net::TcpListener::bind(("127.0.0.1", var("PORT").parse().unwrap())).await.unwrap();
    axum::serve(listener, router).await.unwrap();
}
