use std::error::Error;
use std::time::Duration;

use reproit::redis::Connection;
use reproit::sqlx::PgPool;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cache;
use crate::db;
use crate::mail::Mailer;

/// The job name in the queue envelope.
pub const TODO_CREATED: &str = "todo_created";

/// Payload of a queued job. The tag and field names match what the
/// TypeScript example and the acceptance script expect.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Job {
    TodoCreated { todo_id: i64, user_id: i64 },
}

// A failed Redis read waits before retrying so an outage does not spin the CPU.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// Registers the handler. The worker and replay both run jobs through it.
pub fn register(pool: PgPool, mailer: Mailer) {
    reproit::job::register(TODO_CREATED, move |payload: Value| {
        let (pool, mailer) = (pool.clone(), mailer.clone());
        async move {
            handle(&pool, &mailer, payload)
                .await
                .map_err(|err| err.to_string())
        }
    });
}

/// Runs forever. A job that fails is logged and dropped; it is not retried.
pub async fn run(mut conn: Connection) {
    loop {
        match cache::next_job(&mut conn).await {
            Ok(Some(message)) => {
                if let Err(err) = reproit::job::dispatch(&message).await {
                    eprintln!("job failed: {err}");
                }
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!("job queue read failed: {err}");
                reproit::time::sleep(RETRY_DELAY).await;
            }
        }
    }
}

async fn handle(
    pool: &PgPool,
    mailer: &Mailer,
    payload: Value,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    match serde_json::from_value::<Job>(payload)? {
        Job::TodoCreated { todo_id, user_id } => {
            let notice = db::todo_notice(pool, todo_id, user_id)
                .await?
                .ok_or("todo_created refers to a todo that does not exist")?;
            mailer.send_new_todo(&notice.email, &notice.title).await?;
        }
    }
    Ok(())
}
