//! The app of the README quickstart: `POST /price` applies a coupon to an
//! amount. One coupon in the database has no discount, and the route
//! assumes that every coupon has one.

use std::error::Error;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use reproit::sqlx::{PgPool, query_as, raw_sql};
use serde::Deserialize;
use serde_json::{Value, json};
use tower_http::catch_panic::CatchPanicLayer;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS coupons (code TEXT PRIMARY KEY, discount INTEGER);
INSERT INTO coupons (code, discount) VALUES ('SAVE10', 10), ('LEGACY', NULL)
ON CONFLICT (code) DO NOTHING;
";

#[derive(Deserialize)]
struct PriceRequest {
    code: String,
    amount: i64,
}

/// The `LEGACY` coupon has a NULL discount.
#[derive(Deserialize)]
struct Coupon {
    discount: Option<i64>,
}

async fn price(
    State(db): State<PgPool>,
    Json(body): Json<PriceRequest>,
) -> Result<Json<Value>, StatusCode> {
    let coupon: Option<Coupon> = query_as("SELECT discount FROM coupons WHERE code = $1")
        .bind(&body.code)
        .fetch_optional(&db)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let coupon = coupon.ok_or(StatusCode::NOT_FOUND)?;
    let discount = coupon.discount.unwrap(); // the planted bug
    let price = body.amount - body.amount * discount / 100;
    Ok(Json(json!({ "price": price })))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    reproit::init!();
    let db = PgPool::connect(&reproit::env::var("DATABASE_URL")?).await?;
    raw_sql(SCHEMA).execute(&db).await?;
    let app = Router::new()
        .route("/price", post(price))
        // A panic in the handler becomes a 500 instead of a dropped connection.
        .layer(CatchPanicLayer::new())
        .layer(reproit::Layer::new())
        .with_state(db);
    // Stops on SIGTERM or Ctrl-C and drains the capture uploads.
    reproit::serve(("127.0.0.1", 8080), app).await?;
    Ok(())
}
