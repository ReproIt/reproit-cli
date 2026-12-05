//! A real `sqlx` MySQL client against the replay server, on the Unix
//! socket path and on the loopback path.

use std::str::FromStr;

use reproit_wire_mysql::{Column, ColumnType, Endpoint, Listener, Reply, serve};
use serde_json::{Value, json};
use sqlx::mysql::types::{MySqlTime, MySqlTimeSign};
use sqlx::mysql::{MySqlConnectOptions, MySqlRow};
use sqlx::types::chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use sqlx::types::{BigDecimal, Json};
use sqlx::{ConnectOptions, Connection, Executor, Row};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const UNSIGNED: u16 = 32;
const BINARY: u16 = 128;
const BLOB: u16 = 16;
const ENUM: u16 = 256;
const SET: u16 = 2048;
const ZEROFILL: u16 = 64;

fn column(name: &str, column_type: ColumnType, flags: u16, charset: u16) -> Column {
    Column {
        name: name.into(),
        column_type,
        flags,
        charset: Some(charset),
        decimals: 0,
        max_length: 0,
    }
}

/// A column of each type, a row of values, and a row of NULLs, as the
/// record keeps them.
fn every_type() -> (Vec<Column>, Vec<Vec<Value>>) {
    use ColumnType as T;
    let mut flag = column("flag", T::Tiny, 0, 63);
    flag.max_length = 1;
    let recorded = [
        (column("tiny", T::Tiny, 0, 63), json!(-128)),
        (column("small", T::Short, 0, 63), json!(-32_768)),
        (column("medium", T::Int24, 0, 63), json!(-8_388_608)),
        (column("int", T::Long, 0, 63), json!(i32::MIN)),
        (column("big", T::LongLong, 0, 63), json!(i64::MIN)),
        (column("utiny", T::Tiny, UNSIGNED, 63), json!(255)),
        (column("usmall", T::Short, UNSIGNED, 63), json!(65_535)),
        (column("uint", T::Long, UNSIGNED, 63), json!(u32::MAX)),
        (column("ubig", T::LongLong, UNSIGNED, 63), json!(u64::MAX)),
        (flag, json!(1)),
        (column("float", T::Float, 0, 63), json!(1.5)),
        (column("double", T::Double, 0, 63), json!(-2.25)),
        (column("decimal", T::NewDecimal, 0, 63), json!("-12.3400")),
        (column("varchar", T::VarString, 0, 255), json!("héllo")),
        (column("char", T::String, 0, 255), json!("ab")),
        (column("text", T::Blob, BLOB, 255), json!("long text")),
        (column("enum", T::String, ENUM, 255), json!("b")),
        (column("set", T::String, SET, 255), json!("a,b")),
        (
            column("json", T::Json, BINARY | BLOB, 63),
            json!("{\"a\": [1]}"),
        ),
        (
            column("varbinary", T::VarString, BINARY, 63),
            json!("\\x00ff"),
        ),
        (
            column("blob", T::Blob, BINARY | BLOB, 63),
            json!("\\xdeadbeef"),
        ),
        (
            column("binary", T::String, BINARY, 63),
            json!("\\x00010200"),
        ),
        (column("bit", T::Bit, UNSIGNED, 63), json!("\\x0105")),
        (
            column("geometry", T::Geometry, BINARY | BLOB, 63),
            json!("\\x00000000"),
        ),
        (column("date", T::Date, BINARY, 63), json!("2024-02-29")),
        (
            column("datetime", T::Datetime, BINARY, 63),
            json!("2024-01-02 03:04:05.000006"),
        ),
        (
            column("timestamp", T::Timestamp, BINARY, 63),
            json!("2024-01-02 03:04:05"),
        ),
        (
            column("time", T::Time, BINARY, 63),
            json!("-838:59:58.000001"),
        ),
        (column("clock", T::Time, BINARY, 63), json!("12:34:56")),
        (
            column("year", T::Year, UNSIGNED | ZEROFILL, 63),
            json!(2024),
        ),
        (
            column("zero_date", T::Date, BINARY, 63),
            json!("0000-00-00"),
        ),
        (column("nothing", T::Null, BINARY, 63), Value::Null),
    ];
    let (columns, values): (Vec<_>, Vec<_>) = recorded.into_iter().unzip();
    let nulls = vec![Value::Null; columns.len()];
    (columns, vec![values, nulls])
}

fn options(endpoint: &Endpoint) -> MySqlConnectOptions {
    let options = MySqlConnectOptions::new().username("reproit");
    match endpoint {
        Endpoint::Unix(path) => options.socket(path),
        Endpoint::Tcp(port) => options.host("127.0.0.1").port(*port),
    }
}

#[derive(Clone, Copy)]
enum Call {
    /// `sqlx::query`: a prepared statement, with rows in the binary protocol.
    Prepared,
    /// `sqlx::raw_sql`: a plain query, with rows in the text protocol.
    Text,
}

/// Serves `reply` to one connection, which runs `sql` and closes.
async fn fetch(bound: (Listener, Endpoint), reply: &Reply, sql: &str, call: Call) -> Vec<MySqlRow> {
    let (listener, endpoint) = bound;
    let client = async {
        let mut connection = options(&endpoint).connect().await.unwrap();
        let rows = match call {
            Call::Prepared => sqlx::query(sql).fetch_all(&mut connection).await,
            Call::Text => sqlx::raw_sql(sql).fetch_all(&mut connection).await,
        };
        connection.close().await.unwrap();
        rows.unwrap()
    };
    let (served, rows) = tokio::join!(serve(listener, reply), client);
    served.unwrap();
    rows
}

fn check_every_type(rows: &[MySqlRow]) {
    let row = &rows[0];
    assert_eq!(row.get::<i8, _>("tiny"), -128);
    assert_eq!(row.get::<i16, _>("small"), -32_768);
    assert_eq!(row.get::<i32, _>("medium"), -8_388_608);
    assert_eq!(row.get::<i32, _>("int"), i32::MIN);
    assert_eq!(row.get::<i64, _>("big"), i64::MIN);
    assert_eq!(row.get::<u8, _>("utiny"), 255);
    assert_eq!(row.get::<u16, _>("usmall"), 65_535);
    assert_eq!(row.get::<u32, _>("uint"), u32::MAX);
    assert_eq!(row.get::<u64, _>("ubig"), u64::MAX);
    assert!(row.get::<bool, _>("flag"));
    assert!((row.get::<f32, _>("float") - 1.5).abs() < f32::EPSILON);
    assert!((row.get::<f64, _>("double") + 2.25).abs() < f64::EPSILON);
    let decimal = BigDecimal::from_str("-12.3400").unwrap();
    assert_eq!(row.get::<BigDecimal, _>("decimal"), decimal);
    assert_eq!(row.get::<String, _>("varchar"), "héllo");
    assert_eq!(row.get::<String, _>("char"), "ab");
    assert_eq!(row.get::<String, _>("text"), "long text");
    assert_eq!(row.get::<String, _>("enum"), "b");
    assert_eq!(row.get::<String, _>("set"), "a,b");
    assert_eq!(row.get::<Json<Value>, _>("json").0, json!({"a": [1]}));
    assert_eq!(row.get::<Vec<u8>, _>("varbinary"), [0, 0xff]);
    assert_eq!(row.get::<Vec<u8>, _>("blob"), [0xde, 0xad, 0xbe, 0xef]);
    assert_eq!(row.get::<Vec<u8>, _>("binary"), [0, 1, 2, 0]);
    assert_eq!(row.get::<u64, _>("bit"), 0x0105);
    let geometry = row.try_get_unchecked::<Vec<u8>, _>("geometry").unwrap();
    assert_eq!(geometry, [0; 4]);
    let date = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
    assert_eq!(row.get::<NaiveDate, _>("date"), date);
    let at = NaiveDate::from_ymd_opt(2024, 1, 2).unwrap();
    let at_micros = at.and_hms_micro_opt(3, 4, 5, 6).unwrap();
    assert_eq!(row.get::<NaiveDateTime, _>("datetime"), at_micros);
    let stamp = at.and_hms_opt(3, 4, 5).unwrap().and_utc();
    assert_eq!(row.get::<DateTime<Utc>, _>("timestamp"), stamp);
    let time: MySqlTime = row.get("time");
    let parts = (
        time.hours(),
        time.minutes(),
        time.seconds(),
        time.microseconds(),
    );
    // `MySqlTime::is_negative` of sqlx 0.8.6 gives the opposite answer.
    assert_eq!(time.sign(), MySqlTimeSign::Negative);
    assert_eq!(parts, (838, 59, 58, 1));
    let clock = NaiveTime::from_hms_opt(12, 34, 56).unwrap();
    assert_eq!(row.get::<NaiveTime, _>("clock"), clock);
    assert_eq!(row.get::<u16, _>("year"), 2024);
    assert_eq!(row.get::<Option<i32>, _>("nothing"), None);
    check_nulls(&rows[1]);
}

fn check_nulls(row: &MySqlRow) {
    assert_eq!(row.get::<Option<i64>, _>("big"), None);
    assert_eq!(row.get::<Option<u64>, _>("ubig"), None);
    assert_eq!(row.get::<Option<f64>, _>("double"), None);
    assert_eq!(row.get::<Option<BigDecimal>, _>("decimal"), None);
    assert_eq!(row.get::<Option<String>, _>("varchar"), None);
    assert_eq!(row.get::<Option<Vec<u8>>, _>("blob"), None);
    assert_eq!(row.get::<Option<NaiveDateTime>, _>("datetime"), None);
    assert_eq!(row.get::<Option<MySqlTime>, _>("time"), None);
    assert_eq!(row.get::<Option<u16>, _>("year"), None);
}

#[cfg(unix)]
#[tokio::test]
async fn every_type_decodes_over_a_unix_socket_that_is_removed_after() {
    let (columns, rows) = every_type();
    let reply = Reply::rows(&columns, &rows).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let bound = Listener::bind(dir.path()).unwrap();
    assert!(matches!(&bound.1, Endpoint::Unix(path) if path.starts_with(dir.path())));
    let rows = fetch(bound, &reply, "SELECT * FROM t", Call::Prepared).await;
    check_every_type(&rows);
    // A live server sends a zero date, and `sqlx` reads it as NULL.
    assert_eq!(rows[0].get::<Option<NaiveDate>, _>("zero_date"), None);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn every_type_decodes_over_loopback() {
    let (columns, rows) = every_type();
    let reply = Reply::rows(&columns, &rows).unwrap();
    let bound = Listener::bind_loopback().unwrap();
    let rows = fetch(bound, &reply, "SELECT * FROM t", Call::Prepared).await;
    check_every_type(&rows);
}

#[tokio::test]
async fn every_type_decodes_from_the_text_protocol_of_a_plain_query() {
    let (columns, rows) = every_type();
    let reply = Reply::rows(&columns, &rows).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let bound = Listener::bind(dir.path()).unwrap();
    let rows = fetch(bound, &reply, "SELECT * FROM t", Call::Text).await;
    check_every_type(&rows);
}

#[derive(sqlx::FromRow, Debug, PartialEq)]
struct Todo {
    id: i64,
    title: String,
    owner: Option<u32>,
}

#[tokio::test]
async fn rows_decode_as_tuples_structs_and_by_index() {
    let columns = [
        column("id", ColumnType::LongLong, 0, 63),
        column("title", ColumnType::VarString, 0, 255),
        column("owner", ColumnType::Long, UNSIGNED, 63),
    ];
    let rows = [
        vec![json!(1), json!("a"), json!(7)],
        vec![json!(2), json!("b"), Value::Null],
    ];
    let reply = Reply::rows(&columns, &rows).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let bound = Listener::bind(dir.path()).unwrap();
    let rows = fetch(
        bound,
        &reply,
        "SELECT id, title, owner FROM todo",
        Call::Prepared,
    )
    .await;
    let tuples: Vec<(i64, String, Option<u32>)> = rows
        .iter()
        .map(|r| sqlx::FromRow::from_row(r).unwrap())
        .collect();
    assert_eq!(tuples, [(1, "a".into(), Some(7)), (2, "b".into(), None)]);
    let todo: Todo = sqlx::FromRow::from_row(&rows[1]).unwrap();
    let expected = Todo {
        id: 2,
        title: "b".into(),
        owner: None,
    };
    assert_eq!(todo, expected);
    assert_eq!(rows[0].get::<String, _>(1), "a");
    // As against a live server: the wrong sign or width is a decode error.
    assert!(rows[0].try_get::<i32, _>("owner").is_err());
    assert!(rows[0].try_get::<String, _>("id").is_err());
}

#[tokio::test]
async fn a_statement_with_no_rows_reports_rows_affected_and_last_insert_id() {
    let reply = Reply::done(3, 42);
    let dir = tempfile::tempdir().unwrap();
    let (listener, endpoint) = Listener::bind(dir.path()).unwrap();
    let client = async {
        // Any password: the server checks none.
        let options = options(&endpoint).password("secret");
        let mut connection = options.connect().await.unwrap();
        let insert = sqlx::query("INSERT INTO t (a, b) VALUES (?, ?)")
            .bind(7)
            .bind("x");
        let done = insert.execute(&mut connection).await.unwrap();
        assert_eq!((done.rows_affected(), done.last_insert_id()), (3, 42));
        let plain = connection.execute("DELETE FROM t").await.unwrap();
        assert_eq!((plain.rows_affected(), plain.last_insert_id()), (3, 42));
        connection.close().await.unwrap();
    };
    let (served, ()) = tokio::join!(serve(listener, &reply), client);
    served.unwrap();
}

#[tokio::test]
async fn statements_are_prepared_closed_and_pinged_like_on_a_live_server() {
    let columns = [column("n", ColumnType::Long, 0, 63)];
    let reply = Reply::rows(&columns, &[vec![json!(5)]]).unwrap();
    let (listener, endpoint) = Listener::bind_loopback().unwrap();
    let client = async {
        let mut connection = options(&endpoint).connect().await.unwrap();
        connection.ping().await.unwrap();
        for _ in 0..2 {
            // The second run takes the statement from the cache of `sqlx`.
            let n: i32 = sqlx::query_scalar("SELECT n")
                .fetch_one(&mut connection)
                .await
                .unwrap();
            assert_eq!(n, 5);
        }
        // Not persistent: prepare, execute, and close.
        let once = sqlx::query_scalar("SELECT n + 0").persistent(false);
        let n: i32 = once.fetch_one(&mut connection).await.unwrap();
        assert_eq!(n, 5);
        connection.close().await.unwrap();
    };
    let (served, ()) = tokio::join!(serve(listener, &reply), client);
    served.unwrap();
}

#[tokio::test]
async fn too_many_open_statements_fail_on_both_sides_with_the_reason() {
    let reply = Reply::done(0, 0);
    let (listener, endpoint) = Listener::bind_loopback().unwrap();
    let client = async {
        let mut connection = options(&endpoint).connect().await.unwrap();
        for n in 0..64 {
            let sql = format!("DELETE FROM t WHERE n = {n}");
            sqlx::query(&sql).execute(&mut connection).await.unwrap();
        }
        let error = sqlx::query("DELETE FROM t").execute(&mut connection).await;
        error.unwrap_err().to_string()
    };
    let (served, error) = tokio::join!(serve(listener, &reply), client);
    assert_eq!(served, Err("more than 64 statements are open".into()));
    assert!(
        error.contains("more than 64 statements are open"),
        "{error}"
    );
}

/// Reads one packet of the server, as a client.
async fn packet(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut header = [0; 4];
    stream.read_exact(&mut header).await.unwrap();
    let mut payload = vec![0; usize::from(header[0]) | usize::from(header[1]) << 8];
    stream.read_exact(&mut payload).await.unwrap();
    payload
}

#[tokio::test]
async fn a_client_that_expects_eof_packets_gets_an_error_packet() {
    let reply = Reply::done(0, 0);
    let (listener, Endpoint::Tcp(port)) = Listener::bind_loopback().unwrap() else {
        unreachable!("loopback has a port");
    };
    let client = async {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        assert_eq!(packet(&mut stream).await[0], 10);
        // Protocol 4.1 and secure connection, with no `DEPRECATE_EOF`.
        let capabilities = (1_u32 << 9 | 1 << 15).to_le_bytes();
        let body = [&capabilities[..], &[0; 4], &[255], &[0; 23], b"u\0", &[0]].concat();
        let header = [u8::try_from(body.len()).unwrap(), 0, 0, 1];
        stream
            .write_all(&[&header[..], &body].concat())
            .await
            .unwrap();
        packet(&mut stream).await
    };
    let (served, error) = tokio::join!(serve(listener, &reply), client);
    let reason = "the client does not use protocol 4.1 with no EOF packets";
    assert_eq!(served, Err(reason.into()));
    assert_eq!(error[..9], *b"\xff\x51\x04#HY000");
    assert_eq!(error[9..], *reason.as_bytes());
}

#[tokio::test(start_paused = true)]
async fn a_client_that_does_not_end_the_exchange_meets_the_deadline() {
    let reply = Reply::done(0, 0);
    let (listener, Endpoint::Tcp(port)) = Listener::bind_loopback().unwrap() else {
        unreachable!("loopback has a port");
    };
    let _idle = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let served = serve(listener, &reply).await;
    assert_eq!(served, Err("no end of the exchange in 10 s".into()));
}
