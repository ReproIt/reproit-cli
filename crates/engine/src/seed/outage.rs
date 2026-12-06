//! A live call of seeded replay that failed because the temporary server or
//! the way to it failed, not because of the app (decision 183). Such a run
//! proves nothing about the code, so it must never give a code verdict.

use serde_json::Value;

use crate::serve::SeededCall;

/// Node.js system error codes of a connection that failed, and the mysql2 code.
const SOCKET_CODES: &[&str] = &[
    "ECONNRESET",
    "ECONNREFUSED",
    "ECONNABORTED",
    "EPIPE",
    "ETIMEDOUT",
    "EHOSTUNREACH",
    "ENETUNREACH",
    "PROTOCOL_CONNECTION_LOST",
];

/// SQLSTATE classes and codes of a server that cannot serve: connection
/// exception, insufficient resources, system error, and a server shutdown.
const SQLSTATE_PREFIXES: &[&str] = &["08", "53", "58", "57P01", "57P02", "57P03"];

/// Messages that drivers give for a connection that the other side broke.
/// `pg` gives the first with no code. The others are the operating system
/// texts that `sqlx` and the Redis clients show.
const BROKEN_TEXTS: &[&str] = &[
    "connection terminated unexpectedly",
    "socket closed unexpectedly",
    "connection reset by peer",
    "connection refused",
    "broken pipe",
    "lost connection to mysql server",
    "mysql server has gone away",
];

/// The first live call whose error comes from the server or the
/// connection, as a summary and the error text.
pub fn server_failure(calls: &[SeededCall]) -> Option<String> {
    calls.iter().find_map(|call| {
        let error = call.result.get("error")?;
        broken(error).then(|| format!("{}: {}", call.call.summary(), text(error)))
    })
}

fn broken(error: &Value) -> bool {
    let code = error.get("code").and_then(Value::as_str).unwrap_or("");
    let message = text(error).to_ascii_lowercase();
    SOCKET_CODES.contains(&code)
        || (code.len() == 5 && SQLSTATE_PREFIXES.iter().any(|p| code.starts_with(p)))
        || BROKEN_TEXTS.iter().any(|t| message.contains(t))
}

fn text(error: &Value) -> String {
    match (error, error.get("message").and_then(Value::as_str)) {
        (Value::String(text), _) => text.clone(),
        (_, Some(message)) => message.to_owned(),
        _ => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use reproit_record::{Call, OperationId, System};
    use serde_json::json;

    use super::*;

    fn failed(error: Value) -> SeededCall {
        SeededCall {
            operation_id: OperationId::startup(),
            seq: 0,
            call: Call::Database {
                system: System::Postgres,
                sql: "SELECT 1".into(),
                params: Vec::new(),
            },
            result: Value::Object([("error".to_owned(), error)].into_iter().collect()),
        }
    }

    /// Trial 12: the temporary Postgres reset the connection, and the run
    /// was reported as `different_failure`, a verdict about the code.
    #[test]
    fn a_broken_connection_is_a_server_failure_and_an_sql_error_is_not() {
        let reset = json!({"name": "Error", "message": "read ECONNRESET", "code": "ECONNRESET"});
        let found = server_failure(&[failed(reset)]).unwrap();
        assert!(found.contains("read ECONNRESET"), "{found}");
        let ended = json!({"name": "Error", "message": "Connection terminated unexpectedly",
            "code": null});
        assert!(server_failure(&[failed(ended)]).is_some());
        let shutdown = json!({"code": "57P01", "message": "terminating connection"});
        assert!(server_failure(&[failed(shutdown)]).is_some());
        let rust = json!({"code": null,
            "message": "error communicating with database: Connection reset by peer (os error 54)"});
        assert!(server_failure(&[failed(rust)]).is_some());
        // The app's own errors stay code verdicts.
        for error in [
            json!({"code": "23505", "message": "duplicate key value"}),
            json!({"code": "57014", "message": "canceling statement due to statement timeout"}),
            json!("plain text"),
        ] {
            assert_eq!(server_failure(&[failed(error)]), None);
        }
    }
}
