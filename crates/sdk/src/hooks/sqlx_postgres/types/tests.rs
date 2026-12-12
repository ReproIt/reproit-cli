use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use reproit_wire_postgres::value::{self as pg_value, BYTEA, Codec, FLOAT8, INT4, TEXT, Types};
use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::postgres::types::{
    Oid, PgCiText, PgCube, PgHstore, PgInterval, PgLQuery, PgLTree, PgMoney, PgRange, PgTimeTz,
};
use sqlx::types::BigDecimal;
use sqlx::types::ipnetwork::IpNetwork;
use sqlx::{Column, Row};

use super::super::{PgPool, field_json, query, raw_sql, replay, rows_json};

/// Where this machine reaches a port that the Docker engine publishes on its
/// loopback, as `crates/sdk/tests/common/docker.rs` reads it (decision 350).
fn docker_address() -> String {
    std::env::var("REPROIT_TEST_DOCKER_ADDRESS").unwrap_or_else(|_| "127.0.0.1".to_owned())
}

#[allow(dead_code)]
#[path = "../../../../tests/common/docker.rs"]
mod docker;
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
        ty(
            16_413,
            "floatmultirange",
            PgKind::Multirange { range: 16_407 },
        ),
    ]);
    let forms = [
        (16_400, Codec::Builtin(TEXT)),
        (16_401, Codec::Builtin(TEXT)),
        (16_402, Codec::Versioned),
        (16_403, Codec::Store),
        (16_404, Codec::Builtin(BYTEA)),
        (16_405, Codec::Builtin(INT4)),
        (16_406, Codec::Builtin(INT4)),
        (16_407, Codec::Range(FLOAT8)),
        (16_408, Codec::Range(TEXT)),
        (16_413, Codec::Multirange(16_407)),
        (16_411, Codec::Array(16_400)),
        (16_412, Codec::Composite(&[("m".to_owned(), 16_400)])),
        (INT4, Codec::Builtin(INT4)),
    ];
    for (oid, form) in forms {
        assert_eq!(catalog.codec(oid), Ok(form), "{oid}");
    }
    let error = |oid: u32| catalog.codec(oid).unwrap_err();
    assert_eq!(error(16_409), "sqlx does not decode type seg");
    assert_eq!(error(16_410), "types nest more than 32 deep");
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
    // Any number of types, but a loop or a deep nest is not valid.
    let simple = |oid: u32| json!({"oid": oid, "name": "x", "kind": "simple"});
    let many: Vec<Value> = (16_400..16_600).map(simple).collect();
    assert_eq!(PgTypes::parse(&json!(many)).unwrap().0.len(), 200);
    let domain = |oid: u32| json!({"oid": oid, "name": "d", "kind": "domain", "base": oid + 1});
    let looped = [
        domain(16_400),
        json!({"oid": 16_401, "name": "a", "kind": "array", "element": 16_400}),
    ];
    assert!(error(json!(looped)).contains("or in a loop"));
    let chain = |length: u32| json!((16_400..16_400 + length).map(domain).collect::<Vec<_>>());
    assert!(PgTypes::parse(&chain(33)).is_ok());
    assert!(error(chain(34)).contains("nest more than 32 deep"));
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
            .args(docker::owned(&[
                "run",
                "--rm",
                "-d",
                "-e",
                "POSTGRES_USER=reproit",
            ]))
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
        format!("postgres://reproit@{}:{port}/reproit", docker_address())
    }
}

impl Drop for Postgres {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", "-v", &self.0])
            .output();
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

/// Ranges of any subtype, multiranges, and arrays that `sqlx` does not decode
/// but an app can read with its own `Decode`, and an anonymous record.
const SHAPES_SQL: &str = "SELECT '[a,b)'::textrange AS tr, 'empty'::int4range AS re, \
    '[3,)'::int4range AS ru, '{[1,3), [5,7)}'::int4multirange AS mr, \
    '{[1,2)}'::intmultirange AS cm, '{{1,NULL},{3,4}}'::int4[] AS a2, \
    '[0:1][1:2]={{a,b},{c,d}}'::text[] AS t2, \
    ROW(1, 'a@b.test'::text) AS rc";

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
    let mut connection = pool.acquire().await.unwrap();
    let (rows, catalog) = rows_json(&mut connection, &live).await;
    let types = catalog.to_json().unwrap_or_default();
    let result = json!({ "rows": rows, "fields": fields, "types": types });
    let dir = tempfile::tempdir().unwrap();
    let replayed = replay::rows(&result, dir.path()).await.unwrap();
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
    let nulls = ["NULL"; 8].join(", ");
    let sql = format!("{SHAPES_SQL} UNION ALL SELECT {nulls}");
    let (live, result, replayed) = record_and_replay(&pool, &sql).await;
    let row = &result["rows"][0];
    let bounds = |lower: Value, upper: Value| json!({"lower": lower, "upper": upper, "lower_inc": true, "upper_inc": false});
    assert_eq!(row["tr"], bounds(json!("a"), json!("b")));
    assert_eq!(
        (&row["re"], &row["ru"]),
        (&json!({"empty": true}), &bounds(json!(3), Value::Null))
    );
    assert_eq!(
        row["mr"],
        json!([bounds(json!(1), json!(3)), bounds(json!(5), json!(7))])
    );
    assert_eq!(
        row["a2"],
        json!({"lower_bounds": [1, 1], "items": [[1, null], [3, 4]]})
    );
    let t2 = json!({"lower_bounds": [0, 1], "items": [["a", "b"], ["c", "d"]]});
    assert_eq!(row["t2"], t2);
    assert_eq!(row["rc"], json!([[23, 1], [25, "a@b.test"]]));
    for (live, replayed) in live.iter().zip(&replayed) {
        same!(live, replayed, "re": PgRange<i32>, "ru": PgRange<i32>);
        for name in ["tr", "re", "ru", "mr", "cm", "a2", "t2", "rc"] {
            let bytes = |row: &PgRow| {
                row.try_get_raw(name)
                    .unwrap()
                    .as_bytes()
                    .ok()
                    .map(<[u8]>::to_vec)
            };
            assert_eq!(bytes(live), bytes(replayed), "{name}");
        }
    }
}

#[tokio::test]
async fn a_type_that_sqlx_does_not_decode_gives_the_live_rows_and_a_null() {
    let Some(postgres) = Postgres::start() else {
        eprintln!(
            "SKIPPED a_type_that_sqlx_does_not_decode_gives_the_live_rows_and_a_null: no Docker"
        );
        return;
    };
    let pool = PgPool::connect(&postgres.url()).await.unwrap();
    raw_sql(TYPES_DDL).execute(&pool).await.unwrap();
    // The app gets its live rows, as before the SDK.
    let sql = "SELECT 'happy'::mood AS m, 'a b'::tsvector AS v, 1 AS k";
    let rows = query(sql).fetch_all(&pool).await.unwrap();
    let raw = rows[0].try_get_raw("v").unwrap();
    assert_ne!(raw.as_bytes().unwrap(), b"");
    let mut connection = pool.inner.as_ref().unwrap().acquire().await.unwrap();
    let (recorded, catalog) = rows_json(&mut connection, &rows).await;
    assert_eq!(recorded, [json!({ "m": "happy", "v": null, "k": 1 })]);
    let oid = rows[0].columns()[1].type_info().oid().unwrap().0;
    let reason = pg_value::to_json(oid, &catalog, raw.as_bytes().unwrap()).unwrap_err();
    assert_eq!(reason, "sqlx does not decode type tsvector");
}
