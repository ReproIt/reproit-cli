//! The queue worker of the job golden flow. It takes JSON messages from the Redis list `jobs`
//! of `QUEUE_URL` and exits when the list is empty. `REPROIT_E2E_FIXED` at compile time turns
//! on the fix.

use std::sync::Arc;

use redis::AsyncCommands;
use serde::{Deserialize, Serialize};

const FIXED: bool = option_env!("REPROIT_E2E_FIXED").is_some();

#[derive(Serialize, Deserialize)]
struct Order {
    order: i32,
}

#[derive(Deserialize)]
struct Message {
    id: String,
    payload: Order,
}

struct App {
    pg: tokio_postgres::Client,
    redis: redis::aio::MultiplexedConnection,
}

async fn charge(app: &App, order: i32, message: &str) -> Result<i32, String> {
    let sql = reproit::tag_sql("SELECT price_cents FROM orders WHERE id = $1");
    let row = app.pg.query_one(&sql, &[&order]).await.map_err(|e| e.to_string())?;
    let price: Option<i32> = row.get(0);
    let discount: Option<i32> =
        app.redis.clone().get(format!("discount:{order}")).await.map_err(|e| e.to_string())?;
    // The bug comes last, so the recorded calls are the same before and after the fix.
    let price = if FIXED { Some(price.unwrap_or(0)) } else { price };
    let price = price.ok_or_else(|| format!("message {message}: price_cents is NULL"))?;
    Ok(price - discount.unwrap_or(0))
}

async fn redis_at(var: &str) -> redis::aio::MultiplexedConnection {
    let client = redis::Client::open(std::env::var(var).unwrap()).unwrap();
    client.get_multiplexed_async_connection().await.unwrap()
}

#[tokio::main]
async fn main() {
    let url = std::env::var("DATABASE_URL").unwrap();
    let (pg, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(conn);
    let app = Arc::new(App { pg, redis: redis_at("REDIS_URL").await });
    let job = reproit::job("charge", move |order: Order, meta: reproit::JobMeta| {
        let app = app.clone();
        async move { charge(&app, order.order, &meta["id"]).await }
    });
    // In a replay this runs the recorded job and exits, so the queue is never opened.
    job.replay().await;
    let mut queue = redis_at("QUEUE_URL").await;
    while let Some(text) = queue.lpop::<_, Option<String>>("jobs", None).await.unwrap() {
        let message: Message = serde_json::from_str(&text).unwrap();
        match job.run(message.payload, [("id", message.id.as_str())]).await {
            Ok(cents) => println!("charged {cents}"),
            Err(err) => eprintln!("job failed: {err}"),
        }
    }
}
