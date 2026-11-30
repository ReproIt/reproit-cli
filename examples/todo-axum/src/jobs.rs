use std::error::Error;
use std::time::Duration;

use redis::aio::MultiplexedConnection;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::cache;
use crate::db;
use crate::mail::Mailer;

/// Wire format of a queued job. The tag and field names match what the
/// TypeScript example and the acceptance script expect.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Job {
    TodoCreated { todo_id: i64, user_id: i64 },
}

// A failed Redis read waits before retrying so an outage does not spin the CPU.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// Runs forever. A job that fails is logged and dropped; it is not retried.
pub async fn run(pool: PgPool, mut conn: MultiplexedConnection, mailer: Mailer) {
    loop {
        match cache::next_job(&mut conn).await {
            Ok(Some(payload)) => {
                if let Err(err) = handle(&pool, &mailer, &payload).await {
                    eprintln!("job failed: {err}");
                }
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!("job queue read failed: {err}");
                tokio::time::sleep(RETRY_DELAY).await;
            }
        }
    }
}

async fn handle(
    pool: &PgPool,
    mailer: &Mailer,
    payload: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    match serde_json::from_str::<Job>(payload)? {
        Job::TodoCreated { todo_id, user_id } => {
            let notice = db::todo_notice(pool, todo_id, user_id)
                .await?
                .ok_or("todo_created refers to a todo that does not exist")?;
            mailer.send_new_todo(&notice.email, &notice.title).await?;
        }
    }
    Ok(())
}
