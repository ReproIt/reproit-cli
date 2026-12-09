//! The deadlines that a database server keeps for a session (decision 303).
//! A statement with no end at a crash or a cancel waited for a lock, as seeded
//! replay holds it (decision 240). The server ends such a wait at the first
//! deadline that the session set, with an error of its own. In replay the
//! server does not run that statement, so the SDK ends it at the same
//! deadline with the same error.
//!
//! A server default is not a deadline here: a recorded wait under it ends at
//! the crash first, and a wait past it shows that it did not hold (a metadata
//! lock, or another global value).

use std::collections::BTreeMap;

use reproit_record::{Call, Capture, Effect, System};
use serde::{Deserialize, Serialize};

/// Seeded replay: the statements of the target with no end, as the JSON of
/// `Held`. The SDK does not send them to the seeded server.
pub const ENV_SEEDED_HELD: &str = "REPROIT_SEEDED_HELD";

/// The statements of a crash or cancel target that had no end (decision
/// 303). The SDK holds each one until a deadline of its session ends it. A
/// MongoDB command that no lock holds, such as `abortTransaction`, is held
/// here too, and only a client timeout ends it (decision 328).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Held {
    pub operation: String,
    pub statements: Vec<String>,
}

impl Held {
    pub fn of(capture: &Capture) -> Option<Held> {
        let missing = |e: &Effect| e.waited_ms().and(held_text(&e.call)).map(str::to_owned);
        let statements: Vec<String> = capture.target.effects.iter().filter_map(missing).collect();
        let operation = capture.target.id.to_string();
        (!statements.is_empty()).then_some(Held {
            operation,
            statements,
        })
    }

    /// True for a held statement of the target. A retry is held too: in
    /// production the lock was still there.
    pub fn holds(&self, operation: &str, call: &Call) -> bool {
        let held = |sql: &str| self.statements.iter().any(|held| held == sql);
        operation == self.operation && held_text(call).is_some_and(held)
    }
}

/// The SQL text of a Postgres or MySQL call, or the statement of a MongoDB
/// command that no lock of the seeded server holds.
fn held_text(call: &Call) -> Option<&str> {
    match call.statement()? {
        (System::Postgres | System::Mysql, sql, _) => Some(sql),
        (System::Mongodb, text, _) if !crate::seed::locks_hold(text) => Some(text),
        _ => None,
    }
}

/// A server setting that ends a statement that waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Setting {
    /// Postgres, any statement.
    StatementTimeout,
    /// Postgres, a statement that waits for a lock.
    LockTimeout,
    /// MySQL, a row lock of a write or a locking read.
    InnodbLockWaitTimeout,
    /// MySQL, a metadata lock (`LOCK TABLES`, DDL).
    LockWaitTimeout,
    /// MySQL, a `SELECT`.
    MaxExecutionTime,
}

impl Setting {
    fn named(system: System, name: &str) -> Option<Setting> {
        Some(match (system, name) {
            (System::Postgres, "statement_timeout") => Setting::StatementTimeout,
            (System::Postgres, "lock_timeout") => Setting::LockTimeout,
            (System::Mysql, "innodb_lock_wait_timeout") => Setting::InnodbLockWaitTimeout,
            (System::Mysql, "lock_wait_timeout") => Setting::LockWaitTimeout,
            (System::Mysql, "max_execution_time") => Setting::MaxExecutionTime,
            _ => return None,
        })
    }

    /// The value in milliseconds, in the unit of the setting. 0 turns the
    /// deadline off, as on the server.
    fn millis(self, value: &str) -> Option<u64> {
        match self {
            Setting::InnodbLockWaitTimeout | Setting::LockWaitTimeout => {
                value.parse::<u64>().ok()?.checked_mul(1_000)
            }
            _ => postgres_millis(value),
        }
    }

    /// The error that the server gives when this deadline ends a statement.
    fn expired(self, ms: u64) -> Expired {
        let (number, code, message) = match self {
            Setting::StatementTimeout => (
                None,
                "57014",
                "canceling statement due to statement timeout",
            ),
            Setting::LockTimeout => (None, "55P03", "canceling statement due to lock timeout"),
            Setting::InnodbLockWaitTimeout | Setting::LockWaitTimeout => (
                Some(1205),
                "ER_LOCK_WAIT_TIMEOUT",
                "Lock wait timeout exceeded; try restarting transaction",
            ),
            Setting::MaxExecutionTime => (
                Some(3024),
                "ER_QUERY_TIMEOUT",
                "Query execution was interrupted, maximum statement execution time exceeded",
            ),
        };
        // The `code` of a Postgres error is its SQLSTATE. MySQL gives `HY000` for both.
        let sqlstate = if number.is_some() { "HY000" } else { code };
        Expired {
            ms,
            sqlstate,
            number,
            code,
            message,
        }
    }
}

/// A Postgres time value: a number of milliseconds, or a number with one
/// of the units of Postgres.
fn postgres_millis(value: &str) -> Option<u64> {
    let split = value.find(|c: char| !c.is_ascii_digit() && c != '.');
    let (number, unit) = value.split_at(split.unwrap_or(value.len()));
    let unit_us: u64 = match unit.trim() {
        "" | "ms" => 1_000,
        "us" => 1,
        "s" => 1_000_000,
        "min" => 60_000_000,
        "h" => 3_600_000_000,
        "d" => 86_400_000_000,
        _ => return None,
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let fraction = &fraction[..fraction.len().min(6)];
    let scale = 10u64.pow(u32::try_from(fraction.len()).ok()?);
    let empty = fraction.is_empty().then_some(0);
    let part = fraction.parse::<u64>().ok().or(empty)?;
    let us = whole.parse::<u64>().ok()?.checked_mul(unit_us)?;
    let us = us.checked_add(part.checked_mul(unit_us)? / scale)?;
    // Postgres rounds to its unit of milliseconds.
    Some(us.saturating_add(500) / 1_000)
}

/// The error of a deadline that ended a statement, for each driver to build
/// in its own shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Expired {
    pub ms: u64,
    /// The SQLSTATE code.
    pub sqlstate: &'static str,
    /// The MySQL error number.
    pub number: Option<u16>,
    /// The `code` of the Node.js drivers: the SQLSTATE for `pg`, the error
    /// name for `mysql2`.
    pub code: &'static str,
    pub message: &'static str,
}

/// The deadlines of one session. `transaction` holds the Postgres `SET LOCAL`
/// values, which end with the transaction.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Session {
    #[serde(default)]
    session: BTreeMap<Setting, u64>,
    #[serde(default)]
    transaction: BTreeMap<Setting, u64>,
}

/// Statements that `Session::after` reads. Any other leaves the session as
/// it is, so a hook asks only for these.
pub fn changes_session(sql: &str) -> bool {
    let mut words = sql.trim_start().split(|c: char| !c.is_ascii_alphabetic());
    let first = words.next().unwrap_or_default().to_ascii_lowercase();
    ["set", "reset", "commit", "rollback", "end", "abort"].contains(&first.as_str())
}

impl Session {
    pub fn after(&mut self, system: System, sql: &str) {
        let words = words(sql);
        let word = |at: usize| words.get(at).map_or("", String::as_str);
        match word(0) {
            "commit" | "end" | "abort" => self.transaction.clear(),
            // ROLLBACK TO SAVEPOINT keeps the transaction.
            "rollback" if !words.iter().any(|w| w == "to") => self.transaction.clear(),
            "reset" if word(1) == "all" => *self = Session::default(),
            "reset" => {
                if let Some(setting) = Setting::named(system, word(1)) {
                    self.session.remove(&setting);
                    self.transaction.remove(&setting);
                }
            }
            "set" => self.set(system, &words[1..]),
            _ => {}
        }
    }

    /// `SET` with its assignments: Postgres has one, MySQL a list.
    fn set(&mut self, system: System, words: &[String]) {
        for assignment in words.split(|w| w == ",") {
            let mut rest = assignment;
            let scope = rest.first().map(String::as_str);
            let local = system == System::Postgres && scope == Some("local");
            match scope {
                Some("session" | "local") => rest = &rest[1..],
                // A global value holds for later sessions only.
                Some("global" | "persist" | "persist_only") => continue,
                _ => {}
            }
            let [name, op, value, ..] = rest else {
                continue;
            };
            let name = name.trim_start_matches("@@").trim_start_matches("session.");
            let assigns = matches!(op.as_str(), "=" | "to" | ":=");
            let Some(setting) = Setting::named(system, name).filter(|_| assigns) else {
                continue;
            };
            let map = if local {
                &mut self.transaction
            } else {
                &mut self.session
            };
            match setting.millis(value).filter(|ms| *ms > 0) {
                Some(ms) => map.insert(setting, ms),
                // DEFAULT, 0, or a value that does not parse: no deadline,
                // so replay never ends a wait early by mistake.
                None => map.remove(&setting),
            };
        }
    }

    /// The first deadline of this session that ends `sql` when it waits.
    pub fn deadline(&self, system: System, sql: &str) -> Option<Expired> {
        let words = words(sql);
        let verb = words.first().map_or("", String::as_str);
        let select = matches!(verb, "select" | "with");
        let locking = select && words.iter().any(|w| matches!(w.as_str(), "for" | "lock"));
        let row_write = matches!(verb, "insert" | "update" | "delete" | "replace") || locking;
        let applies = |setting: &Setting| match setting {
            Setting::StatementTimeout | Setting::LockTimeout | Setting::LockWaitTimeout => true,
            Setting::InnodbLockWaitTimeout => row_write,
            Setting::MaxExecutionTime => select,
        };
        // A `SET LOCAL` value holds over the session value until the transaction ends.
        let mut set = self.session.clone();
        set.extend(&self.transaction);
        let postgres = |s: &Setting| matches!(s, Setting::StatementTimeout | Setting::LockTimeout);
        let ours = |s: &Setting| postgres(s) == (system == System::Postgres);
        let found = set.into_iter().filter(|(s, _)| ours(s) && applies(s));
        let hint = (system == System::Mysql && select).then(|| execution_hint(sql));
        let hint = hint.flatten().map(|ms| (Setting::MaxExecutionTime, ms));
        let first = found.chain(hint).min_by_key(|(_, ms)| *ms)?;
        Some(first.0.expired(first.1))
    }
}

/// The MySQL optimizer hint `/*+ MAX_EXECUTION_TIME(ms) */` of a `SELECT`.
fn execution_hint(sql: &str) -> Option<u64> {
    let lower = sql.to_ascii_lowercase();
    let hints = &lower[lower.find("/*+")?..];
    let hints = &hints[..hints.find("*/")?];
    let at = hints.find("max_execution_time(")? + "max_execution_time(".len();
    let ms = hints[at..].split(')').next()?.trim().parse::<u64>().ok()?;
    (ms > 0).then_some(ms)
}

/// The lowercase words of `sql`, with `=`, `:=`, and `,` as words, and a
/// quoted value without its quotes. Comments are left out.
fn words(sql: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' | '`' => words.push(chars.by_ref().take_while(|q| *q != c).collect()),
            '/' if chars.peek() == Some(&'*') => {
                let mut last = ' ';
                let closes = |&n: &char| std::mem::replace(&mut last, n) == '*' && n == '/';
                chars.by_ref().find(closes);
            }
            '-' if chars.peek() == Some(&'-') => {
                chars.by_ref().find(|c| *c == '\n');
            }
            '=' | ',' => words.push(c.to_string()),
            ':' if chars.peek() == Some(&'=') => {
                chars.next();
                words.push(":=".into());
            }
            c if c.is_alphanumeric() || matches!(c, '_' | '@' | '.') => {
                let mut word = c.to_ascii_lowercase().to_string();
                while let Some(next) = chars.next_if(|n| n.is_alphanumeric() || "_@.".contains(*n))
                {
                    word.push(next.to_ascii_lowercase());
                }
                words.push(word);
            }
            _ => {}
        }
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(system: System, statements: &[&str]) -> Session {
        let mut session = Session::default();
        for sql in statements {
            assert!(changes_session(sql), "{sql}");
            session.after(system, sql);
        }
        session
    }

    fn deadline(session: &Session, system: System, sql: &str) -> Option<(u64, &'static str)> {
        session.deadline(system, sql).map(|e| (e.ms, e.sqlstate))
    }

    #[test]
    fn postgres_reads_each_unit_and_the_first_deadline_ends_the_statement() {
        let pg = System::Postgres;
        let insert = "INSERT INTO customers (email) VALUES ($1)";
        for (value, ms) in [
            ("3000", 3_000),
            ("'3s'", 3_000),
            ("'1.5s'", 1_500),
            ("'250ms'", 250),
            ("'1min'", 60_000),
            ("'2000us'", 2),
        ] {
            let session = after(pg, &[&format!("SET statement_timeout = {value}")]);
            assert_eq!(
                deadline(&session, pg, insert),
                Some((ms, "57014")),
                "{value}"
            );
        }
        let both = after(
            pg,
            &["SET statement_timeout TO '5s'", "set lock_timeout = '1s'"],
        );
        assert_eq!(deadline(&both, pg, insert), Some((1_000, "55P03")));
        let reset = after(pg, &["SET lock_timeout = '1s'", "RESET lock_timeout"]);
        assert_eq!(deadline(&reset, pg, insert), None);
        for off in [
            "SET lock_timeout = 0",
            "SET lock_timeout TO DEFAULT",
            "SET lock_timeout = 'x'",
        ] {
            let session = after(pg, &["SET lock_timeout = '1s'", off]);
            assert_eq!(deadline(&session, pg, insert), None, "{off}");
        }
        // A MySQL name means nothing to Postgres.
        assert_eq!(
            deadline(
                &after(pg, &["SET innodb_lock_wait_timeout = 1"]),
                pg,
                insert
            ),
            None
        );
    }

    #[test]
    fn a_postgres_local_value_ends_with_its_transaction() {
        let pg = System::Postgres;
        let mut session = after(
            pg,
            &[
                "SET statement_timeout = '9s'",
                "SET LOCAL statement_timeout = '1s'",
            ],
        );
        assert_eq!(deadline(&session, pg, "SELECT 1"), Some((1_000, "57014")));
        session.after(pg, "ROLLBACK TO SAVEPOINT _sqlx_savepoint_1");
        assert_eq!(deadline(&session, pg, "SELECT 1"), Some((1_000, "57014")));
        session.after(pg, "COMMIT");
        assert_eq!(deadline(&session, pg, "SELECT 1"), Some((9_000, "57014")));
    }

    #[test]
    fn mysql_reads_session_lists_and_each_deadline_ends_its_statements() {
        let my = System::Mysql;
        let session = after(my, &["SET SESSION innodb_lock_wait_timeout = 1"]);
        let insert = "INSERT INTO customers (email) VALUES (?)";
        let expired = session.deadline(my, insert).unwrap();
        assert_eq!(
            (expired.ms, expired.number, expired.code),
            (1_000, Some(1205), "ER_LOCK_WAIT_TIMEOUT")
        );
        // A row lock does not hold a plain read.
        assert_eq!(deadline(&session, my, "SELECT * FROM customers"), None);
        assert_eq!(
            deadline(&session, my, "SELECT * FROM customers FOR UPDATE"),
            Some((1_000, "HY000"))
        );
        let list = after(
            my,
            &["SET @@session.lock_wait_timeout = 3, max_execution_time = 500"],
        );
        assert_eq!(deadline(&list, my, insert), Some((3_000, "HY000")));
        let read = list.deadline(my, "SELECT id FROM customers").unwrap();
        assert_eq!((read.ms, read.number), (500, Some(3024)));
        let global = after(my, &["SET GLOBAL innodb_lock_wait_timeout = 1"]);
        assert_eq!(deadline(&global, my, insert), None);
        let hinted = Session::default();
        let sql = "SELECT /*+ MAX_EXECUTION_TIME(200) */ id FROM customers";
        assert_eq!(
            hinted.deadline(my, sql).map(|e| (e.ms, e.number)),
            Some((200, Some(3024)))
        );
    }

    #[test]
    fn other_statements_do_not_change_a_session() {
        for sql in [
            "SELECT 1",
            "INSERT INTO settings VALUES (1)",
            "  update t set a = 1",
        ] {
            assert!(!changes_session(sql), "{sql}");
        }
        let mut session = after(System::Postgres, &["SET lock_timeout = '1s'"]);
        let before = session.clone();
        session.after(System::Postgres, "SET search_path = public");
        assert_eq!(session, before);
    }

    /// Trial 52: an `abortTransaction` waited at the crash. No lock of the
    /// seeded server holds it, so the SDK holds it, also when the fix sends
    /// it again. A write that a lock holds runs on the seeded server.
    #[test]
    fn the_sdk_holds_a_mongodb_command_that_no_lock_holds() {
        let mongo = |op: &str| Call::Database {
            system: System::Mongodb,
            sql: serde_json::json!({"collection": null, "db": "admin", "op": op}).to_string(),
            params: vec![serde_json::json!({ op: 1 })],
        };
        let pending = |call: Call| {
            let mut effect = Effect::unkeyed(0, call, serde_json::Value::Null, None);
            effect.end = reproit_record::End::Missing { waited_ms: 3_000 };
            effect
        };
        let effects = vec![pending(mongo("insert")), pending(mongo("abortTransaction"))];
        let input = crate::test_support::http_input("POST", "/x", serde_json::Value::Null);
        let capture = crate::test_support::capture_with(input, effects, serde_json::Value::Null);
        let held = Held::of(&capture).unwrap();
        assert_eq!(held.statements.len(), 1, "{held:?}");
        let operation = capture.target.id.as_str();
        assert!(held.holds(operation, &mongo("abortTransaction")));
        assert!(!held.holds(operation, &mongo("insert")));
        assert!(!held.holds("h0", &mongo("abortTransaction")));
    }
}
