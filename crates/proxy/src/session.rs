//! Session SQL: the connection setup, catalog lookups, and pool resets that drivers send on
//! their own (`mysql_async` reads `@@max_allowed_packet`, Npgsql loads `pg_type`, asyncpg looks up
//! array types and resets a connection it puts back in the pool). Record mode keeps such a call as
//! support, which replay gives to any connection. A warm pool sends it once, during an earlier
//! request, but a fresh replay process opens new connections and sends it again.

/// Functions whose result depends only on the server and the session, never on table data.
const SESSION_FUNCTIONS: &str = "version current_setting set_config pg_advisory_unlock_all \
    current_schema current_database database";

/// Statements that change or reset the session and return no table data.
const RESETS: &[&str] = &["discard ", "deallocate ", "reset ", "unlisten ", "close all"];

/// `SHOW` forms that read settings: MySQL lists, and the Postgres settings with spaces in their
/// names (`SQLAlchemy` reads the isolation level when it connects). Other forms (`SHOW WARNINGS`,
/// `SHOW STATUS`) read state that changes from call to call.
const SHOW_SETTINGS: &[&str] = &[
    "variables",
    "session variables",
    "global variables",
    "collation",
    "transaction isolation level",
    "transaction read only",
    "transaction deferrable",
    "time zone",
    "session authorization",
];
/// The catalogs that drivers read to learn types: asyncpg and Npgsql `pg_type`, and `sqlx` also
/// the labels of an enum, the fields of a composite, and the element of a range.
const TYPE_CATALOGS: &[&str] = &["pg_type", "pg_enum", "pg_attribute", "pg_range"];
const SHOW_STATE: &str =
    "warnings errors status processlist tables databases grants events triggers profiles";

/// True when every statement of `sql` is session SQL. `tagged` means the app named an op for
/// the call: a `SET` or `set_config` that the app tags can hold request values, so it stays with
/// its op, and the support list cannot fill up with one entry for each request.
#[must_use]
pub fn is_session_sql(sql: &str, tagged: bool) -> bool {
    let text = without_comments(sql).to_ascii_lowercase();
    let mut statements = text.split(';').map(str::trim).filter(|s| !s.is_empty()).peekable();
    statements.peek().is_some() && statements.all(|s| is_session_statement(s, tagged))
}

fn is_session_statement(statement: &str, tagged: bool) -> bool {
    let words = statement.split_whitespace().collect::<Vec<_>>().join(" ");
    let s = words.as_str();
    if RESETS.iter().any(|prefix| s.starts_with(prefix)) {
        return true;
    }
    if let Some(rest) = s.strip_prefix("show ") {
        let one_word = !rest.contains(' ') && !SHOW_STATE.split(' ').any(|word| word == rest);
        return one_word || SHOW_SETTINGS.iter().any(|form| rest.starts_with(form));
    }
    // A type lookup: the catalog changes only with the schema.
    if (s.starts_with("select ") || s.starts_with("with "))
        && TYPE_CATALOGS.iter().any(|catalog| s.contains(catalog))
    {
        return true;
    }
    let values = s.starts_with("set ") || s.contains("set_config(");
    if values && tagged {
        return false;
    }
    s.starts_with("set ") || (s.starts_with("select ") && reads_only_session(s))
}

/// A `SELECT` with no `FROM` that calls only session functions or reads `@@` variables.
fn reads_only_session(select: &str) -> bool {
    if select.contains(" from ") {
        return false;
    }
    let mut session = select.contains("@@");
    for (at, _) in select.match_indices('(') {
        let head = &select[..at];
        let start =
            head.rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).map_or(0, |i| i + 1);
        match &head[start..] {
            "" => {}
            name if SESSION_FUNCTIONS.split_whitespace().any(|f| f == name) => session = true,
            _ => return false,
        }
    }
    session
}

/// The prepared statements that a Postgres statement removes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Released {
    One(String),
    All,
}

/// What `DEALLOCATE [PREPARE] <name>`, `DEALLOCATE [PREPARE] ALL`, or `DISCARD ALL` removes.
/// `None` for all other SQL, also for one of these beside other statements.
pub(crate) fn released_statements(sql: &str) -> Option<Released> {
    // Most SQL ends here, before the text is copied.
    let start = sql.trim_start().get(..7)?;
    if !["dealloc", "discard"].iter().any(|word| start.eq_ignore_ascii_case(word)) {
        return None;
    }
    let text = sql.trim().trim_end_matches(';').trim_end();
    let (verb, rest) = text.split_once(|c: char| c.is_ascii_whitespace())?;
    let rest = rest.trim_start();
    if verb.eq_ignore_ascii_case("discard") {
        return rest.eq_ignore_ascii_case("all").then_some(Released::All);
    }
    if !verb.eq_ignore_ascii_case("deallocate") {
        return None;
    }
    let name = match rest.split_once(|c: char| c.is_ascii_whitespace()) {
        Some((word, name)) if word.eq_ignore_ascii_case("prepare") => name.trim_start(),
        _ => rest,
    };
    if let Some(quoted) = name.strip_prefix('"').and_then(|name| name.strip_suffix('"')) {
        return Some(Released::One(quoted.replace("\"\"", "\"")));
    }
    // Postgres folds a name without quotes to lower case.
    let name = name.to_ascii_lowercase();
    Some(if name == "all" { Released::All } else { Released::One(name) })
}

/// `sql` without `--` and `/* */` comments, so that a comment cannot hide or split a statement.
fn without_comments(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(at) = rest.find(['-', '/']) {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        if tail.starts_with("--") {
            rest = tail.find('\n').map_or("", |end| &tail[end..]);
        } else if tail.starts_with("/*") {
            rest = tail.find("*/").map_or("", |end| &tail[end + 2..]);
            out.push(' ');
        } else {
            out.push_str(&tail[..1]);
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}
