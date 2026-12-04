use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use reproit_engine::pg_value::{self, FLOAT8, INT4};
use serde_json::{Value, json};
use sqlx::postgres::types::{
    Oid, PgCiText, PgCube, PgHstore, PgInterval, PgLQuery, PgLTree, PgMoney, PgRange, PgTimeTz,
};
use sqlx::types::BigDecimal;
use sqlx::types::ipnetwork::IpNetwork;
use sqlx::{Column, Row};

use super::super::{PgPool, field_json, query, raw_sql, rows_json, wire};
use super::*;

fn ty(oid: u32, name: &str, kind: PgKind) -> PgType {
    let name = name.to_owned();
    PgType { oid, name, kind }
}

#[test]
fn each_type_of_one_database_has_one_form() {
    let labels = vec!["happy".to_owned()];
    let fields = vec![("m".to_owned(), 16_400)];
    let catalog = PgTypes(vec![
        ty(16_400, "mood", PgKind::Enum { labels }),
        ty(16_401, "public.citext", PgKind::Simple),
        ty(16_402, "ltree", PgKind::Simple),
        ty(16_403, "hstore", PgKind::Simple),
        ty(16_404, "cube", PgKind::Simple),
        ty(16_405, "posint", PgKind::Domain { base: INT4 }),
        ty(16_406, "small", PgKind::Domain { base: 16_405 }),
        ty(16_407, "floatrange", PgKind::Range { subtype: FLOAT8 }),
        ty(16_408, "textrange", PgKind::Range { subtype: TEXT }),
        ty(16_409, "seg", PgKind::Simple),
        ty(16_410, "again", PgKind::Domain { base: 16_410 }),
        ty(16_411, "mood[]", PgKind::Array { element: 16_400 }),
        ty(16_412, "pair", PgKind::Composite { fields }),
    ]);
    let forms = [
        (16_400, Codec::Builtin(TEXT)),
        (16_401, Codec::Builtin(TEXT)),
        (16_402, Codec::Versioned),
        (16_403, Codec::Store),
        (16_404, Codec::Builtin(BYTEA)),
        (16_405, Codec::Builtin(INT4)),
        (16_406, Codec::Builtin(INT4)),
        (16_407, Codec::Builtin(BYTEA)),
        (16_411, Codec::Array(16_400)),
        (16_412, Codec::Composite(&[("m".to_owned(), 16_400)])),
        (INT4, Codec::Builtin(INT4)),
    ];
    for (oid, form) in forms {
        assert_eq!(catalog.codec(oid), Ok(form), "{oid}");
    }
    let error = |oid: u32| catalog.codec(oid).unwrap_err();
    // Hex would hide the text of the bounds from redaction.
    assert_eq!(error(16_408), "type textrange is not supported");
    assert_eq!(error(16_409), "type seg is not supported");
    assert_eq!(error(16_410), "a domain is its own base type");
}

#[test]
fn recorded_types_are_checked_when_read() {
    assert_eq!(PgTypes::parse(&Value::Null).unwrap().0, []);
    let mood = json!({"oid": 16_400, "name": "mood", "kind": "enum", "labels": ["happy"]});
    let labels = vec!["happy".to_owned()];
    let expected = [ty(16_400, "mood", PgKind::Enum { labels })];
    assert_eq!(PgTypes::parse(&json!([mood])).unwrap().0, expected);
    let error = |value: Value| PgTypes::parse(&value).unwrap_err();
    let other = error(json!([{"oid": 1, "name": "x", "kind": "other"}]));
    assert!(other.starts_with("the recorded column types: "), "{other}");
    assert!(error(json!({"oid": 1})).contains("recorded column types"));
    let simple = |oid: u32| json!({"oid": oid, "name": "x", "kind": "simple"});
    let many: Vec<Value> = (0..65).map(simple).collect();
    assert!(error(json!(many)).contains("more than 64"));
}

/// A Postgres container that is removed when the test ends.
struct Postgres(String);

impl Postgres {
    fn start() -> Option<Postgres> {
        let docker = || Command::new("docker");
        let mut info = docker();
        info.arg("info").stdout(Stdio::null()).stderr(Stdio::null());
        if !info.status().is_ok_and(|status| status.success()) {
            return None;
        }
        let output = docker()
            .args(["run", "--rm", "-d", "-e", "POSTGRES_USER=reproit"])
            .args([
                "-e",
                "POSTGRES_HOST_AUTH_METHOD=trust",
                "-p",
                "127.0.0.1::5432",
            ])
            .arg("postgres:17-alpine")
            .output()
            .unwrap();
        assert!(output.status.success(), "docker run: {output:?}");
        let postgres = Postgres(String::from_utf8(output.stdout).unwrap().trim().to_owned());
        let deadline = Instant::now() + Duration::from_secs(60);
        let ready = [
            "exec",
            &postgres.0,
            "pg_isready",
            "-h",
            "127.0.0.1",
            "-U",
            "reproit",
        ];
        while !docker()
            .args(ready)
            .stdout(Stdio::null())
            .status()
            .unwrap()
            .success()
        {
            assert!(Instant::now() < deadline, "Postgres did not start");
            std::thread::sleep(Duration::from_millis(200));
        }
        Some(postgres)
    }

    fn url(&self) -> String {
        let output = Command::new("docker")
            .args(["port", &self.0, "5432/tcp"])
            .output();
        let text = String::from_utf8(output.unwrap().stdout).unwrap();
        let port = text
            .lines()
            .next()
            .unwrap()
            .rsplit(':')
            .next()
            .unwrap()
            .to_owned();
        format!("postgres://reproit@127.0.0.1:{port}/reproit")
    }
}

impl Drop for Postgres {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-f", &self.0]).output();
    }
}

const TYPES_SQL: &str = "SELECT true AS b, 3::int2 AS s, 70000 AS i, 9000000000 AS l, \
    1.5::float4 AS f4, '-Infinity'::float8 AS f8, \
    '12345678901234567890.123456789'::numeric AS n, '-0.000120'::numeric AS n2, \
    '12.34'::money AS m, 12345::oid AS o, 'q'::\"char\" AS ch, 'a@b.test'::text AS t, \
    'x'::varchar AS v, 'ab'::char(4) AS c, '\\x00ff'::bytea AS by, \
    'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid AS u, '{\"a\": [1]}'::json AS j, \
    '{\"b\": 2}'::jsonb AS jb, '2026-01-02'::date AS d, '03:04:05.123456'::time AS tm, \
    '03:04:05+02'::timetz AS tz, '2026-01-02 03:04:05.123456'::timestamp AS ts, \
    '2026-01-02 03:04:05.123456Z'::timestamptz AS tstz, \
    '1 mon 2 days 03:04:05'::interval AS iv, '192.168.0.1/24'::inet AS ip, \
    ARRAY[1, NULL, 3] AS ia, ARRAY['x', NULL] AS ta, '[1,5)'::int4range AS r";

/// Asserts that each column decodes to the same value from both rows.
macro_rules! same {
    ($live:expr, $replayed:expr, $($name:literal: $t:ty),* $(,)?) => {$(
        let live = $live.try_get::<Option<$t>, _>($name).unwrap();
        assert_eq!(live, $replayed.try_get::<Option<$t>, _>($name).unwrap(), $name);
    )*};
}

/// The types of one database, as the app declares them for `sqlx`.
#[derive(sqlx::Type, Debug, PartialEq)]
#[sqlx(type_name = "mood", rename_all = "lowercase")]
enum Mood {
    Happy,
    Sad,
}

#[derive(sqlx::Type, Debug, PartialEq)]
#[sqlx(type_name = "posint")]
struct PosInt(i32);

#[derive(sqlx::Type, Debug, PartialEq)]
#[sqlx(type_name = "pair")]
struct Pair {
    label: Option<String>,
    mood: Option<Mood>,
    size: Option<PosInt>,
    tags: Option<Vec<String>>,
}

const TYPES_DDL: &str = "CREATE EXTENSION citext; CREATE EXTENSION hstore; \
    CREATE EXTENSION ltree; CREATE EXTENSION cube; \
    CREATE TYPE mood AS ENUM ('happy', 'sad'); \
    CREATE DOMAIN posint AS int4 CHECK (VALUE > 0); \
    CREATE TYPE pair AS (label text, mood mood, size posint, tags text[]); \
    CREATE TYPE intrange AS RANGE (subtype = int4); \
    CREATE TYPE textrange AS RANGE (subtype = text)";

const CUSTOM_SQL: &str = "SELECT 'sad'::mood AS en, \
    ROW('a@b.test', 'happy', 3, ARRAY['x'])::pair AS co, 5::posint AS dm, \
    'MiXed'::citext AS ci, 'a=>1, b=>NULL'::hstore AS hs, 'top.science'::ltree AS lt, \
    '*.science'::lquery AS lq, '(1, 2), (3, 4)'::cube AS cu, \
    ARRAY['happy', NULL]::mood[] AS ens, \
    ARRAY[ROW(NULL, NULL, NULL, NULL)::pair, NULL] AS cos, '[1,5)'::intrange AS ir";

/// The live rows of `sql`, recorded, and replayed through `wire`.
async fn record_and_replay(
    pool: &sqlx::PgPool,
    sql: &str,
) -> (
    Vec<sqlx::postgres::PgRow>,
    Value,
    Vec<sqlx::postgres::PgRow>,
) {
    let live = sqlx::query(sql).fetch_all(pool).await.unwrap();
    let fields: Vec<Value> = live[0].columns().iter().map(field_json).collect();
    let (rows, catalog) = rows_json(&live);
    let types = catalog.to_json().unwrap_or_default();
    let result = json!({ "rows": rows, "fields": fields, "types": types });
    let dir = tempfile::tempdir().unwrap();
    let replayed = wire::rows(&result, dir.path()).await.unwrap();
    assert_eq!(replayed.len(), live.len());
    (live, result, replayed)
}

#[tokio::test]
async fn live_rows_and_replayed_rows_decode_the_same() {
    let Some(postgres) = Postgres::start() else {
        eprintln!("SKIPPED live_rows_and_replayed_rows_decode_the_same: no Docker");
        return;
    };
    let pool = sqlx::PgPool::connect(&postgres.url()).await.unwrap();
    let nulls = ["NULL"; 28].join(", ");
    let sql = format!("{TYPES_SQL} UNION ALL SELECT {nulls}");
    let (live, result, replayed) = record_and_replay(&pool, &sql).await;
    let row = &result["rows"][0];
    assert_eq!(row["n"], json!("12345678901234567890.123456789"));
    assert_eq!(row["n2"], json!("-0.000120"));
    assert_eq!(
        (&row["t"], &row["m"], &row["f8"]),
        (&json!("a@b.test"), &json!(1234), &json!("-inf"))
    );
    assert_eq!(
        (&row["d"], &row["ia"]),
        (&json!("2026-01-02"), &json!([1, null, 3]))
    );
    assert_eq!(result["rows"][1]["ia"], Value::Null);
    for (live, replayed) in live.iter().zip(&replayed) {
        same!(live, replayed, "b": bool, "s": i16, "i": i32, "l": i64, "f4": f32,
            "f8": f64, "n": BigDecimal, "n2": BigDecimal, "m": PgMoney, "o": Oid, "ch": i8,
            "t": String, "v": String, "c": String, "by": Vec<u8>, "u": uuid::Uuid,
            "j": Value, "jb": Value, "d": chrono::NaiveDate, "tm": chrono::NaiveTime,
            "tz": PgTimeTz, "ts": chrono::NaiveDateTime,
            "tstz": chrono::DateTime<chrono::Utc>, "iv": PgInterval, "ip": IpNetwork,
            "ia": Vec<Option<i32>>, "ta": Vec<Option<String>>, "r": PgRange<i32>);
    }
    sqlx::raw_sql(TYPES_DDL).execute(&pool).await.unwrap();
    let nulls = ["NULL"; 11].join(", ");
    let sql = format!("{CUSTOM_SQL} UNION ALL SELECT {nulls}");
    let (live, result, replayed) = record_and_replay(&pool, &sql).await;
    let row = &result["rows"][0];
    let pair = json!({"label": "a@b.test", "mood": "happy", "size": 3, "tags": ["x"]});
    assert_eq!(
        (&row["en"], &row["co"], &row["dm"]),
        (&json!("sad"), &pair, &json!(5))
    );
    assert_eq!(
        (&row["ci"], &row["hs"]),
        (&json!("MiXed"), &json!({"a": "1", "b": null}))
    );
    assert_eq!(
        (&row["lt"], &row["ens"]),
        (&json!("top.science"), &json!(["happy", null]))
    );
    assert_eq!(
        result["rows"][1],
        json!({"en": null, "co": null, "dm": null, "ci": null,
        "hs": null, "lt": null, "lq": null, "cu": null, "ens": null, "cos": null, "ir": null})
    );
    for (live, replayed) in live.iter().zip(&replayed) {
        same!(live, replayed, "en": Mood, "co": Pair, "dm": i32, "ci": PgCiText,
            "hs": PgHstore, "lt": PgLTree, "lq": PgLQuery, "cu": PgCube,
            "ens": Vec<Option<Mood>>, "cos": Vec<Option<Pair>>, "ir": PgRange<i32>);
    }
}

#[tokio::test]
async fn a_type_outside_the_list_gives_the_live_rows_and_a_null() {
    let Some(postgres) = Postgres::start() else {
        eprintln!("SKIPPED a_type_outside_the_list_gives_the_live_rows_and_a_null: no Docker");
        return;
    };
    let pool = PgPool::connect(&postgres.url()).await.unwrap();
    raw_sql(TYPES_DDL).execute(&pool).await.unwrap();
    // The app gets its live rows, as before the SDK.
    let sql = "SELECT 'happy'::mood AS m, '{[1,2)}'::intmultirange AS g, '[a,b)'::textrange AS tr, \
        'a b'::tsvector AS v, 1 AS k";
    let rows = query(sql).fetch_all(&pool).await.unwrap();
    let raw = rows[0].try_get_raw("g").unwrap();
    assert_ne!(raw.as_bytes().unwrap(), b"");
    let (recorded, catalog) = rows_json(&rows);
    let expected = json!({ "m": "happy", "g": null, "tr": null, "v": null, "k": 1 });
    assert_eq!(recorded, [expected]);
    let reasons: Vec<String> = rows[0].columns()[1..4]
        .iter()
        .map(|column| {
            let oid = column.type_info().oid().unwrap().0;
            let bytes = rows[0].try_get_raw(column.ordinal()).unwrap();
            pg_value::to_json(oid, &catalog, bytes.as_bytes().unwrap()).unwrap_err()
        })
        .collect();
    let expected = [
        "type intmultirange is not supported",
        "type textrange is not supported",
        "type OID 3614 is not supported",
    ];
    assert_eq!(reasons, expected);
}
