use reproit::redis::{Connection, Error, cmd};

pub const SESSION_TTL_SECS: i64 = 3600;
const JOB_QUEUE: &str = "jobs";
pub const SUMMARY_KEY: &str = "summary";
const SUMMARY_TTL_SECS: i64 = 60;
// The worker blocks on BRPOP, so it gets its own connection. A blocking
// command on a shared multiplexed connection would stall every request.
const BRPOP_TIMEOUT_SECS: i64 = 1;

fn session_key(session_id: &str) -> String {
    format!("session:{session_id}")
}

pub async fn create_session(
    conn: &mut Connection,
    session_id: &str,
    user_id: i64,
) -> Result<(), Error> {
    cmd("SET")
        .arg(session_key(session_id))
        .arg(user_id)
        .arg("EX")
        .arg(SESSION_TTL_SECS)
        .execute(conn)
        .await
}

pub async fn session_user(
    conn: &mut Connection,
    session_id: &str,
) -> Result<Option<String>, Error> {
    cmd("GET").arg(session_key(session_id)).query(conn).await
}

pub async fn delete_session(conn: &mut Connection, session_id: &str) -> Result<(), Error> {
    delete(conn, &session_key(session_id)).await
}

pub async fn delete(conn: &mut Connection, key: &str) -> Result<(), Error> {
    cmd("DEL").arg(key).execute(conn).await
}

/// The cached stock summary as JSON. `None` is a miss.
pub async fn summary(conn: &mut Connection) -> Result<Option<String>, Error> {
    cmd("GET").arg(SUMMARY_KEY).query(conn).await
}

pub async fn set_summary(conn: &mut Connection, json: &str) -> Result<(), Error> {
    cmd("SET")
        .arg(SUMMARY_KEY)
        .arg(json)
        .arg("EX")
        .arg(SUMMARY_TTL_SECS)
        .execute(conn)
        .await
}

pub async fn enqueue_job(conn: &mut Connection, payload: &str) -> Result<(), Error> {
    cmd("LPUSH").arg(JOB_QUEUE).arg(payload).execute(conn).await
}

/// Waits up to one second for a job. `None` means the wait timed out.
pub async fn next_job(conn: &mut Connection) -> Result<Option<String>, Error> {
    let reply: Option<(String, String)> = cmd("BRPOP")
        .arg(JOB_QUEUE)
        .arg(BRPOP_TIMEOUT_SECS)
        .query(conn)
        .await?;
    Ok(reply.map(|(_queue, payload)| payload))
}
