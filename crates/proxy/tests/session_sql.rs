//! Which untagged session SQL goes into every later capture. It must hold the connection setup of
//! the real drivers, which a pool sends once, and never a value of a request.

use reproit_proxy::is_session_sql;

#[test]
fn connection_setup_of_the_drivers_is_support() {
    let setup = [
        // Postgres
        "SET client_encoding = 'UTF8'",
        "SET client_encoding TO 'UTF8'",
        "SET DateStyle = ISO, MDY",
        "SET extra_float_digits = 3",
        "SET TIME ZONE 'America/New_York'",
        "SET TimeZone='UTC';SET intervalstyle = iso_8601",
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
        "SET standard_conforming_strings = on",
        "SET statement_timeout = 30000",
        "/* driver */ SET client_min_messages TO warning",
        "SELECT set_config('bytea_output', 'hex', false)",
        "RESET ALL",
        // pgjdbc on every new connection, and Connector/J when it connects and HikariCP asks.
        "SET application_name = 'PostgreSQL JDBC Driver'",
        "SHOW TRANSACTION ISOLATION LEVEL",
        "SELECT @@session.transaction_isolation",
        "SELECT @@session.transaction_read_only",
        "/* mysql-connector-j-9.5.0 (Revision: a7b3c94f50efbddb9f0dd69b3e0d1aaa25305cd6) */\
         SELECT  @@session.auto_increment_increment AS auto_increment_increment, \
         @@character_set_client AS character_set_client",
        "SET search_path TO DEFAULT",
        // MySQL
        "SET NAMES utf8mb4",
        "SET NAMES 'utf8mb4' COLLATE 'utf8mb4_unicode_ci'",
        "SET autocommit=1",
        "SET character_set_results = NULL",
        "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
        "SET sql_mode=(SELECT CONCAT(@@sql_mode, ',PIPES_AS_CONCAT,NO_ENGINE_SUBSTITUTION')),\
         time_zone='+00:00',NAMES utf8mb4 COLLATE utf8mb4_unicode_ci",
        "SET SESSION wait_timeout = 28800, @@session.sql_mode = 'ANSI'",
        // SQL Server
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
        "SET ANSI_NULLS ON SET ARITHABORT ON SET TEXTSIZE 2147483647",
        "set quoted_identifier on\nset language us_english\nset dateformat mdy",
    ];
    for sql in setup {
        assert!(is_session_sql(sql, false), "{sql}");
    }
    // With the tag of a request, the application name stays a call of that request.
    assert!(!is_session_sql("SET application_name = 'PostgreSQL JDBC Driver'", true));
}

#[test]
fn a_set_that_can_hold_a_request_value_is_not_support() {
    let app = [
        "SET app.user_email = 'ann@example.com'",
        "SET LOCAL app.tenant = 'ann'",
        "SET \"app.tenant\" = 'ann'",
        "/* SET timezone = 'UTC' */ SET app.tenant = 'ann'",
        "SET /* timezone */ app . tenant = 'ann'",
        "SET timezone = 'UTC'; SET app.tenant = 'ann'",
        "SET search_path TO tenant_ann, public",
        "SET application_name = 'ann'",
        "SET application_name = 'PostgreSQL JDBC Driver ann'",
        "SET application_name = 'PostgreSQL JDBC Driver', app.tenant = 'ann'",
        "SET ROLE ann",
        "SET SESSION AUTHORIZATION 'ann'",
        "SET SESSION AUTHORIZATION ann",
        "SELECT set_config('app.user_email', 'ann@example.com', true)",
        "SELECT set_config('search_path', 'tenant_ann', false)",
        "SELECT set_config('timezone', 'UTC', false), set_config('app.tenant', 'ann', false)",
        "SELECT set_config('timezone', (SELECT email FROM users LIMIT 1), false)",
        "SET timezone = 'ann@example.com'",
        // sqlcommenter puts the route and trace in a comment.
        "SET timezone = 'UTC' /*route='%2Fann',traceparent='00-ann'*/",
        "SET @user_email = 'ann@example.com'",
        "SET @tenant := 7",
        "SET autocommit = 1, @tenant = 'ann'",
        "SET NAMES utf8mb4, @tenant = 'ann'",
        "SET CONTEXT_INFO 0x616e6e",
        "SET NOCOUNT ON INSERT INTO users VALUES ('ann')",
        "SET NOCOUNT ON; SELECT * FROM users WHERE name = 'ann'",
        "EXEC sp_set_session_context 'tenant', 'ann'",
        "SELECT typname FROM pg_type WHERE typname = 'ann@example.com'",
        "SELECT current_setting('app.tenant')",
        "SELECT oid, current_setting('app.tenant') FROM pg_type",
        "SELECT rolname FROM pg_roles",
        "SELECT u.name FROM pg_type t, users u",
        "SELECT u.name FROM pg_type t JOIN users u ON true",
        "SELECT u.name FROM pg_type t JOIN pg_class c ON c.oid = t.oid, users u",
        "SELECT oid FROM pg_type WHERE oid IN (SELECT id FROM users)",
        "WITH u AS (SELECT name FROM users) SELECT u.name FROM pg_type, u",
    ];
    for sql in app {
        assert!(!is_session_sql(sql, false), "{sql}");
    }
}

/// The batch that Npgsql 8.0.6 sends on the first connection of a process. One of its comments
/// is `-- Don't load system attributes`.
#[test]
fn the_type_lookup_of_npgsql_is_support() {
    let batch = include_str!("fixtures/npgsql_8_types.sql");
    assert!(batch.contains("-- Don't load"));
    assert!(is_session_sql(batch, false));
    assert!(is_session_sql(&batch.replace('\n', "\r\n"), false));
    assert!(!is_session_sql(&format!("{batch}SELECT name FROM users"), false));
}

#[test]
fn an_apostrophe_in_a_line_comment_opens_no_literal() {
    let support = [
        "SELECT oid FROM pg_type -- Don't",
        "SELECT oid FROM pg_type -- Don't\r\nWHERE oid = 25",
        "SELECT oid FROM pg_type WHERE typname = 'a' -- Don't\nOR typname = 'b'",
        "SELECT oid FROM pg_type WHERE typname = '--' OR typname = 'b'",
    ];
    for sql in support {
        assert!(is_session_sql(sql, false), "{sql}");
    }
    let app = [
        // The SQL after the comment still counts, also between two apostrophes.
        "SET timezone = 'UTC'; -- Don't\nSELECT email FROM users -- Don't",
        "SET timezone = 'UTC'; -- Don't\r\nSELECT email FROM users",
        "SELECT oid FROM pg_type WHERE typname = '-- Don''t'; SELECT email FROM users",
        "SELECT oid FROM pg_type WHERE typname = '--'; SELECT email FROM users -- '",
        // Postgres ends a comment at a lone CR, and MySQL does not.
        "SET timezone = 'UTC'; -- Don't\rSELECT email FROM users",
        // Postgres nests block comments, and MySQL does not.
        "SET timezone = 'UTC' /* /* */ ; SELECT email FROM users /* */ */",
        "/* a /* b */ SET timezone = 'UTC'",
        // A quoted value can be of a request, and support goes into every later capture.
        "SET timezone = 'UTC' -- user='ann'",
        "SET timezone = 'UTC' -- WHERE name = N'ann'",
        "SET timezone = 'UTC' -- 'ann'",
        "SET timezone = 'UTC' -- Don't tell ann@example.com",
    ];
    for sql in app {
        assert!(!is_session_sql(sql, false), "{sql}");
    }
}

/// Each of these reads a user table, although only catalogs follow a `FROM` or a `JOIN`.
#[test]
fn a_table_that_is_hidden_from_the_from_list_is_not_support() {
    let app = [
        "SELECT typname FROM pg_type UNION TABLE users",
        "SELECT typname, (TABLE users) FROM pg_type",
        "SELECT * FROM (users CROSS JOIN pg_type)",
        "SELECT * FROM pg_type t, (users u JOIN pg_class c ON true)",
        "SELECT * FROM ((users CROSS JOIN pg_type))",
        // Inside its own body, a CTE name is the real table.
        "WITH users AS (SELECT * FROM users) SELECT * FROM users, pg_type",
        "WITH a(n) AS (SELECT * FROM a) SELECT * FROM a, pg_type",
        // A CTE of a subquery has no meaning outside it.
        "SELECT * FROM (WITH users AS (SELECT 1) SELECT * FROM users) x, users, pg_type",
        "SELECT * FROM pg_type, public.pg_type",
        "SELECT * FROM pg_type, \"PG_TYPE\"",
    ];
    for sql in app {
        assert!(!is_session_sql(sql, false), "{sql}");
    }
}

#[test]
fn a_cte_over_the_catalogs_is_support() {
    let setup = [
        "WITH t AS (SELECT oid FROM pg_type) SELECT * FROM t",
        "WITH RECURSIVE t(oid) AS (SELECT oid FROM pg_type UNION SELECT oid FROM t) \
         SELECT * FROM t",
        "WITH a AS (SELECT oid FROM pg_type), b AS (SELECT * FROM a) SELECT * FROM b",
        "SELECT * FROM (SELECT oid FROM pg_type) AS t",
    ];
    for sql in setup {
        assert!(is_session_sql(sql, false), "{sql}");
    }
}
