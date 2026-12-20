//! The transaction status that a Postgres server reports in `ReadyForQuery`, derived from the
//! command tag of a reply. Replay uses it for every reply it makes up (an `--answer`), so a
//! `BEGIN` that an answer completes opens a transaction as the real server would.

pub(crate) const IDLE: u8 = b'I';
pub(crate) const IN_TX: u8 = b'T';
pub(crate) const FAILED: u8 = b'E';

/// The status after the statement `sql` completed with `tag`, and the tag the server sends.
/// A `COMMIT` in a failed transaction rolls back, so its tag is `ROLLBACK`.
pub(crate) fn after_command(prev: u8, tag: &str, sql: &str) -> (u8, String) {
    let word = tag.split_whitespace().next().unwrap_or_default().to_ascii_uppercase();
    let status = match word.as_str() {
        // BEGIN inside a failed transaction is only a warning, so the status stays.
        "BEGIN" | "START" if prev == FAILED => FAILED,
        "BEGIN" | "START" => IN_TX,
        // ROLLBACK TO a savepoint has the tag ROLLBACK too, and it keeps the transaction open.
        "ROLLBACK" if rolls_back_to_savepoint(sql) => IN_TX,
        "COMMIT" | "END" | "ABORT" | "ROLLBACK" => IDLE,
        _ => prev,
    };
    let tag = if word == "COMMIT" && prev == FAILED { "ROLLBACK" } else { tag };
    (status, tag.to_owned())
}

/// The status after the statement failed: an error in a transaction fails it.
pub(crate) fn after_error(prev: u8) -> u8 {
    if prev == IDLE { IDLE } else { FAILED }
}

fn rolls_back_to_savepoint(sql: &str) -> bool {
    let mut words = sql.split_whitespace().skip(1);
    let mut next = words.next();
    if next.is_some_and(|w| w.eq_ignore_ascii_case("work") || w.eq_ignore_ascii_case("transaction"))
    {
        next = words.next();
    }
    next.is_some_and(|word| word.eq_ignore_ascii_case("to"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_the_server_rules() {
        assert_eq!(after_command(IDLE, "BEGIN", "BEGIN").0, IN_TX);
        assert_eq!(after_command(IDLE, "START TRANSACTION", "start transaction").0, IN_TX);
        assert_eq!(after_command(IN_TX, "COMMIT", "COMMIT").0, IDLE);
        assert_eq!(after_command(IN_TX, "ROLLBACK", "ROLLBACK").0, IDLE);
        assert_eq!(after_command(IN_TX, "SAVEPOINT", "SAVEPOINT s").0, IN_TX);
        assert_eq!(after_command(IN_TX, "RELEASE", "RELEASE s").0, IN_TX);
        assert_eq!(after_command(IN_TX, "ROLLBACK", "ROLLBACK TO SAVEPOINT s").0, IN_TX);
        assert_eq!(after_command(FAILED, "ROLLBACK", "rollback to s").0, IN_TX);
        assert_eq!(after_command(IDLE, "SELECT 1", "SELECT 1").0, IDLE);
        assert_eq!(after_command(FAILED, "BEGIN", "BEGIN").0, FAILED);
        assert_eq!(after_command(FAILED, "COMMIT", "COMMIT"), (IDLE, "ROLLBACK".to_owned()));
        assert_eq!(
            (after_error(IN_TX), after_error(IDLE), after_error(FAILED)),
            (FAILED, IDLE, FAILED)
        );
    }
}
