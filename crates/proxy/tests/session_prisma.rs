//! What Prisma 8 adds to the first request that needs it. The SQL is that of
//! `@prisma/orm-target-postgres` 8.0.1 on a `pg.Pool` of the app, and `instrumentPg` tags it.

mod common;

use common::{pg_bind, pg_parse};
use reproit_proxy::{FrontendMsg, Trip, TripCall, parse_frontend, pg_frame};

const SETTINGS: &str = "SELECT set_config($1, $2, false)";
const TABLE_EXISTS: &str = "SELECT 1\nFROM pg_catalog.pg_class c\n\
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace\n\
    WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r', 'p')";
const SIGNATURE: &str = "SELECT \"signatures\".\"core_hash\" AS \"core_hash\", \
    \"signatures\".\"profile_hash\" AS \"profile_hash\", \
    \"signatures\".\"signed_at\" AS \"signed_at\", \
    \"signatures\".\"invariants\" AS \"invariants\" \
    FROM \"prisma\".\"signatures\" WHERE \"signatures\".\"space\" = $1";

/// The round trip that node-postgres sends for a query with values.
fn query(sql: &str, params: &[&str]) -> TripCall {
    let params: Vec<_> = params.iter().map(|text| Some(*text)).collect();
    let mut trip = Trip::default();
    for bytes in [pg_parse("", sql), pg_bind("", &params, &[])] {
        let (frame, _) = pg_frame(&bytes).unwrap().unwrap();
        trip.feed(&mut parse_frontend(&frame).unwrap()).unwrap();
    }
    trip.feed(&mut FrontendMsg::Describe { kind: b'P', name: String::new() }).unwrap();
    trip.feed(&mut FrontendMsg::Execute { portal: String::new() }).unwrap();
    trip.finish()
}

#[test]
fn the_first_calls_of_prisma_are_support_with_and_without_a_tag() {
    let two = "SELECT set_config($1, $2, false), set_config($3, $4, false)";
    let calls: [(&str, &[&str]); 5] = [
        (SETTINGS, &["DateStyle", "ISO"]),
        (two, &["DateStyle", "ISO", "IntervalStyle", "iso_8601"]),
        (TABLE_EXISTS, &["prisma", "signatures"]),
        // Without that table, Prisma looks for the one of its release candidates.
        (TABLE_EXISTS, &["prisma_contract", "marker"]),
        (SIGNATURE, &["app"]),
    ];
    for (sql, params) in calls {
        assert!(query(sql, params).support, "{sql} {params:?}");
        let tagged = query(&format!("/*reproit:op-1*/ {sql}"), params);
        assert!(tagged.support, "tagged {sql} {params:?}");
    }
}

/// The name of a setting is in a parameter, so the SQL alone does not tell a tenant from a format.
#[test]
fn a_call_of_the_app_in_the_same_form_stays_with_its_request() {
    let long = "SELECT set_config($1, $2, false), set_config($3, $4, false)";
    let local = "SELECT set_config($1, $2, true)";
    let swapped = "SELECT set_config($2, $1, false)";
    let calls: [(&str, &[&str]); 15] = [
        (SETTINGS, &["app.tenant", "ann"]),
        (SETTINGS, &["search_path", "tenant_ann"]),
        (SETTINGS, &["role", "ann"]),
        // An app can set these for each user, and a fix can change the value.
        (SETTINGS, &["TimeZone", "UTC"]),
        (SETTINGS, &["statement_timeout", "5000"]),
        (SETTINGS, &["DateStyle", "ann@example.com"]),
        (long, &["DateStyle", "ISO", "app.tenant", "ann"]),
        (local, &["DateStyle", "ISO"]),
        (swapped, &["DateStyle", "app.tenant"]),
        ("SELECT set_config($1, $2, false), name FROM users", &["DateStyle", "ISO"]),
        (TABLE_EXISTS, &["public", "users"]),
        ("SELECT \"space\" FROM \"public\".\"signatures\" WHERE \"space\" = $1", &["app"]),
        ("SELECT \"a\" FROM \"prisma\".\"signatures\", \"users\" WHERE \"space\" = $1", &["app"]),
        (
            "SELECT \"a\" FROM \"prisma\".\"signatures\" WHERE \"a\" = $1 \
             AND \"b\" IN (SELECT \"name\" FROM \"users\")",
            &["app"],
        ),
        (SIGNATURE, &["ann@example.com"]),
    ];
    for (sql, params) in calls {
        let tagged = query(&format!("/*reproit:op-1*/ {sql}"), params);
        assert!(!tagged.support, "{sql} {params:?}");
        assert_eq!(tagged.tag.unwrap().as_str(), "op-1");
        assert!(!query(sql, params).support, "untagged {sql} {params:?}");
    }
}
