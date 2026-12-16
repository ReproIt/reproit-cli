//! A minimal axum service wired for Repro It. Without `REPROIT_CONTROL` the layer does nothing.
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use reproit::ReproitLayer;
use serde_json::{Value, json};

type Db = Arc<tokio_postgres::Client>;

async fn order(State(pg): State<Db>, Path(id): Path<i32>) -> Json<Value> {
    // tag_sql adds the op ID as a comment, so replay can answer this query.
    let sql = reproit::tag_sql("SELECT id, total_cents FROM orders WHERE id = $1");
    let Some(row) = pg.query_opt(&sql, &[&id]).await.expect("query failed") else {
        return Json(json!({ "error": "not found" }));
    };
    let total: i32 = row.get(1);
    // assert never panics: production keeps its answer, and Repro It keeps the capture.
    reproit::assert(total >= 0, &format!("order {id} has a negative total"));
    // Outbound calls carry the op header, so the downstream service replays in the same op.
    let mut tax = reqwest::Client::new().get(format!("{}/rates", env("TAX_URL")));
    if let Some((name, op)) = reproit::op_header() {
        tax = tax.header(name, op);
    }
    let rate: Value = tax.send().await.expect("tax call").json().await.expect("tax JSON");
    Json(json!({ "id": row.get::<_, i32>(0), "total_cents": total, "rate": rate["rate"] }))
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

#[tokio::main]
async fn main() {
    let (pg, conn) = tokio_postgres::connect(&env("DATABASE_URL"), tokio_postgres::NoTls)
        .await
        .expect("connect to Postgres");
    tokio::spawn(conn);
    let app = Router::new()
        .route("/orders/{id}", get(order))
        .with_state(Arc::new(pg))
        .layer(ReproitLayer::from_env()); // records each request as one op
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", env("PORT").parse::<u16>().unwrap()))
        .await
        .expect("bind");
    axum::serve(listener, app).await.expect("serve");
}
