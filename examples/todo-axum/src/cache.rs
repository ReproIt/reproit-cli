use redis::RedisError;
use redis::aio::MultiplexedConnection;

pub const SESSION_TTL_SECS: i64 = 3600;
const JOB_QUEUE: &str = "jobs";
// The worker blocks on BRPOP, so it gets its own connection. A blocking
// command on a shared multiplexed connection would stall every request.
const BRPOP_TIMEOUT_SECS: i64 = 1;

fn session_key(session_id: &str) -> String {
    format!("session:{session_id}")
}

pub async fn create_session(
    conn: &mut MultiplexedConnection,
    session_id: &str,
    user_id: i64,
) -> Result<(), RedisError> {
    redis::cmd("SET")
        .arg(session_key(session_id))
        .arg(user_id)
        .arg("EX")
        .arg(SESSION_TTL_SECS)
        .query_async::<()>(conn)
        .await
}

pub async fn session_user(
    conn: &mut MultiplexedConnection,
    session_id: &str,
) -> Result<Option<String>, RedisError> {
    redis::cmd("GET")
        .arg(session_key(session_id))
        .query_async(conn)
        .await
}

pub async fn delete_session(
    conn: &mut MultiplexedConnection,
    session_id: &str,
) -> Result<(), RedisError> {
    redis::cmd("DEL")
        .arg(session_key(session_id))
        .query_async::<()>(conn)
        .await
}

pub async fn enqueue_job(
    conn: &mut MultiplexedConnection,
    payload: &str,
) -> Result<(), RedisError> {
    redis::cmd("LPUSH")
        .arg(JOB_QUEUE)
        .arg(payload)
        .query_async::<()>(conn)
        .await
}

/// Waits up to one second for a job. `None` means the wait timed out.
pub async fn next_job(conn: &mut MultiplexedConnection) -> Result<Option<String>, RedisError> {
    let reply: Option<(String, String)> = redis::cmd("BRPOP")
        .arg(JOB_QUEUE)
        .arg(BRPOP_TIMEOUT_SECS)
        .query_async(conn)
        .await?;
    Ok(reply.map(|(_queue, payload)| payload))
}
