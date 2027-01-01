//! `SET` and `set_config`: which of them hold no value of a request, so that every capture may
//! have them, and what replay answers to one that the capture does not have. Record keeps a
//! `SET` with any other name or value in the capture of its own op only. A fresh replay process
//! can still send it, for example from a pool hook that ran in production for another request.

use reproit_record::{Answer, Body, Call, MssqlKind, PgType};

use crate::mysql_codec::placeholder_count;
use crate::session::Cursor;
use crate::sql_scan::{Token, scan};

/// Settings of connection setup whose legal values are numbers, switches, and names that the
/// server defines, in Postgres, MySQL, and SQL Server. `search_path`, `role`, and
/// `application_name` are not here, because apps set them for each tenant or user.
const HARMLESS: &str = "client_encoding timezone datestyle intervalstyle extra_float_digits \
    bytea_output standard_conforming_strings escape_string_warning backslash_quote \
    client_min_messages statement_timeout lock_timeout idle_in_transaction_session_timeout \
    idle_session_timeout transaction_timeout jit geqo synchronous_commit row_security work_mem \
    plan_cache_mode default_transaction_isolation default_transaction_read_only \
    default_transaction_deferrable transaction_isolation transaction_read_only lc_messages \
    lc_monetary lc_numeric lc_time xmloption check_function_bodies \
    autocommit sql_mode time_zone character_set_client character_set_connection \
    character_set_results collation_connection sql_auto_is_null sql_safe_updates \
    sql_select_limit sql_big_selects foreign_key_checks unique_checks wait_timeout \
    interactive_timeout net_read_timeout net_write_timeout max_execution_time tx_isolation \
    tx_read_only innodb_lock_wait_timeout lock_wait_timeout group_concat_max_len \
    lc_time_names optimizer_switch default_storage_engine \
    ansi_nulls ansi_null_dflt_on ansi_null_dflt_off ansi_padding ansi_warnings ansi_defaults \
    arithabort arithignore concat_null_yields_null cursor_close_on_commit datefirst dateformat \
    deadlock_priority implicit_transactions language nocount numeric_roundabort \
    quoted_identifier rowcount textsize xact_abort";

/// The setting that stands for the transaction modes of a `SET [SESSION] TRANSACTION`.
const TRANSACTION_MODES: &str = "transaction modes";

/// pgjdbc sets `application_name` on every new connection. Only its own fixed text is harmless.
const JDBC_APPLICATION: &str = "PostgreSQL JDBC Driver";

/// The settings that one `SET` or `set_config` names, and whether it holds no request value.
#[derive(Debug, Default)]
pub(crate) struct Set {
    pub(crate) harmless: bool,
    /// Each name with its first value, when that is written in the SQL or in a parameter.
    settings: Vec<(String, Option<String>)>,
}

/// True for a short text of letters, digits, and `extra`. An email address, a JSON text, or a
/// token with other signs is not plain.
pub(crate) fn plain(text: &str, extra: &str) -> bool {
    text.len() <= 256 && text.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

/// The value of a setting such as `+00:00`, `America/New_York`, or `ISO, MDY`.
pub(crate) fn plain_value(text: &str) -> bool {
    plain(text, "_ ,.:/+-")
}

fn plain_params(params: &[Option<Body>]) -> bool {
    params
        .iter()
        .flatten()
        .all(|p| p.to_bytes().is_ok_and(|bytes| std::str::from_utf8(&bytes).is_ok_and(plain_value)))
}

impl Set {
    fn new(name: &str, value: Option<String>, plain: bool) -> Self {
        let driver = name == "application_name" && value.as_deref() == Some(JDBC_APPLICATION);
        let harmless = plain && (driver || HARMLESS.split_whitespace().any(|known| known == name));
        Self { harmless, settings: vec![(name.to_owned(), value)] }
    }

    fn fixed(name: &str) -> Self {
        Self { harmless: true, settings: vec![(name.to_owned(), None)] }
    }
}

/// Reads the statement after its `SET`, up to its end. `None` when it is not only a `SET`, for
/// example `SET NOCOUNT ON INSERT ...` in SQL Server.
pub(crate) fn set_statement(cursor: &mut Cursor<'_>, params: &[Option<Body>]) -> Option<Set> {
    let mut all = Set { harmless: true, settings: Vec::new() };
    loop {
        let set = assignment(cursor, params)?;
        all.harmless &= set.harmless;
        all.settings.extend(set.settings);
        if !cursor.eat_symbol(',') {
            break;
        }
    }
    let done = cursor.at_end() || cursor.peek().is_some_and(|next| next.is_word("set"));
    done.then_some(all)
}

fn assignment(cursor: &mut Cursor<'_>, params: &[Option<Body>]) -> Option<Set> {
    if cursor.eat("session characteristics as transaction") {
        return Some(transaction_modes(cursor));
    }
    if cursor.eat("transaction") {
        return Some(changed_transaction(cursor));
    }
    if cursor.eat("session authorization default") {
        return Some(Set::fixed("session_authorization"));
    }
    if cursor.eat("constraints all deferred") || cursor.eat("constraints all immediate") {
        return Some(Set::fixed("constraints"));
    }
    let _ = cursor.eat("session") || cursor.eat("local");
    // MySQL takes a scope before the transaction modes too.
    if cursor.eat("transaction") {
        return Some(changed_transaction(cursor));
    }
    if cursor.eat("role none") {
        return Some(Set::fixed("role"));
    }
    if cursor.eat("time zone") {
        let _ = cursor.eat("interval");
        let set = values(cursor, params, "timezone")?;
        let _ = cursor.eat("hour to minute");
        return Some(set);
    }
    if cursor.eat("names") || cursor.eat("character set") || cursor.eat("charset") {
        let mut set = values(cursor, params, "client_encoding")?;
        if cursor.eat("collate") {
            set.harmless &= values(cursor, params, "collation_connection")?.harmless;
        }
        return Some(set);
    }
    let name = match cursor.next()? {
        Token::Word(name) | Token::Quoted(name) | Token::System(name) => {
            let mut name = name.to_ascii_lowercase();
            // A setting of the app or of an extension: `app.user_id`.
            while cursor.eat_symbol('.') {
                let (Token::Word(part) | Token::Quoted(part)) = cursor.next()? else { return None };
                name = format!("{name}.{}", part.to_ascii_lowercase());
            }
            name
        }
        Token::Variable => "@".to_owned(),
        _ => return None,
    };
    // `name = value`, `name TO value`, `@name := value`, or in SQL Server `name value`.
    let _ = cursor.eat_symbol(':');
    let _ = cursor.eat_symbol('=') || cursor.eat("to");
    values(cursor, params, &name)
}

/// `ISOLATION LEVEL ...`, `READ ONLY`, and `DEFERRABLE`, which have no free text.
fn transaction_modes(cursor: &mut Cursor<'_>) -> Set {
    const WORDS: &[&str] = &[
        "isolation",
        "level",
        "read",
        "write",
        "only",
        "committed",
        "uncommitted",
        "repeatable",
        "serializable",
        "snapshot",
        "not",
        "deferrable",
    ];
    while let Some(Token::Word(word)) = cursor.peek() {
        if !WORDS.contains(&word.as_str()) {
            break;
        }
        cursor.next();
        cursor.eat_symbol(',');
    }
    Set::fixed("transaction")
}

/// As [`transaction_modes`], for a `SET` that replay must not answer by itself.
fn changed_transaction(cursor: &mut Cursor<'_>) -> Set {
    let mut set = transaction_modes(cursor);
    set.settings.push((TRANSACTION_MODES.to_owned(), None));
    set
}

/// The value of `name`: one, or a list such as `ISO, MDY`.
fn values(cursor: &mut Cursor<'_>, params: &[Option<Body>], name: &str) -> Option<Set> {
    if cursor.eat("default") {
        return Some(Set::fixed(name));
    }
    let (first, mut harmless) = value(cursor, params)?;
    // `SET a = 1, b = 2` and `SET DateStyle = ISO, MDY` part at what follows the comma.
    while let Some(more) = cursor.list_value() {
        harmless &= plain_value(more);
    }
    Some(Set::new(name, first, harmless))
}

/// One value with its text, when the call has it, and whether it is plain.
fn value(cursor: &mut Cursor<'_>, params: &[Option<Body>]) -> Option<(Option<String>, bool)> {
    let sign = cursor.eat_symbol('-') || cursor.eat_symbol('+');
    Some(match cursor.next()? {
        Token::Word(text) | Token::Text(text) | Token::Quoted(text) if !sign => {
            // `sqlx` adds modes to the current ones: `(SELECT CONCAT(@@sql_mode, ',ANSI'))`.
            if text == "concat" {
                return Some((None, concat_modes(cursor)?));
            }
            (Some(text.clone()), plain_value(text))
        }
        Token::Number(text) => (Some(text.clone()), true),
        Token::Param => {
            let [Some(only)] = params else { return Some((None, plain_params(params))) };
            let text = only.to_bytes().ok().and_then(|bytes| String::from_utf8(bytes).ok());
            (text, plain_params(params))
        }
        Token::Symbol('(') if cursor.eat("select concat") => {
            let plain = concat_modes(cursor)?;
            cursor.eat_symbol(')').then_some((None, plain))?
        }
        Token::System(_) | Token::Variable => (None, false),
        _ => return None,
    })
}

/// The arguments of `CONCAT(@@sql_mode, ',...')`, after the function name.
fn concat_modes(cursor: &mut Cursor<'_>) -> Option<bool> {
    let mut plain = cursor.eat_symbol('(').then_some(true)?;
    loop {
        plain &= match cursor.next()? {
            Token::System(name) => name == "sql_mode",
            Token::Text(text) => plain_value(text),
            _ => return None,
        };
        if cursor.eat_symbol(')') {
            return Some(plain);
        }
        cursor.eat_symbol(',').then_some(())?;
    }
}

/// The arguments of `set_config`, after its `(`. An empty value clears a setting, so it is
/// harmless for any name.
pub(crate) fn set_config(cursor: &mut Cursor<'_>, params: &[Option<Body>]) -> Option<Set> {
    let Token::Text(name) = cursor.next()? else { return None };
    let name = name.to_ascii_lowercase();
    cursor.eat_symbol(',').then_some(())?;
    let (text, value_plain) = value(cursor, params)?;
    while cursor.eat_symbol(':') {
        cursor.next()?; // A cast, such as `$1::text`.
    }
    cursor.eat_symbol(',').then_some(())?;
    cursor.next()?;
    cursor.eat_symbol(')').then_some(())?;
    let clears = text.as_deref() == Some("") && plain(&name, "_.");
    let mut set = Set::new(&name, text, value_plain);
    set.harmless |= clears;
    Some(set)
}

/// A call that only changes settings of its session, as replay sees it.
#[derive(Debug, PartialEq, Eq)]
pub struct SessionSet {
    /// The settings, in lower case.
    pub names: Vec<String>,
    /// The first schema of the `search_path` that it sets.
    pub schema: Option<String>,
    /// What the server answers.
    pub answer: Answer,
}

impl SessionSet {
    /// True when a `SET TRANSACTION` or `SET SESSION TRANSACTION` is among the statements. It can
    /// change what the queries of the request see, so only a recorded one gets a reply.
    #[must_use]
    pub fn changes_transaction(&self) -> bool {
        self.names.iter().any(|name| name == TRANSACTION_MODES)
    }
}

/// The settings that `call` changes and the reply of the server, or `None` for a call that does
/// anything else.
#[must_use]
pub fn session_set(call: &Call) -> Option<SessionSet> {
    let (sql, params, runs) = sql_of(call)?;
    let tokens = scan(sql)?;
    let mut cursor = Cursor::new(&tokens);
    let mut settings = Vec::new();
    let mut config = None;
    if matches!(call, Call::Postgres { .. }) && cursor.eat("select set_config") {
        cursor.eat_symbol('(').then_some(())?;
        let mut set = set_config(&mut cursor, &params)?;
        let column = if cursor.eat("as") { cursor.next()?.name()? } else { "set_config" };
        config = Some((column.to_owned(), set.settings.first()?.1.clone()));
        settings.append(&mut set.settings);
        cursor.skip_separators().then_some(())?;
    } else {
        while !cursor.skip_separators() {
            cursor.eat("set").then_some(())?;
            settings.append(&mut set_statement(&mut cursor, &params)?.settings);
        }
    }
    if settings.is_empty() {
        return None;
    }
    let schema = settings.iter().find(|(name, _)| name == "search_path");
    let schema = schema.and_then(|(_, value)| value.clone()).and_then(|path| {
        let mut schemas = path.split(',').map(|name| name.trim().trim_matches('"').to_owned());
        schemas.find(|name| !name.is_empty() && name != "$user")
    });
    let answer = match (call, config) {
        (Call::Postgres { .. }, Some((column, value))) => {
            // A prepare has no value yet, and its reply has no row.
            rows(column, if runs { Some(value?) } else { None })
        }
        (Call::Postgres { .. }, None) => {
            Answer::Rows { columns: vec![], types: vec![], rows: vec![], command: "SET".to_owned() }
        }
        (Call::Mysql { .. }, _) if runs => Answer::MysqlOk { affected_rows: 0, last_insert_id: 0 },
        (Call::Mysql { .. }, _) => Answer::MysqlPrepared { params: placeholder_count(sql) },
        _ => Answer::MssqlOk { affected_rows: 0 },
    };
    Some(SessionSet { names: settings.into_iter().map(|(name, _)| name).collect(), schema, answer })
}

/// The reply to `SELECT current_schema()` on a connection whose `search_path` starts with
/// `schema`. `SQLAlchemy` asks for it once, after a pool hook that sets the path.
#[must_use]
pub fn schema_answer(call: &Call, schema: &str) -> Option<Answer> {
    let (sql, _, runs) = sql_of(call)?;
    let postgres = matches!(call, Call::Postgres { .. });
    let sql = sql.trim().trim_end_matches(';');
    (postgres && sql.eq_ignore_ascii_case("select current_schema()"))
        .then(|| rows("current_schema".to_owned(), runs.then(|| schema.to_owned())))
}

fn rows(column: String, value: Option<String>) -> Answer {
    let rows: Vec<_> = value.into_iter().map(|value| vec![Some(value)]).collect();
    let command = format!("SELECT {}", rows.len());
    Answer::Rows { columns: vec![column], types: vec![PgType::Text], rows, command }
}

/// The SQL and parameters of a call with one statement text, and whether it runs.
fn sql_of(call: &Call) -> Option<(&str, Vec<Option<Body>>, bool)> {
    match call {
        Call::Postgres { steps } => {
            let last = steps.last()?;
            let one = steps.iter().all(|step| step.sql == last.sql);
            one.then(|| (last.sql.as_str(), last.params.clone(), last.execute))
        }
        Call::Mysql { sql, params, execute } => Some((sql, params.clone(), *execute)),
        Call::Mssql { kind: MssqlKind::Batch | MssqlKind::Executesql, sql, .. } => {
            Some((sql, Vec::new(), true))
        }
        _ => None,
    }
}
