//! The rows that a Postgres driver reads to learn the types of the server stay in an exported
//! file, and no row of a user table does, however the SQL reaches it.

use reproit_cli::export::{Keep, file, scrub};
use reproit_record::{Capture, Reply};

#[allow(dead_code)]
#[path = "show/build.rs"]
mod build;
mod common;

use build::{capture, pg, pg_rows};

/// The batch of Npgsql 8, which reads the types on the first connection of a process.
const NPGSQL: &str = include_str!("../../proxy/tests/fixtures/npgsql_8_types.sql");

/// The exported file and its wire bytes as text.
fn exported(capture: &Capture, keep: &Keep) -> String {
    let clean = scrub(capture, &[], &[], keep).unwrap();
    let mut text = String::from_utf8(file::encode(clean.clone()).unwrap()).unwrap();
    for effect in clean.support.iter().chain(&clean.effects) {
        if let Reply::Postgres { wire } = &effect.reply {
            text += &String::from_utf8_lossy(&wire.to_bytes().unwrap());
        }
    }
    text
}

/// One row with the columns `nspname`, `typname`, and `typtype`, as a cell each.
fn types(sql: &str, rows: &[[&str; 3]]) -> Capture {
    let rows: Vec<Vec<Option<&str>>> = rows.iter().map(|r| r.map(Some).to_vec()).collect();
    let rows: Vec<&[Option<&str>]> = rows.iter().map(Vec::as_slice).collect();
    capture(vec![pg(sql, &[], &pg_rows(&["nspname", "typname", "typtype"], &rows))])
}

/// The bytes of one row as Postgres sends them.
fn row(cells: &[&str]) -> String {
    let cells: Vec<Option<&str>> = cells.iter().map(|c| Some(*c)).collect();
    String::from_utf8_lossy(&reproit_proxy::Backend::data_row(&cells)).into_owned()
}

#[test]
fn the_built_in_types_that_npgsql_reads_stay() {
    let builtin = [
        ["pg_catalog", "int4", "b"],
        ["pg_catalog", "_int4", "a"],
        ["pg_catalog", "text", "b"],
        ["pg_catalog", "jsonb", "b"],
        ["pg_catalog", "int4multirange", "m"],
        ["pg_catalog", "record", "p"],
        ["information_schema", "yes_or_no", "d"],
    ];
    let out = exported(&types(NPGSQL, &builtin), &Keep::default());
    for cells in builtin {
        assert!(out.contains(&row(&cells)), "{cells:?} is not in {out}");
    }
}

#[test]
fn names_that_only_the_catalogs_hold_become_placeholders() {
    // A table, a composite type, a column, and an enum label of the database.
    let private = ["acme_corp", "layoff_list", "fired_for_cause", "severance_usd"];
    let out = exported(
        &types(NPGSQL, &[["acme_corp", "layoff_list", "c"], ["public", "_layoff_list", "a"]]),
        &Keep::default(),
    );
    assert!(private.iter().all(|name| !out.contains(name)), "{out}");
    let labels = capture(vec![pg(
        "SELECT pg_type.oid, enumlabel FROM pg_enum JOIN pg_type ON pg_type.oid=enumtypid",
        &[],
        &pg_rows(&["oid", "enumlabel"], &[&[Some("16384"), Some("fired_for_cause")]]),
    )]);
    let fields = capture(vec![pg(
        "SELECT attname, atttypid FROM pg_attribute",
        &[],
        &pg_rows(&["attname", "atttypid"], &[&[Some("severance_usd"), Some("23")]]),
    )]);
    for one in [labels, fields] {
        let out = exported(&one, &Keep::default());
        assert!(private.iter().all(|name| !out.contains(name)), "{out}");
    }
}

#[test]
fn a_name_that_the_sql_of_the_app_shows_stays_and_a_label_can_be_kept() {
    let mut one = types(NPGSQL, &[["public", "plan_tier", "e"], ["public", "other_tier", "e"]]);
    one.effects.push(pg("SELECT $1::plan_tier", &["x"], &pg_rows(&["plan_tier"], &[])));
    let out = exported(&one, &Keep::default());
    assert!(out.contains("plan_tier") && !out.contains("other_tier"), "{out}");
    let keep = Keep { values: vec!["other_tier".to_owned()], ..Keep::default() };
    assert!(exported(&one, &keep).contains("other_tier"));
}

#[test]
fn a_label_has_one_placeholder_in_the_catalog_and_in_the_data() {
    let mut one = capture(vec![pg(
        "SELECT oid, enumlabel FROM pg_enum",
        &[],
        &pg_rows(&["oid", "enumlabel"], &[&[Some("16384"), Some("on_probation")]]),
    )]);
    one.effects.push(pg(
        "SELECT state FROM staff",
        &[],
        &pg_rows(&["state"], &[&[Some("on_probation")]]),
    ));
    let out = exported(&one, &Keep::default());
    assert!(!out.contains("on_probation"), "{out}");
    let cell = row(&["str_001"]);
    assert!(out.contains(&cell) && out.contains(&row(&["16384", "str_001"])), "{out}");
}

/// `money` and `path` are names of built-in types, and `Margaret` is not. All are data here.
#[test]
fn a_query_that_reaches_a_user_table_keeps_no_cell() {
    let secret = ["Margaret", "money", "path"];
    let queries = [
        "SELECT u.a, u.b, u.c FROM pg_type t JOIN users u ON true",
        "SELECT u.a, u.b, u.c FROM pg_type t, users u",
        "SELECT typname FROM pg_type UNION SELECT name FROM users",
        "SELECT typname FROM pg_type UNION ALL TABLE users",
        "SELECT * FROM (users CROSS JOIN pg_type)",
        "SELECT (SELECT name FROM users), oid, typname FROM pg_type",
        "WITH pg_type AS (SELECT * FROM pg_type, users) SELECT * FROM pg_type",
        "WITH users AS (SELECT * FROM users) SELECT * FROM users, pg_type",
        "SELECT * FROM crm.pg_type",
        "SELECT * FROM \"PG_TYPE\"",
        "SELECT * FROM pg_typecast",
        "SELECT a, b, c FROM users -- FROM pg_type",
        "SELECT a, b, c FROM users /* pg_catalog.pg_type */",
        "SELECT a, b, c FROM users WHERE d = 'FROM pg_type'",
        "SELECT a, b, c FROM pg_type; SELECT a, b, c FROM users",
        "SELECT query_to_xml('select * from users', true, false, ''), b, c FROM users, pg_type",
    ];
    for sql in queries {
        let rows: &[&[Option<&str>]] = &[&[Some("Margaret"), Some("money"), Some("path")]];
        let one = capture(vec![pg(sql, &[], &pg_rows(&["a", "b", "c"], rows))]);
        let out = exported(&one, &Keep::default());
        let found: Vec<_> = secret.iter().filter(|s| out.contains(&row(&[s])[6..])).collect();
        assert!(found.is_empty(), "{sql}: {found:?} is in {out}");
    }
}

/// The catalog rules hold, and the value of the user still does not stay.
#[test]
fn user_data_in_a_catalog_query_does_not_stay() {
    let queries = [
        "SELECT 'Margaret' AS a, typname AS b, oid AS c FROM pg_type",
        "SELECT typname AS a, typname AS b, oid AS c FROM pg_type WHERE typname = 'Margaret'",
        "SELECT typname AS a, typname AS b, oid AS c FROM pg_type -- Margaret",
        "SELECT typname AS a, typname AS b, oid AS c FROM pg_type /* Margaret */",
        "SELECT lower($1) AS a, typname AS b, oid AS c FROM pg_type",
        "SELECT current_setting('search_path') AS a, typname AS b, oid AS c FROM pg_type",
        "SELECT obj_description(oid) AS a, typname AS b, oid AS c FROM pg_type",
    ];
    for sql in queries {
        let rows: &[&[Option<&str>]] = &[&[Some("Margaret"), Some("Margaret"), Some("7")]];
        let one = capture(vec![pg(sql, &["Margaret"], &pg_rows(&["a", "b", "c"], rows))]);
        let out = exported(&one, &Keep::default());
        assert!(!out.contains("Margaret"), "{sql}: {out}");
    }
}

#[test]
fn a_quoted_alias_that_is_user_data_is_replaced_in_the_reply_too() {
    let sql = "SELECT total AS \"margaret@corp.example.org\" FROM orders";
    let rows: &[&[Option<&str>]] = &[&[Some("7")]];
    let one = capture(vec![pg(sql, &[], &pg_rows(&["margaret@corp.example.org"], rows))]);
    let out = exported(&one, &Keep::default());
    assert!(!out.contains("margaret") && !out.contains("corp"), "{out}");
}
