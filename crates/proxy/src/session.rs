//! Session SQL: the connection setup, catalog lookups, and pool resets that drivers send on
//! their own (`mysql_async` reads `@@max_allowed_packet`, Npgsql loads `pg_type`, asyncpg looks up
//! array types and resets a connection it puts back in the pool). Record mode keeps such a call as
//! support, which replay gives to any connection. A warm pool sends it once, during an earlier
//! request, but a fresh replay process opens new connections and sends it again.
//!
//! Support goes into the capture of every later request, so it must not hold a value of the
//! request that sent it. Only a list of settings with values of a plain form is support, and the
//! rest (`SET app.user_email = ...`, `search_path`, `role`) stays with its own op. Replay answers
//! a `SET` that the capture does not have, see `session_set`.

use reproit_record::Body;

use crate::session_prisma::{names_own_table, reads_signature, sets_formats};
use crate::session_set::{plain, set_config, set_statement};
use crate::sql_scan::{Token, scan};

/// Functions whose result depends only on the server and the session, never on table data.
const SESSION_FUNCTIONS: &[&str] = &[
    "version",
    "current_setting",
    "set_config",
    "pg_advisory_unlock_all",
    "current_schema",
    "current_database",
    "database",
];
/// Names whose value an earlier request can have set on the connection (a schema or a role for
/// each tenant). They are support only before the connection has run any SQL of the app.
const REQUEST_STATE: &[&str] = &[
    "current_schema",
    "database",
    "current_user",
    "current_role",
    "session_user",
    "user",
    "search_path",
    "application_name",
    "role",
    "session_authorization",
    // `SHOW ALL` lists the settings above.
    "all",
];
/// System variables that hold the result of the statement before them.
const LAST_RESULT: &[&str] =
    &["identity", "last_insert_id", "insert_id", "rowcount", "error", "warning_count"];
/// `SHOW` words that read state that changes from call to call.
const SHOW_STATE: &[&str] = &[
    "warnings",
    "errors",
    "status",
    "processlist",
    "tables",
    "databases",
    "grants",
    "events",
    "triggers",
    "profiles",
];
/// The catalogs that drivers read to learn types: asyncpg and Npgsql `pg_type`, and `sqlx` also
/// the labels of an enum, the fields of a composite, and the element of a range.
const TYPE_CATALOGS: &[&str] = &["pg_type", "pg_enum", "pg_attribute", "pg_range"];
/// Catalogs that those lookups join. None holds table data or SQL of other sessions.
const SCHEMA_CATALOGS: &[&str] = &[
    "pg_namespace",
    "pg_class",
    "pg_proc",
    "pg_constraint",
    "pg_index",
    "pg_collation",
    "pg_description",
    "pg_attrdef",
    "pg_extension",
];

/// Decides for each call of one connection whether it is support.
#[derive(Debug, Default)]
pub(crate) struct Session {
    /// The connection has run SQL of the app, so its state can come from a request.
    used: bool,
}

impl Session {
    /// True when every statement of `sql` is session SQL that holds no value of a request.
    /// `tagged` means the app named an op for the call, so its `SET` stays with that op.
    pub(crate) fn is_support(&self, sql: &str, params: &[Option<Body>], tagged: bool) -> bool {
        if sets_formats(sql, params) {
            return true;
        }
        let Some(tokens) = scan(sql) else { return false };
        let mut cursor = Cursor::new(&tokens);
        let mut found = false;
        while !cursor.skip_separators() {
            let call = Statement { params, tagged, fresh: !self.used };
            if !call.is_session(&mut cursor) {
                return false;
            }
            found = true;
        }
        found
    }

    /// Notes that the connection ran SQL that is not support.
    pub(crate) fn ran_app_sql(&mut self) {
        self.used = true;
    }
}

/// `Session::is_support` for the first call of a connection, without parameters.
#[must_use]
pub fn is_session_sql(sql: &str, tagged: bool) -> bool {
    Session::default().is_support(sql, &[], tagged)
}

/// True when a comment of `sql` can hold a value. sqlcommenter adds the route of the request to
/// each statement, so also to a `BEGIN`.
pub(crate) fn has_comment_value(sql: &str) -> bool {
    scan(sql).is_none()
}

/// True when `sql` has a literal, which can be a value of a request. `quoted_text` is for
/// MySQL, where double quotes hold a string.
pub(crate) fn has_literal(sql: &str, quoted_text: bool) -> bool {
    scan(sql).is_none_or(|tokens| {
        tokens.iter().any(|token| match token {
            Token::Text(_) | Token::Number(_) => true,
            Token::Quoted(_) => quoted_text,
            _ => false,
        })
    })
}

/// A position in the tokens of a call.
pub(crate) struct Cursor<'a> {
    rest: &'a [Token],
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(rest: &'a [Token]) -> Self {
        Self { rest }
    }

    pub(crate) fn peek(&self) -> Option<&'a Token> {
        self.rest.first()
    }

    pub(crate) fn next(&mut self) -> Option<&'a Token> {
        let (first, rest) = self.rest.split_first()?;
        self.rest = rest;
        Some(first)
    }

    /// Takes the words of `phrase` when they are next.
    pub(crate) fn eat(&mut self, phrase: &str) -> bool {
        let words = phrase.split(' ').count();
        let same = self.rest.len() >= words
            && self.rest.iter().zip(phrase.split(' ')).all(|(token, want)| token.is_word(want));
        if same {
            self.rest = &self.rest[words..];
        }
        same
    }

    pub(crate) fn eat_symbol(&mut self, want: char) -> bool {
        let same = self.peek() == Some(&Token::Symbol(want));
        if same {
            self.rest = &self.rest[1..];
        }
        same
    }

    /// Takes a comma and the value after it. A comma before the next assignment of a `SET`
    /// (`a = 1, b = 2` or `..., NAMES utf8mb4`) stays.
    pub(crate) fn list_value(&mut self) -> Option<&'a str> {
        let [Token::Symbol(','), value, rest @ ..] = self.rest else { return None };
        let assigns = matches!(rest.first(), Some(Token::Symbol('=' | ':' | '.')));
        let text = match value {
            Token::Text(text) | Token::Number(text) => text,
            Token::Word(name) | Token::Quoted(name)
                if !assigns && !value.is_word_in(&["names", "session", "local"]) =>
            {
                name
            }
            _ => return None,
        };
        self.rest = rest;
        Some(text)
    }

    /// True at the end of a statement.
    pub(crate) fn at_end(&self) -> bool {
        matches!(self.peek(), None | Some(Token::Symbol(';')))
    }

    /// Skips `;`. True when no statement is left.
    pub(crate) fn skip_separators(&mut self) -> bool {
        while self.eat_symbol(';') {}
        self.rest.is_empty()
    }

    /// The rest of the statement.
    fn statement(&mut self) -> &'a [Token] {
        let end = self.rest.iter().position(|token| *token == Token::Symbol(';'));
        let (statement, rest) = self.rest.split_at(end.unwrap_or(self.rest.len()));
        self.rest = rest;
        statement
    }
}

impl Token {
    pub(crate) fn name(&self) -> Option<&str> {
        match self {
            Self::Word(name) | Self::Quoted(name) => Some(name),
            _ => None,
        }
    }

    pub(crate) fn is_word(&self, want: &str) -> bool {
        matches!(self, Self::Word(word) if word == want)
    }

    fn is_word_in(&self, list: &[&str]) -> bool {
        matches!(self, Self::Word(word) if list.contains(&word.as_str()))
    }
}

/// What the rules need to know of the call that a statement is in.
struct Statement<'a> {
    params: &'a [Option<Body>],
    tagged: bool,
    fresh: bool,
}

impl Statement<'_> {
    fn is_session(&self, cursor: &mut Cursor<'_>) -> bool {
        if cursor.eat("set") {
            // SQL Server drivers send `SET` statements with no `;` between them.
            return !self.tagged
                && set_statement(cursor, self.params).is_some_and(|set| set.harmless)
                && (cursor.at_end() || cursor.peek().is_some_and(|next| next.is_word("set")));
        }
        let statement = cursor.statement();
        let Some((verb, rest)) = statement.split_first() else { return false };
        let Token::Word(verb) = verb else { return false };
        match verb.as_str() {
            "discard" | "reset" | "deallocate" => names_only(rest),
            "close" => matches!(rest, [all] if all.is_word("all")),
            // A channel can have the name of a user.
            "unlisten" => rest == [Token::Symbol('*')],
            "show" => self.shows_settings(rest),
            "select" | "with" if statement.iter().any(|token| token.is_word("from")) => {
                self.reads_type_catalogs(statement) || reads_signature(statement, self.params)
            }
            "select" => self.reads_only_session(rest),
            _ => false,
        }
    }

    /// `SHOW` forms that read settings: MySQL lists, and the Postgres settings with spaces in
    /// their names (`SQLAlchemy` reads the isolation level when it connects).
    fn shows_settings(&self, rest: &[Token]) -> bool {
        let state = |token: &Token| token.is_word_in(REQUEST_STATE);
        match rest {
            [Token::Word(_)] if rest[0].is_word_in(SHOW_STATE) => false,
            [Token::Word(_)] => self.fresh || !state(&rest[0]),
            _ => {
                let mut form = Cursor::new(rest);
                let _ = form.eat("session") || form.eat("global");
                if form.eat("variables") || form.eat("collation") {
                    // The whole list holds `last_insert_id`. `MySql.Data` reads it when it connects.
                    let named = |t: &Token| {
                        matches!(t, Token::Text(name) if plain(name, "_%")
                        && !LAST_RESULT.contains(&name.to_ascii_lowercase().as_str()))
                    };
                    let texts = || form.rest.iter().filter(|t| matches!(t, Token::Text(_)));
                    let words = form.rest.iter().all(|t| {
                        matches!(
                            t,
                            Token::Word(_) | Token::Text(_) | Token::Symbol('=' | '(' | ')' | ',')
                        )
                    });
                    return words && texts().all(named) && (self.fresh || texts().count() > 0);
                }
                let mut form = Cursor::new(rest);
                (form.eat("transaction isolation level")
                    || form.eat("transaction read only")
                    || form.eat("transaction deferrable")
                    || form.eat("time zone")
                    || self.fresh && form.eat("session authorization"))
                    && form.rest.is_empty()
            }
        }
    }

    /// A `SELECT` with no `FROM` that calls only session functions or reads `@@` variables.
    fn reads_only_session(&self, select: &[Token]) -> bool {
        let mut cursor = Cursor::new(select);
        let mut session = false;
        while let Some(token) = cursor.next() {
            match token {
                Token::System(name) if !LAST_RESULT.contains(&name.as_str()) => session = true,
                Token::Word(name) if cursor.eat_symbol('(') => {
                    if !token.is_word_in(SESSION_FUNCTIONS)
                        || !self.fresh && token.is_word_in(REQUEST_STATE)
                        || !self.session_arguments(name, &mut cursor)
                    {
                        return false;
                    }
                    session = true;
                }
                Token::Word(_) if self.fresh || !token.is_word_in(REQUEST_STATE) => {}
                Token::Number(_) | Token::Symbol(_) => {}
                _ => return false,
            }
        }
        session
    }

    /// The arguments of a session function, after its `(`.
    fn session_arguments(&self, function: &str, cursor: &mut Cursor<'_>) -> bool {
        match function {
            "set_config" => {
                !self.tagged && set_config(cursor, self.params).is_some_and(|set| set.harmless)
            }
            "current_setting" => {
                let Some(Token::Text(name)) = cursor.next() else { return false };
                let known = !name.contains('.')
                    && plain(name, "_")
                    && (self.fresh || !REQUEST_STATE.contains(&name.to_ascii_lowercase().as_str()));
                known
                    && (!cursor.eat_symbol(',') || cursor.next().is_some())
                    && cursor.eat_symbol(')')
            }
            // `current_schema()` and the others take none.
            _ => cursor.eat_symbol(')'),
        }
    }

    /// A type lookup, whose reply changes only with the schema: it reads type catalogs and
    /// nothing else, and its literals and parameters are type names and OIDs.
    fn reads_type_catalogs(&self, statement: &[Token]) -> bool {
        const NOT_LOOKUP: &[&str] =
            &["insert", "update", "delete", "merge", "into", "set_config", "current_setting"];
        let harmless = |token: &Token| match token {
            Token::Text(text) => plain(text, CATALOG_CHARS),
            Token::Quoted(name) => plain(name, "_ "),
            Token::Variable | Token::System(_) => false,
            _ => !token.is_word_in(NOT_LOOKUP),
        };
        statement.iter().all(harmless)
            && self.params.iter().flatten().all(is_type_param)
            && tables(statement).is_some_and(|tables| {
                (tables.iter().any(|t| TYPE_CATALOGS.contains(t)) || names_own_table(self.params))
                    && tables
                        .iter()
                        .all(|t| TYPE_CATALOGS.contains(t) || SCHEMA_CATALOGS.contains(t))
            })
    }
}

/// The characters of type names, enum labels in lookups, and OID lists, beside letters and digits.
const CATALOG_CHARS: &str = "_ .,-+*%^$\"(){}[]";

/// A type name, or OIDs in text or in binary: 4 bytes, or an array of element type `oid` (26).
pub(crate) fn is_type_param(param: &Body) -> bool {
    let Ok(bytes) = param.to_bytes() else { return false };
    let oids = bytes.get(8..12) == Some(&26u32.to_be_bytes()[..]);
    bytes.len() == 4 || oids || std::str::from_utf8(&bytes).is_ok_and(|t| plain(t, CATALOG_CHARS))
}

/// `RESET`, `DISCARD`, and `DEALLOCATE` take names. A name in quotes can hold any text.
fn names_only(rest: &[Token]) -> bool {
    !rest.is_empty()
        && rest.iter().all(|token| match token {
            Token::Quoted(name) => plain(name, "_"),
            Token::Word(_) | Token::Symbol('.') => true,
            _ => false,
        })
}

/// The tables that the `FROM` and `JOIN` parts of a statement read, without its own CTEs.
/// `None` when a part has a form that this does not know.
fn tables(statement: &[Token]) -> Option<Vec<&str>> {
    let mut found: Vec<&str> = Vec::new();
    let mut ctes: Vec<&str> = Vec::new();
    // One entry for each open parenthesis: true while a comma there separates tables.
    let mut lists = vec![false];
    let mut at = 0;
    while let Some(token) = statement.get(at) {
        at += 1;
        let table_next = match token {
            Token::Symbol('(') => {
                lists.push(false);
                false
            }
            Token::Symbol(')') => {
                lists.pop();
                // The test SQL of a driver can be cut, but never closes more than it opened.
                lists.last()?;
                false
            }
            Token::Symbol(',') => *lists.last()?,
            Token::Word(word) => match word.as_str() {
                "from" | "join" => {
                    *lists.last_mut()? = true;
                    true
                }
                "where" | "group" | "order" | "having" | "limit" | "union" | "select" | "on" => {
                    // A comma in `ON` is inside parentheses, but a table can follow the condition.
                    *lists.last_mut()? = word == "on";
                    false
                }
                _ => {
                    ctes.extend(cte_name(statement, at).then_some(word.as_str()));
                    false
                }
            },
            _ => false,
        };
        if !table_next {
            continue;
        }
        while statement.get(at).is_some_and(|t| t.is_word_in(&["lateral", "only"])) {
            at += 1;
        }
        // A subquery: its own `FROM` is found when the loop gets there.
        if statement.get(at) == Some(&Token::Symbol('(')) {
            continue;
        }
        let name = |at: usize| statement.get(at)?.name();
        let mut table = name(at)?;
        at += 1;
        if statement.get(at) == Some(&Token::Symbol('.')) {
            if table != "pg_catalog" {
                return None;
            }
            table = name(at + 1)?;
            at += 2;
        }
        if statement.get(at) == Some(&Token::Symbol('(')) {
            return None;
        }
        found.push(table);
    }
    found.retain(|table| !ctes.contains(table));
    Some(found)
}

/// True when the word before `at` names a CTE: `name AS (` or `name (columns) AS (`.
fn cte_name(statement: &[Token], mut at: usize) -> bool {
    if statement.get(at) == Some(&Token::Symbol('(')) {
        let close = statement[at..].iter().position(|token| *token == Token::Symbol(')'));
        at += close.map_or(0, |close| close + 1);
    }
    let mut after = Cursor::new(statement.get(at..).unwrap_or_default());
    let named = after.eat("as");
    let _ = after.eat("materialized") || after.eat("not materialized");
    named && after.eat_symbol('(')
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
