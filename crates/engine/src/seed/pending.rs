//! Seeded replay of the calls that were pending at a crash (decisions 240 and 253). A
//! live server would answer them, so each run holds them as they waited in production:
//! a SQL session locks the tables that a statement names, Redis pauses its clients, and
//! MongoDB holds a lock. A timeout of a fix ends the wait, else the app ends as recorded.

use std::collections::BTreeMap;

use reproit_record::{Call, System};
use serde_json::Value;

use super::incomplete::names_table;
use super::{Schema, sql_of, words};

/// The user lock that a MySQL hold takes after its table locks, so the CLI
/// sees when they are granted. A user lock is server-wide, and a shared server
/// holds other runs (decision 349), so its name holds the database.
pub const MYSQL_HELD: &str =
    "SELECT IS_USED_LOCK(CONCAT('reproit_pending_', DATABASE())) IS NOT NULL;";
/// The advisory lock that a Postgres hold takes after its table locks, in this
/// database only: a shared server holds other runs (decision 349).
pub const POSTGRES_HELD: &str = "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' \
    AND granted AND objid = 253 AND pid <> pg_backend_pid() AND database = (SELECT oid FROM \
    pg_database WHERE datname = current_database());";
/// Redis commands that `CLIENT PAUSE WRITE` holds. Any other command is held
/// with `ALL`, so a command that is not listed still waits.
const CACHE_WRITES: &str = "SET SETEX PSETEX SETNX GETSET GETDEL GETEX DEL UNLINK INCR INCRBY \
    DECR DECRBY APPEND EXPIRE PEXPIRE HSET HMSET HSETNX HDEL HINCRBY LPUSH RPUSH LPOP RPOP LMOVE \
    SADD SREM ZADD ZREM ZINCRBY XADD MSET PUBLISH EVAL EVALSHA";
/// Redis commands that wait for state, such as an item in an empty list.
const CACHE_BLOCKING: &str = "BLPOP BRPOP BLMOVE BRPOPLPUSH BLMPOP BZPOPMIN BZPOPMAX BZMPOP WAIT";
/// MongoDB commands that read without a collection lock, so only a global
/// lock holds them, and commands that write.
const MONGODB_READS: &[&str] = &["find", "aggregate", "count", "distinct", "getMore"];
const MONGODB_WRITES: &[&str] = &["insert", "update", "delete", "findAndModify"];

/// How one seeded run holds the pending calls of its target.
#[derive(Debug, Default, PartialEq)]
pub struct Holds {
    /// The script of a SQL session that keeps its locks until it ends.
    pub sql: Option<String>,
    /// The `redis-cli` line that pauses the clients of Redis.
    pub redis: Option<String>,
    /// The `mongosh` script that holds a MongoDB lock.
    pub mongodb: Option<String>,
}

impl Holds {
    /// The holds of `pending` for `hold_ms`. `system` is the SQL system that the run
    /// seeds: a statement of the other one comes from the recording, which never answers
    /// it. A MongoDB hold can start up to `grant_ms` before the CLI sees it granted and
    /// starts the wait, so it lasts that much longer (decision 360). An error says why a
    /// call cannot be held, so the run proves nothing.
    pub fn of(
        schema: &Schema,
        system: System,
        pending: &[&Call],
        (hold_ms, grant_ms): (u64, u64),
    ) -> Result<Holds, String> {
        let statements = pending.iter().filter_map(|call| sql_of(call, system));
        let sql: Vec<String> = statements.map(|(sql, _)| sql.into_owned()).collect();
        let of = |wanted: System| {
            let calls = pending.iter().filter_map(|c| c.statement());
            let calls = calls.filter(move |(s, ..)| *s == wanted);
            calls.map(|(_, s, p)| (s, p)).collect::<Vec<_>>()
        };
        let mongodb: Vec<&str> = of(System::Mongodb).into_iter().map(|(s, _)| s).collect();
        Ok(Holds {
            sql: sql_hold(schema, system, &sql)?,
            redis: redis_hold(&of(System::Redis), hold_ms),
            mongodb: mongodb_hold(&mongodb, hold_ms.saturating_add(grant_ms)),
        })
    }
}

/// Locks each table that a statement names: a read locks out reads and
/// writes, and a write locks out writes, so reads of the table pass.
fn sql_hold(schema: &Schema, system: System, texts: &[String]) -> Result<Option<String>, String> {
    let mut reads: BTreeMap<&str, bool> = BTreeMap::new();
    for sql in texts {
        let words = words(sql);
        let verb = words.first().map_or("", String::as_str);
        let read = matches!(verb, "select" | "with");
        let named = schema.tables.keys().filter(|t| names_table(&words, t));
        let named: Vec<&str> = named.map(String::as_str).collect();
        if named.is_empty() {
            return Err(format!(
                "a {system} {} statement pending at the crash names no table of the seeded \
                 database, so seeded replay cannot hold it",
                verb.to_ascii_uppercase()
            ));
        }
        for table in named {
            *reads.entry(table).or_default() |= read;
        }
    }
    if reads.is_empty() {
        return Ok(None);
    }
    let script = if system == System::Mysql {
        let mode = |read: bool| if read { "WRITE" } else { "READ" };
        let table = |(t, read): (&&str, &bool)| format!("`{t}` {}", mode(*read));
        let tables = reads.iter().map(table).collect::<Vec<_>>().join(", ");
        format!(
            "LOCK TABLES {tables};\nSELECT GET_LOCK(CONCAT('reproit_pending_', DATABASE()), 0);\n"
        )
    } else {
        let locks = [("ACCESS EXCLUSIVE", true), ("EXCLUSIVE", false)].map(|(mode, read)| {
            let tables = reads.iter().filter(move |(_, r)| **r == read);
            let list = tables.map(|(t, _)| format!("\"{}\"", t.replace('.', "\".\"")));
            let list = list.collect::<Vec<_>>();
            let lock = format!("LOCK TABLE {} IN {mode} MODE;\n", list.join(", "));
            if list.is_empty() { String::new() } else { lock }
        });
        format!("BEGIN;\n{}SELECT pg_advisory_lock(253);\n", locks.concat())
    };
    Ok(Some(script))
}

/// Redis has no locks. A blocking command waits for state, which the seeded Redis holds
/// too: a list that the capture never read is empty. Any other command waited because the
/// server did not answer, so `CLIENT PAUSE` holds every client, or only writes when each
/// such command is a write. The pause ends by itself.
fn redis_hold(calls: &[(&str, &[Value])], hold_ms: u64) -> Option<String> {
    let upper = |c: &str| c.to_ascii_uppercase();
    let blocks = |(c, args): &&(&str, &[Value])| {
        let streams = ["XREAD", "XREADGROUP"].contains(&upper(c).as_str());
        let block = |a: &Value| a.as_str().is_some_and(|a| a.eq_ignore_ascii_case("BLOCK"));
        CACHE_BLOCKING.split(' ').any(|b| b == upper(c)) || (streams && args.iter().any(block))
    };
    let held: Vec<_> = calls.iter().filter(|call| !blocks(call)).collect();
    let write = |c: &str| CACHE_WRITES.split(' ').any(|w| w.eq_ignore_ascii_case(c));
    let only_writes = held.iter().all(|(c, _)| write(c));
    let mode = if only_writes { "WRITE" } else { "ALL" };
    (!held.is_empty()).then(|| format!("CLIENT PAUSE {hold_ms} {mode}\n"))
}

/// True for a MongoDB read or write, which a lock of the seeded server
/// holds. Any other command (`abortTransaction`) waited for no lock that
/// replay can make, so the SDK holds it as the recording does (decision 328).
pub fn locks_hold(statement: &str) -> bool {
    let statement: Value = serde_json::from_str(statement).unwrap_or_default();
    let op = statement["op"].as_str().unwrap_or_default();
    MONGODB_READS.contains(&op) || MONGODB_WRITES.contains(&op)
}

/// A MongoDB `sleep` command (a test command) that holds a lock: a shared lock on the
/// collection when every pending call writes to it, else the global write lock, as a read
/// takes no collection lock. Both end at `maxTimeMS` of a fix, as a real lock does.
fn mongodb_hold(statements: &[&str], hold_ms: u64) -> Option<String> {
    let mut targets = Vec::new();
    for statement in statements.iter().filter(|s| locks_hold(s)) {
        let statement: Value = serde_json::from_str(statement).unwrap_or_default();
        let op = statement["op"].as_str().unwrap_or_default();
        let (db, collection) = (statement["db"].as_str(), statement["collection"].as_str());
        let ns = db.zip(collection).map(|(db, c)| format!("{db}.{c}"));
        targets.push(ns.filter(|_| MONGODB_WRITES.contains(&op)));
    }
    let first = targets.first()?;
    // The first field names the command, so the text keeps this order.
    let alike = targets.iter().all(|t| t == first);
    let lock = match first.as_ref().filter(|_| alike) {
        Some(ns) => format!(r#""lock": "r", "lockTarget": {}"#, Value::from(ns.as_str())),
        None => r#""lock": "w""#.to_owned(),
    };
    let command = format!(r#"{{"sleep": 1, "millis": {hold_ms}, {lock}}}"#);
    Some(format!("db.adminCommand({command});\n"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema() -> Schema {
        let tables = r#"[{"name":"customers","columns":[],"primary_key":["id"]},
            {"name":"orders","columns":[],"primary_key":["id"]}]"#;
        Schema::parse(tables).unwrap()
    }

    fn sql(system: System, sql: &str) -> Call {
        Call::Database {
            system,
            sql: sql.into(),
            params: Vec::new(),
        }
    }

    fn cache(command: &str, args: &[&str]) -> Call {
        let args = args.iter().map(|a| json!(a)).collect();
        Call::Cache {
            command: command.into(),
            args,
        }
    }

    fn mongo(op: &str, collection: &str) -> Call {
        let sql = json!({ "collection": collection, "db": "shop", "op": op }).to_string();
        sql_mongo(sql)
    }

    fn sql_mongo(sql: String) -> Call {
        Call::Database {
            system: System::Mongodb,
            sql,
            params: vec![json!({})],
        }
    }

    fn holds(system: System, pending: &[Call]) -> Result<Holds, String> {
        Holds::of(
            &schema(),
            system,
            &pending.iter().collect::<Vec<_>>(),
            (5_000, 0),
        )
    }

    #[test]
    fn a_mysql_read_locks_its_table_for_writes_and_a_write_for_reads() {
        let read = sql(System::Mysql, "SELECT id FROM `customers` WHERE email = ?");
        let write = sql(System::Mysql, "INSERT INTO orders (id) VALUES (?)");
        let held = holds(System::Mysql, &[read, write]).unwrap();
        let script = "LOCK TABLES `customers` WRITE, `orders` READ;\n\
                      SELECT GET_LOCK(CONCAT('reproit_pending_', DATABASE()), 0);\n";
        assert_eq!(held.sql.as_deref(), Some(script));
        assert_eq!((held.redis, held.mongodb), (None, None));
    }

    #[test]
    fn a_postgres_read_takes_access_exclusive_and_a_write_exclusive() {
        let read = sql(
            System::Postgres,
            "SELECT id FROM customers WHERE email = $1",
        );
        let write = sql(System::Postgres, "UPDATE orders SET id = 2");
        let held = holds(System::Postgres, &[read, write]).unwrap();
        let script = "BEGIN;\nLOCK TABLE \"customers\" IN ACCESS EXCLUSIVE MODE;\n\
                      LOCK TABLE \"orders\" IN EXCLUSIVE MODE;\nSELECT pg_advisory_lock(253);\n";
        assert_eq!(held.sql.as_deref(), Some(script));
    }

    #[test]
    fn a_statement_with_no_known_table_cannot_be_held() {
        let begin = sql(System::Mysql, "BEGIN");
        let error = holds(System::Mysql, &[begin]).unwrap_err();
        assert!(error.contains("mysql BEGIN statement"), "{error}");
    }

    #[test]
    fn a_statement_of_the_other_sql_system_comes_from_the_recording() {
        let other = sql(System::Postgres, "SELECT 1");
        assert_eq!(holds(System::Mysql, &[other]), Ok(Holds::default()));
    }

    #[test]
    fn redis_pauses_writes_only_when_every_pending_command_writes() {
        let held = holds(System::Postgres, &[cache("SET", &[]), cache("set", &[])]).unwrap();
        assert_eq!(held.redis.as_deref(), Some("CLIENT PAUSE 5000 WRITE\n"));
        let held = holds(System::Postgres, &[cache("SET", &[]), cache("GET", &[])]).unwrap();
        assert_eq!(held.redis.as_deref(), Some("CLIENT PAUSE 5000 ALL\n"));
        let held = holds(System::Postgres, &[cache("XREAD", &[])]).unwrap();
        assert_eq!(held.redis.as_deref(), Some("CLIENT PAUSE 5000 ALL\n"));
        // The empty seeded list holds a blocking command, also a later fix
        // that adds a timeout to it.
        let blocking = [
            cache("BLPOP", &["jobs", "0"]),
            cache("xread", &["BLOCK", "0"]),
        ];
        assert_eq!(holds(System::Postgres, &blocking).unwrap().redis, None);
    }

    #[test]
    fn mongodb_writes_to_one_collection_lock_it_and_a_read_locks_all() {
        let held = holds(System::Postgres, &[mongo("insert", "items")]).unwrap();
        let lock = r#"{"sleep": 1, "millis": 5000, "lock": "r", "lockTarget": "shop.items"}"#;
        let lock = format!("db.adminCommand({lock});");
        assert_eq!(held.mongodb.as_deref(), Some(format!("{lock}\n").as_str()));
        let global = r#"db.adminCommand({"sleep": 1, "millis": 5000, "lock": "w"});"#;
        for pending in [
            &[mongo("find", "items")][..],
            &[mongo("update", "items"), mongo("delete", "orders")],
        ] {
            let held = holds(System::Postgres, pending).unwrap();
            assert_eq!(
                held.mongodb.as_deref(),
                Some(format!("{global}\n").as_str())
            );
        }
        // The wait starts when the CLI sees the lock granted, up to the grant time after
        // the lock starts, so the lock lasts that much longer (decision 360).
        let pending = [mongo("insert", "items")];
        let held = Holds::of(
            &schema(),
            System::Postgres,
            &pending.iter().collect::<Vec<_>>(),
            (5_000, 60_000),
        );
        assert!(
            held.unwrap()
                .mongodb
                .unwrap()
                .contains(r#""millis": 65000"#)
        );
        let pending = [cache("SET", &[])];
        let held = Holds::of(
            &schema(),
            System::Postgres,
            &pending.iter().collect::<Vec<_>>(),
            (5_000, 60_000),
        );
        assert_eq!(
            held.unwrap().redis.as_deref(),
            Some("CLIENT PAUSE 5000 WRITE\n")
        );
        // No lock holds an abort: the SDK holds it, and the run has no
        // MongoDB hold for it (decision 328).
        let abort = mongo("abortTransaction", "items");
        assert_eq!(holds(System::Postgres, &[abort]).unwrap().mongodb, None);
        assert!(!locks_hold("not json"));
    }
}
