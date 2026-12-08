//! Column names for positional SQL parameters, read from the SQL text. A
//! value bound as `$1` has no name, so the name rules miss it. Only two
//! simple forms are read: `INSERT INTO t (a, b) VALUES ($1, $2), ...` and
//! `a = $1` (in `SET` and `WHERE`). Other SQL gives no names. Postgres
//! numbers its parameters (`$1`). MySQL binds `?` in order, and its `??` (an
//! identifier) takes a value too.

use reproit_record::System;
use reproit_record::effect::{PERSON_TABLES, is_person_table};

use super::journal::holds_word;

/// Longer SQL is not read.
const MAX_SQL_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq)]
enum Token<'a> {
    Word(&'a str),
    /// `$n` or a MySQL `?`, as an index from 0.
    Param(usize),
    Punct(u8),
    /// A literal or an operator.
    Other,
}

/// The column of each parameter that has one, as (index from 0, name).
pub(crate) fn param_names(system: System, sql: &str) -> Vec<(usize, &str)> {
    let Some(tokens) = tokens(sql, system) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for window in tokens.windows(3) {
        if let [Token::Word(name), Token::Punct(b'='), Token::Param(index)] = window {
            names.push((*index, *name));
        }
    }
    names.extend(insert_names(&tokens).unwrap_or_default());
    names
}

/// True when `FROM`, `INTO`, `UPDATE`, or `JOIN` names a table of people
/// (decision 234), also as `schema.table`.
pub(crate) fn on_person_table(system: System, sql: &str) -> bool {
    // SQL that this reader cannot read counts when it holds the word.
    let Some(tokens) = tokens(sql, system) else {
        return holds_word(sql.as_bytes(), PERSON_TABLES);
    };
    let names = |at: usize| ["from", "into", "update", "join"].map(|w| keyword(tokens.get(at), w));
    let table = |at: usize| (table_name(&tokens[at + 1..]).pop()).is_some_and(is_person_table);
    (0..tokens.len()).any(|at| names(at).contains(&true) && table(at))
}

/// `None` for SQL that is too long or has text this reader does not know:
/// a comment or a dollar-quoted string can hold any text. In MySQL a
/// backslash in a string can escape its quote, and a `?` in a string is a
/// placeholder only for some drivers, so either gives `None`.
fn tokens(sql: &str, system: System) -> Option<Vec<Token<'_>>> {
    let bytes = sql.as_bytes();
    if bytes.len() > MAX_SQL_BYTES {
        return None;
    }
    let mysql = system == System::Mysql;
    let mut tokens = Vec::new();
    let (mut at, mut next_param) = (0, 0);
    while let Some(&byte) = bytes.get(at) {
        let start = at;
        at += 1;
        let run = |from: usize, keep: &dyn Fn(u8) -> bool| {
            from + bytes[from..].iter().take_while(|b| keep(**b)).count()
        };
        let token = match byte {
            b if b.is_ascii_whitespace() => continue,
            b'-' if bytes.get(at) == Some(&b'-') => return None,
            b'/' if bytes.get(at) == Some(&b'*') => return None,
            b'#' if mysql => return None,
            b'\'' | b'"' | b'`' if mysql || byte != b'`' => {
                // A doubled quote inside is an escape: two tokens, no harm.
                at += memchr::memchr(byte, &bytes[at..])? + 1;
                let inside = &sql[start + 1..at - 1];
                match byte {
                    b'`' if mysql => Token::Word(inside),
                    b'"' if !mysql => Token::Word(inside),
                    _ if mysql && inside.contains(['\\', '?']) => return None,
                    _ => Token::Other,
                }
            }
            b'?' if mysql => {
                next_param += 1;
                if bytes.get(at) == Some(&b'?') {
                    at += 1;
                    Token::Other
                } else {
                    Token::Param(next_param - 1)
                }
            }
            b'$' if !mysql => {
                at = run(at, &|b| b.is_ascii_digit());
                let index: usize = sql[start + 1..at].parse().ok()?;
                Token::Param(index.checked_sub(1)?)
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                at = run(at, &|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$');
                Token::Word(&sql[start..at])
            }
            b'(' | b')' | b',' | b'=' | b'.' => Token::Punct(byte),
            _ => Token::Other,
        };
        tokens.push(token);
    }
    Some(tokens)
}

/// The parameters of `INSERT INTO t (columns) VALUES (row), (row)` whose
/// rows hold only single tokens.
fn insert_names<'a>(tokens: &[Token<'a>]) -> Option<Vec<(usize, &'a str)>> {
    let start = (0..tokens.len())
        .find(|&i| keyword(tokens.get(i), "insert") && keyword(tokens.get(i + 1), "into"))?;
    let mut at = start + 2;
    while matches!(tokens.get(at), Some(Token::Word(_) | Token::Punct(b'.'))) {
        at += 1;
    }
    let (columns, next) = list(tokens, at)?;
    let column = |token: &Token<'a>| match token {
        Token::Word(name) => Some(*name),
        _ => None,
    };
    let columns: Vec<&str> = columns.iter().map(column).collect::<Option<_>>()?;
    keyword(tokens.get(next), "values").then_some(())?;
    let (mut names, mut at) = (Vec::new(), next + 1);
    loop {
        let (row, next) = list(tokens, at)?;
        (row.len() == columns.len()).then_some(())?;
        for (token, name) in row.iter().zip(&columns) {
            if let Token::Param(index) = token {
                names.push((*index, *name));
            }
        }
        match tokens.get(next) {
            Some(Token::Punct(b',')) => at = next + 1,
            _ => return Some(names),
        }
    }
}

/// Words that make `filter` give up: a row could pass the filter without the
/// equality, or come from another table. `BETWEEN` and `CASE` hold an `AND` or
/// a `WHEN` that joins no terms.
const NOT_CONJUNCTIVE: &str = "or join union intersect except using between case";
/// Words that end a `WHERE` condition.
const CONDITION_END: &str = "group having window order limit offset fetch for returning";

/// The filter of a one-table `SELECT`, `UPDATE`, or `DELETE`: its table as
/// written (`users` or `public.users`), and the `column = $n` terms that
/// every row that it reads meets.
#[derive(Debug, PartialEq)]
pub(crate) struct Filter<'a> {
    /// Without the alias.
    pub table: Vec<&'a str>,
    pub terms: Vec<(usize, &'a str)>,
    /// The `WHERE` holds only these terms, and the select list calls no
    /// function that can give no row for a row (`unnest`). So a result with
    /// no row, when no `LIMIT`, `OFFSET`, or `HAVING` cut it, means that no
    /// row had these values.
    pub only_terms: bool,
}

/// `None` for other SQL. The terms are the parameters that it binds with
/// `column = $n` in a term of the `WHERE` that only `AND` and grouping
/// parentheses join, so every returned row holds the value (decision 183).
pub(crate) fn filter(sql: &str) -> Option<Filter<'_>> {
    let tokens = tokens(sql, System::Postgres)?;
    let (from, table_end, start) = one_table_where(&tokens)?;
    let (mut end, mut depth) = (start + 1, 0_usize);
    let is = |at: usize, word: &str| keyword(tokens.get(at), word);
    let ends = |at: usize| CONDITION_END.split_whitespace().any(|w| is(at, w));
    while end < tokens.len() && !(depth == 0 && ends(end)) {
        match tokens[end] {
            Token::Punct(b'(') => depth += 1,
            Token::Punct(b')') => depth = depth.checked_sub(1)?,
            _ => {}
        }
        end += 1;
    }
    let terms = conjunct_bindings(&tokens, start, end);
    let in_term = |at: usize| terms.iter().any(|(_, _, span)| span.contains(&at));
    let joins = |at: usize| is(at, "and") || matches!(tokens[at], Token::Punct(b'(' | b')'));
    let calls = from > 1 && tokens[1..from].contains(&Token::Punct(b'('));
    let only_terms = !calls && (start + 1..end).all(|at| in_term(at) || joins(at));
    Some(Filter {
        table: table_name(&tokens[from + 1..table_end]),
        terms: terms.into_iter().map(|(i, col, _)| (i, col)).collect(),
        only_terms,
    })
}

/// The word before the table, the end of the table, and the `WHERE`, in a
/// statement of one table with no word that can let a row through without a
/// term. An `UPDATE` has no `FROM` or subquery, and its table ends at `SET`.
fn one_table_where(tokens: &[Token]) -> Option<(usize, usize, usize)> {
    let is = |at: usize, word: &str| keyword(tokens.get(at), word);
    let find = |from: usize, word: &str| (from..tokens.len()).find(|&at| is(at, word));
    let count = |word: &str| (0..tokens.len()).filter(|&at| is(at, word)).count();
    let (selects, from) = match () {
        () if is(0, "select") => (1, find(0, "from")?),
        () if is(0, "update") && count("from") == 0 => (0, 0),
        () if is(0, "delete") && is(1, "from") => (0, 1),
        () => return None,
    };
    (count("select") == selects && count("where") == 1).then_some(())?;
    let refused = |at: usize| NOT_CONJUNCTIVE.split_whitespace().any(|w| is(at, w));
    // `IS NOT NULL` is a plain term. Any other `NOT` can wrap a binding.
    let negates = |at: usize| is(at, "not") && !(at > 0 && is(at - 1, "is"));
    if (0..tokens.len()).any(|at| refused(at) || negates(at)) {
        return None;
    }
    let start = find(from, "where")?;
    let table_end = if from == 0 { find(0, "set")? } else { start };
    // One table, maybe with an alias: no comma, no subquery.
    let part = |t: &Token| matches!(t, Token::Word(_) | Token::Punct(b'.'));
    let table = tokens.get(from + 1..table_end);
    let one_table = table.is_some_and(|t| t.iter().all(part));
    (one_table && table_end > from + 1).then_some((from, table_end, start))
}

/// The name parts of `schema.table [AS] [alias]`. Other forms (`ONLY t`)
/// give a name that no table has.
fn table_name<'a>(tokens: &[Token<'a>]) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let mut at = 0;
    while let Some(Token::Word(part)) = tokens.get(at) {
        parts.push(*part);
        if tokens.get(at + 1) != Some(&Token::Punct(b'.')) {
            break;
        }
        at += 2;
    }
    parts
}

/// A term: the parameter index from 0, the column, and its tokens.
type Term<'a> = (usize, &'a str, std::ops::RangeInclusive<usize>);

/// The `column = $n` terms in `tokens[start + 1..end]`, where `start` is the
/// `WHERE`, that only `AND` and grouping parentheses join.
fn conjunct_bindings<'a>(tokens: &[Token<'a>], start: usize, end: usize) -> Vec<Term<'a>> {
    let joins = |at: usize| {
        at == start || keyword(tokens.get(at), "and") || tokens[at] == Token::Punct(b'(')
    };
    // A token after a term or a group that is not `AND` or `)` makes the
    // term an operand: `(id = $1) IS NULL` is true for every other row.
    let closes = |at: usize| {
        let next = tokens.get(at + 1).filter(|_| at + 1 < end);
        next.is_none_or(|t| *t == Token::Punct(b')') || keyword(Some(t), "and"))
    };
    // The open parentheses before each token, and whether each one groups.
    let mut open: Vec<bool> = Vec::new();
    let mut names = Vec::new();
    for at in start + 1..end {
        match tokens[at] {
            Token::Punct(b'(') => open.push(joins(at - 1)),
            Token::Punct(b')') => {
                if open.pop() == Some(true) && !closes(at) {
                    return Vec::new();
                }
            }
            Token::Param(index) if at >= 2 && tokens[at - 1] == Token::Punct(b'=') => {
                let Token::Word(column) = tokens[at - 2] else {
                    continue;
                };
                // `alias.column` and `"schema"."table"."column"` name it too.
                let mut first = at - 2;
                while first >= 2
                    && tokens[first - 1] == Token::Punct(b'.')
                    && matches!(tokens[first - 2], Token::Word(_))
                {
                    first -= 2;
                }
                if first > start && joins(first - 1) && closes(at) && open.iter().all(|g| *g) {
                    names.push((index, column, first..=at));
                }
            }
            _ => {}
        }
    }
    names
}

fn keyword(token: Option<&Token>, word: &str) -> bool {
    matches!(token, Some(Token::Word(w)) if w.eq_ignore_ascii_case(word))
}

/// The single tokens of the list `(a, b, c)` at `at`, and where it ends.
fn list<'a>(tokens: &[Token<'a>], mut at: usize) -> Option<(Vec<Token<'a>>, usize)> {
    (tokens.get(at) == Some(&Token::Punct(b'('))).then_some(())?;
    let mut items = Vec::new();
    loop {
        match tokens.get(at + 1)? {
            Token::Punct(_) => return None,
            item => items.push(*item),
        }
        match tokens.get(at + 2)? {
            Token::Punct(b',') => at += 2,
            Token::Punct(b')') => return Some((items, at + 3)),
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use reproit_record::config::{JsonPath, Redact};
    use reproit_record::{Call, Effect, System, encode_capture};
    use serde_json::{Value, json};

    use super::super::{Redactor, is_masked};
    use super::{MAX_SQL_BYTES, filter, param_names};

    /// Decision 183: only a term that every returned row meets binds a
    /// column, so seeded replay can take the key from the parameter.
    #[test]
    fn equal_bindings_are_terms_that_every_row_meets() {
        let cases: &[(&str, &[(usize, &str)])] = &[
            (
                "SELECT price_cents FROM products WHERE sku = $1",
                &[(0, "sku")],
            ),
            (
                "SELECT a FROM t x WHERE x.org = $1 AND (id = $2 AND n > 3) LIMIT 1",
                &[(0, "org"), (1, "id")],
            ),
            (
                r#"SELECT "public"."p"."a" FROM "public"."p" WHERE ("public"."p"."sku" = $1 AND 1=1) OFFSET $2"#,
                &[(0, "sku")],
            ),
            (
                "SELECT a FROM t WHERE d IS NOT NULL AND id = $1",
                &[(0, "id")],
            ),
            ("SELECT a FROM t WHERE id = $1 OR b = $2", &[]),
            ("SELECT a FROM t WHERE NOT id = $1", &[]),
            ("SELECT a FROM t WHERE NOT (id = $1)", &[]),
            ("SELECT a FROM t WHERE coalesce(id = $1, true)", &[]),
            ("SELECT a FROM t WHERE lower(id) = $1", &[]),
            ("SELECT a FROM t WHERE id = $1 + 1", &[]),
            ("SELECT a FROM t, u WHERE id = $1", &[]),
            ("SELECT a FROM t JOIN u ON u.t = t.id WHERE id = $1", &[]),
            (
                "SELECT a FROM t WHERE b IN (SELECT b FROM u WHERE id = $1)",
                &[],
            ),
            ("UPDATE t SET a = $1 WHERE id = $2", &[(1, "id")]),
            (
                "UPDATE t SET a = $1 WHERE id = $2 RETURNING a",
                &[(1, "id")],
            ),
            (
                "DELETE FROM t WHERE id = $1 AND org = $2",
                &[(0, "id"), (1, "org")],
            ),
            ("UPDATE t SET a = b FROM u WHERE u.id = $1", &[]),
            ("UPDATE t SET a = (SELECT 1) WHERE id = $1", &[]),
            ("DELETE FROM t USING u WHERE id = $1", &[]),
            ("SELECT a FROM t WHERE id = $1 -- note", &[]),
            // A term that is an operand lets other rows through, also
            // when its parameter is null.
            ("SELECT a FROM t WHERE (id = $1) IS NULL", &[]),
            ("SELECT a FROM t WHERE (id = $1) IS NOT TRUE", &[]),
            ("SELECT a FROM t WHERE (id = $1) = false", &[]),
            ("SELECT a FROM t WHERE b BETWEEN 1 AND id = $1", &[]),
            (
                "SELECT a FROM t WHERE CASE WHEN b AND id = $1 THEN true END",
                &[],
            ),
            ("SELECT a FROM t WHERE (b > 1) AND id = $1", &[(0, "id")]),
        ];
        for (sql, expected) in cases {
            let terms = filter(sql).map(|filter| filter.terms).unwrap_or_default();
            assert_eq!(terms, *expected, "{sql}");
        }
    }

    /// Seeded replay finds the column types of a term by the table name.
    #[test]
    fn a_filter_names_its_table_without_the_alias() {
        let names = [
            ("SELECT a FROM users WHERE id = $1", vec!["users"]),
            (
                "SELECT a FROM public.users u WHERE u.id = $1",
                vec!["public", "users"],
            ),
            (
                r#"SELECT a FROM "audit"."Notes" AS n WHERE n.id = $1"#,
                vec!["audit", "Notes"],
            ),
        ];
        for (sql, table) in names {
            let found = filter(sql).unwrap();
            assert_eq!(found.table, table, "{sql}");
            assert_eq!(found.terms, [(0, "id")], "{sql}");
            assert!(found.only_terms, "{sql}");
        }
        assert_eq!(filter("SELECT a FROM t, u WHERE id = $1"), None);
        // Another condition or a function in the select list can give no
        // row although a row has the key.
        for sql in [
            "SELECT a FROM t WHERE id = $1 AND deleted = false",
            "SELECT a FROM t WHERE (id = $1 AND b IS NOT NULL)",
            "SELECT unnest(a) FROM t WHERE id = $1",
        ] {
            assert!(!filter(sql).unwrap().only_terms, "{sql}");
        }
        assert!(
            filter("SELECT a FROM t WHERE (id = $1) AND org = $2")
                .unwrap()
                .only_terms
        );
    }
    use crate::test_support::{capture_with, http_input};

    #[test]
    fn simple_forms_name_their_parameters() {
        let insert = "INSERT INTO public.users (email, \"Reset_Code\", n) \
            VALUES ($1, $2, 5), ($3, $4, DEFAULT) RETURNING id";
        assert_eq!(
            param_names(System::Postgres, insert),
            [
                (0, "email"),
                (1, "Reset_Code"),
                (2, "email"),
                (3, "Reset_Code")
            ]
        );
        let update = "UPDATE users SET reset_code=$1, n = n + 1 WHERE u.id = $2 AND a <= $3";
        assert_eq!(
            param_names(System::Postgres, update),
            [(0, "reset_code"), (1, "id")]
        );
        assert_eq!(
            param_names(System::Postgres, "SELECT * FROM t WHERE token = $1"),
            [(0, "token")]
        );
    }

    /// Decision 234: the tables that make a bare name a person's.
    #[test]
    fn a_statement_on_a_table_of_people_is_found() {
        for (system, sql) in [
            (System::Postgres, "SELECT name FROM users WHERE id = $1"),
            (
                System::Postgres,
                "SELECT p.name FROM orders o JOIN public.\"Customers\" p ON true",
            ),
            (System::Postgres, "UPDATE person SET name = $1"),
            (System::Mysql, "INSERT INTO `app`.`Members` SET ?"),
            (System::Mysql, "DELETE FROM accounts WHERE name = ?"),
            (System::Postgres, "SELECT name FROM t -- users"),
        ] {
            assert!(super::on_person_table(system, sql), "{sql}");
        }
        let long = format!(
            "SELECT name FROM users WHERE a = '{}'",
            "x".repeat(MAX_SQL_BYTES)
        );
        // SQL that the reader cannot read counts when it holds the word.
        assert!(super::on_person_table(System::Postgres, &long));
        for sql in [
            "SELECT name FROM products",
            "SELECT name FROM user_roles",
            "INSERT INTO tags (name) VALUES ($1)",
            &long.replace("users", "items"),
        ] {
            assert!(!super::on_person_table(System::Postgres, sql), "{sql}");
        }
    }

    #[test]
    fn other_sql_gives_no_names() {
        for sql in [
            "INSERT INTO t (a, b) VALUES ($1, now())",
            "INSERT INTO t (a, b) VALUES ($1)",
            "INSERT INTO t (a, b) SELECT $1, $2",
            "SELECT 1 -- a = $1",
            "SELECT /* a = $1 */ 1",
            "SELECT $$ a = $1 $$",
            "SELECT 'unclosed a = $1",
            "SELECT a FROM t WHERE $0 = a",
        ] {
            assert_eq!(param_names(System::Postgres, sql).len(), 0, "{sql}");
        }
        // The `=` form still names `a`, but no row of the INSERT is read.
        assert_eq!(
            param_names(
                System::Postgres,
                "INSERT INTO t (a) VALUES (lower($1)) ON CONFLICT DO UPDATE SET a = $1"
            ),
            [(0, "a")]
        );
        let at_limit = format!(
            "SELECT a FROM t WHERE a = $1{}",
            " ".repeat(MAX_SQL_BYTES - 28)
        );
        assert_eq!(at_limit.len(), MAX_SQL_BYTES);
        assert_eq!(param_names(System::Postgres, &at_limit), [(0, "a")]);
        assert_eq!(
            param_names(System::Postgres, &format!("{at_limit} ")).len(),
            0
        );
    }

    /// MySQL binds `?` in order. `??` binds an identifier, so it takes a
    /// value too. Postgres reads no `?`, and MySQL no `$1`.
    #[test]
    fn mysql_names_its_question_mark_parameters() {
        let mysql = |sql| param_names(System::Mysql, sql);
        assert_eq!(
            mysql("INSERT INTO `app`.`users` (email, `password_hash`) VALUES (?, ?), (?, ?)"),
            [
                (0, "email"),
                (1, "password_hash"),
                (2, "email"),
                (3, "password_hash")
            ]
        );
        let update = "UPDATE users SET reset_code=?, n = n + 1 WHERE `u`.`id` = ? AND a <= ?";
        assert_eq!(mysql(update), [(0, "reset_code"), (1, "id")]);
        let identifier = "SELECT ?? FROM t WHERE ?? = ? AND token = ?";
        assert_eq!(mysql(identifier), [(3, "token")]);
        assert_eq!(mysql("SELECT 'a''b', \"x\" FROM t WHERE a = ?"), [(0, "a")]);
        for sql in [
            "SELECT a FROM t WHERE b = 'why?' AND token = ?",
            "SELECT a FROM t WHERE b = 'it\\'s' AND token = ?",
            "SELECT a FROM t WHERE token = ? # note",
            "SELECT a FROM t WHERE token = ? -- note",
            "SELECT a FROM t WHERE \"token\" = ?",
            "SELECT a FROM t WHERE token = $1",
        ] {
            assert_eq!(mysql(sql).len(), 0, "{sql}");
        }
        assert_eq!(
            param_names(System::Postgres, "UPDATE t SET token = ?").len(),
            0
        );
    }

    /// MySQL `SET ?` binds an object as `key = value` pairs: a positional
    /// parameter and an object key get the name rules, in the capture and
    /// in the journal. A Postgres object parameter does not change.
    #[test]
    fn mysql_parameters_get_the_name_rules() {
        let rules = Redact {
            fields: vec![JsonPath::try_from("$.reset_code".to_owned()).unwrap()],
            ..Redact::default()
        };
        let redactor = Redactor::new(rules);
        let query = |system, sql: &str, params| Call::Database {
            system,
            sql: sql.into(),
            params,
        };
        let insert =
            "INSERT INTO users (email, password_hash, reset_code, age) VALUES (?, ?, ?, ?)";
        let positional = json!(["a@b.io", "hash-SECRET-1", "fydn42sv", 30]);
        let object = json!([{"password_hash": "hash-SECRET-2", "reset_code": "k3y9code", "n": 4}]);
        let effects = vec![
            query(
                System::Mysql,
                insert,
                serde_json::from_value(positional).unwrap(),
            ),
            query(
                System::Mysql,
                "INSERT INTO users SET ?",
                serde_json::from_value(object).unwrap(),
            ),
            query(
                System::Postgres,
                "SELECT $1",
                vec![json!({"reset_code": "pg7only"})],
            ),
        ];
        let effects = (0..)
            .zip(effects)
            .map(|(seq, call)| Effect::new(seq, call, json!({"ok": {"rows": []}})))
            .collect();
        let input = http_input("POST", "/signup", Value::Null);
        let redacted = redactor.redact(capture_with(input, effects, Value::Null));
        let params = |seq: usize| match &redacted.target.effects[seq].call {
            Call::Database { params, .. } => params.clone(),
            _ => panic!("database call expected"),
        };
        let masked = |value: &Value| value.as_str().is_some_and(is_masked);
        assert_eq!(
            params(0).iter().map(masked).collect::<Vec<_>>(),
            [true, true, true, false]
        );
        let object = &params(1)[0];
        assert!(
            masked(&object["password_hash"]) && masked(&object["reset_code"]),
            "{object}"
        );
        assert_eq!(object["n"], 4);
        assert_eq!(params(2)[0]["reset_code"], "pg7only");
        for effect in &redacted.target.effects {
            assert_eq!(effect.call_key, effect.call.key());
        }
        let record = json!({"t": "effect", "id": "h1", "call": {"kind": "database", "call":
            {"system": "mysql", "sql": "UPDATE users SET reset_code = ? WHERE id = ?",
             "params": ["k3y9code", 7]}}, "result": {"ok": {"rows": []}}});
        let record = record.to_string();
        let out = redactor.journal(record.as_bytes(), false).unwrap();
        let out = std::str::from_utf8(&out).unwrap();
        assert!(!out.contains("k3y9code") && out.contains(",7]"), "{out}");
    }

    /// Regression (step 13 adoption trial): a generated `reset_code` in a
    /// positional INSERT was stored, although `$.reset_code` was a rule.
    #[test]
    fn positional_parameters_get_the_name_rules() {
        let rules = Redact {
            fields: vec![JsonPath::try_from("$.reset_code".to_owned()).unwrap()],
            ..Redact::default()
        };
        let redactor = Redactor::new(rules);
        let sql = "INSERT INTO users (email, password_hash, reset_code, age) \
            VALUES ($1, $2, $3, $4)";
        let params = vec![
            json!("a@b.io"),
            json!("hash-SECRET-1"),
            json!("fydn42sv"),
            json!(30),
        ];
        let call = Call::Database {
            system: System::Postgres,
            sql: sql.into(),
            params,
        };
        let effects = vec![Effect::new(0, call, json!({"ok": {"rows": []}}))];
        let input = http_input("POST", "/signup", Value::Null);
        let capture = capture_with(input, effects, json!({"code": "fydn42sv"}));
        let redacted = redactor.redact(capture);
        let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
        assert!(
            !text.contains("fydn42sv") && !text.contains("hash-SECRET-1"),
            "{text}"
        );
        let Call::Database { params, .. } = &redacted.target.effects[0].call else {
            panic!("database call expected");
        };
        let masked: Vec<bool> = params
            .iter()
            .map(|p| p.as_str().is_some_and(is_masked))
            .collect();
        // The email has no rule, but it is personal data (trial 9).
        assert_eq!(masked, [true, true, true, false]);
        assert_eq!(
            redacted.target.effects[0].call_key,
            redacted.target.effects[0].call.key()
        );
        // The journal parses a database record whose SQL holds a rule's
        // column, and masks it the same way.
        let record = json!({"t": "effect", "id": "h1", "call": {"kind": "database", "call":
            {"sql": "UPDATE users SET reset_code = $1 WHERE id = $2", "params": ["k3y9code", 7]}},
            "result": {"ok": {"rows": []}}});
        let record = record.to_string();
        let out = redactor.journal(record.as_bytes(), false).unwrap();
        let out = std::str::from_utf8(&out).unwrap();
        assert!(!out.contains("k3y9code") && out.contains(",7]"), "{out}");
    }
}
