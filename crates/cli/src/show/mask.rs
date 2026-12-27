//! Secrets in recorded database calls and rows. Reply bytes are never redacted at record time, so
//! this is the only step between a stored secret and the reader. It masks by name (also behind an
//! alias) and by pattern, and it masks too much when a statement leaves a doubt.

use std::collections::HashSet;

use reproit_engine::{Redactor, is_redacted};
use serde_json::Value;

use super::bytes::{Column, Decoded, ResultSet};
use super::tokens::{Token, tokens};

pub const MASK: &str = "[REDACTED]";
/// The shortest text that can be a session ID or an API key.
const MIN_TOKEN_CHARS: usize = 16;
/// How often an alias of an alias is followed.
const MAX_ALIAS_DEPTH: usize = 8;

/// How much of a statement can name a secret that no result column shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Doubt {
    #[default]
    None,
    /// The statement names a secret, so a column without a name can hold it.
    Nameless,
    /// The scan cannot follow a secret to its column, so every column can hold it.
    All,
}

/// What the text of a statement says about secrets.
#[derive(Debug, Default)]
pub struct Statement {
    /// Result names whose expression reads a secret column.
    tainted: HashSet<String>,
    /// The first select list, when it names each of its columns: whether each one is a secret.
    list: Option<Vec<bool>>,
    /// The statement compares, sets, or inserts a secret column, so its values can be secrets.
    writes_secret: bool,
    doubt: Doubt,
    /// The statement names sessions or tokens, whose IDs are secrets under any column name.
    token_table: bool,
    mysql: bool,
}

/// One entry of a select list.
struct Item<'a> {
    tokens: &'a [Token],
    main: bool,
}

impl Item<'_> {
    /// The name that the result column gets: the alias, or the name of a function.
    fn name(&self) -> Option<&str> {
        let name = |t: &'_ Token| matches!(t, Token::Name(_));
        let found = match self.tokens.last() {
            Some(Token::Name(_)) => self.tokens.last(),
            _ => self.tokens.iter().find(|t| name(t)),
        };
        found.and_then(|t| if let Token::Name(name) = t { Some(name.as_str()) } else { None })
    }

    fn reads(&self, secret: &impl Fn(&str) -> bool) -> bool {
        columns(self.tokens).any(|(_, name)| secret(name))
    }

    fn has_value(&self) -> bool {
        self.tokens.iter().any(|t| matches!(t, Token::Literal(..) | Token::Param))
    }

    fn is_star(&self) -> bool {
        self.tokens.last() == Some(&Token::Symbol('*'))
    }
}

/// True when the `from` at `at` is part of a function call, as in `trim(BOTH FROM password)`.
fn is_argument_from(tokens: &[Token], at: usize) -> bool {
    let mut depth = 0usize;
    for token in tokens[..at].iter().rev() {
        match token {
            Token::Symbol(')') => depth += 1,
            Token::Symbol('(') if depth == 0 => return true,
            Token::Symbol('(') => depth -= 1,
            Token::Name(word) if depth == 0 && matches!(word.as_str(), "select" | "delete") => {
                return false;
            }
            _ => {}
        }
    }
    false
}

/// The names in `tokens` that can be columns, with their index. A table name says nothing about
/// a value: `api_tokens.id` is no secret.
fn columns(tokens: &[Token]) -> impl Iterator<Item = (usize, &str)> {
    let table = |at: usize| {
        let before = at.checked_sub(1).and_then(|at| tokens.get(at));
        let keyword = matches!(before, Some(Token::Name(word)) if
            matches!(word.as_str(), "join" | "into" | "update" | "table")
                || (word == "from" && !is_argument_from(tokens, at - 1)));
        keyword || tokens.get(at + 1) == Some(&Token::Symbol('.'))
    };
    tokens.iter().enumerate().filter_map(move |(at, token)| match token {
        Token::Name(name) if !table(at) => Some((at, name.as_str())),
        _ => None,
    })
}

/// The entries of every `SELECT` and `RETURNING` list, and the token ranges of the lists.
fn select_items(tokens: &[Token]) -> (Vec<Item<'_>>, Vec<(usize, usize)>) {
    let (mut items, mut ranges, mut main_seen, mut outer) = (Vec::new(), Vec::new(), false, 0usize);
    for (at, token) in tokens.iter().enumerate() {
        match token {
            Token::Symbol('(') => outer += 1,
            Token::Symbol(')') => outer = outer.saturating_sub(1),
            _ => {}
        }
        if !matches!(token, Token::Name(word) if matches!(word.as_str(), "select" | "returning")) {
            continue;
        }
        let main = outer == 0 && !main_seen;
        main_seen |= main;
        let (mut depth, mut start, mut end) = (0usize, at + 1, tokens.len());
        for (i, token) in tokens.iter().enumerate().skip(at + 1) {
            match token {
                Token::Symbol('(') => depth += 1,
                Token::Symbol(')') if depth > 0 => depth -= 1,
                Token::Symbol(',') if depth == 0 => {
                    items.push(Item { tokens: &tokens[start..i], main });
                    start = i + 1;
                }
                Token::Name(word) if depth == 0 && ends_list(word) => end = i,
                Token::Symbol(')' | ';') if depth == 0 => end = i,
                _ => {}
            }
            if end != tokens.len() {
                break;
            }
        }
        items.push(Item { tokens: &tokens[start..end], main });
        ranges.push((at, end));
    }
    (items, ranges)
}

/// True when a result column can get its values from an expression with another name: the parts
/// of a `UNION`, and the lists in `WITH x(a) AS (...)` and `(...) AS x(a)`.
fn renames_by_position(tokens: &[Token]) -> bool {
    let word = |at: usize| match tokens.get(at) {
        Some(Token::Name(word)) => word.as_str(),
        _ => "",
    };
    let symbol = |at: usize, c: char| tokens.get(at) == Some(&Token::Symbol(c));
    (0..tokens.len()).any(|at| {
        let after = at + 1 + usize::from(word(at + 1) == "as");
        let joined = matches!(word(at), "union" | "intersect" | "except");
        let list = word(at + 1) == "as" && (symbol(at + 2, '(') || word(at + 2) == "materialized");
        let named = !matches!(
            word(after),
            "" | "filter"
                | "over"
                | "and"
                | "or"
                | "values"
                | "in"
                | "where"
                | "on"
                | "select"
                | "returning"
                | "not"
                | "like"
        ) && symbol(after + 1, '(');
        joined || (symbol(at, ')') && (list || named))
    })
}

fn ends_list(word: &str) -> bool {
    matches!(word, "from" | "where" | "union" | "into" | "order" | "limit" | "group" | "for")
}

impl Statement {
    #[must_use]
    pub fn read(sql: &str, mysql: bool, redactor: &Redactor) -> Self {
        let tokens = tokens(sql, mysql);
        let (items, ranges) = select_items(&tokens);
        let mut tainted = HashSet::new();
        for _ in 0..MAX_ALIAS_DEPTH {
            let secret = |name: &str| redactor.blocks(name) || tainted.contains(name);
            let read = items.iter().filter(|item| item.reads(&secret));
            let found: HashSet<String> = read.filter_map(|i| i.name().map(str::to_owned)).collect();
            if found.is_subset(&tainted) {
                break;
            }
            tainted.extend(found);
        }
        let secret = |name: &str| redactor.blocks(name) || tainted.contains(name);
        let star = items.iter().any(Item::is_star);
        let main: Vec<bool> = items.iter().filter(|i| i.main).map(|i| i.reads(&secret)).collect();
        let outside = columns(&tokens)
            .filter(|(at, _)| !ranges.iter().any(|(from, to)| (from..to).contains(&at)))
            .any(|(_, name)| redactor.blocks(name));
        let inside = items.iter().any(|item| item.has_value() && item.reads(&secret));
        let named = outside || !tainted.is_empty();
        let token_table = tokens.iter().any(|token| {
            matches!(token, Token::Name(name) if name.contains("session") || name.contains("token"))
        });
        let unread_secret = tokens.iter().any(|token| match token {
            Token::Literal(from, to) if *to == sql.len() && sql[*from..].contains('\\') => {
                has_secret_word(&sql[*from..], redactor)
            }
            _ => false,
        });
        Self {
            list: (!star && !main.is_empty()).then_some(main),
            writes_secret: outside || inside || unread_secret,
            doubt: match unread_secret {
                true => Doubt::All,
                false if named && renames_by_position(&tokens) => Doubt::All,
                false if named => Doubt::Nameless,
                false => Doubt::None,
            },
            token_table,
            mysql,
            tainted,
        }
    }

    /// `sql` for display. Its literals are masked when one of them can be a secret.
    #[must_use]
    pub fn shown(&self, sql: &str, redactor: &Redactor) -> String {
        let mut out = String::new();
        let (mut copied, mut limit) = (0, false);
        for token in tokens(sql, self.mysql).into_iter().filter(|_| self.writes_secret) {
            let value = match token {
                Token::Literal(from, to) => Some((from, to)),
                Token::Number(from, to) if !limit => Some((from, to)),
                _ => None,
            };
            limit = matches!(&token, Token::Name(w) if matches!(w.as_str(), "limit" | "offset"));
            if let Some((from, to)) = value {
                out += &sql[copied..from];
                out.extend(["'", MASK, "'"]);
                copied = to;
            }
        }
        out += &sql[copied..];
        redactor.text(&mut out);
        reproit_record::collapse_sql(&out)
    }

    pub fn mask_param(&self, value: &mut Value, redactor: &Redactor) {
        if self.writes_secret && !value.is_null() {
            *value = MASK.into();
        }
        mask_text(value, redactor);
    }

    /// Whether each column of `set` holds secrets.
    fn secret_columns(&self, columns: &[Column], unnamed: bool, redactor: &Redactor) -> Vec<bool> {
        let list = self.list.as_ref().filter(|list| list.len() == columns.len());
        let secret = |(at, column): (usize, &Column)| {
            let name = column.name.to_lowercase();
            // Without names, only a complete select list can say that a column is safe.
            let unknown = unnamed && list.is_none();
            let nameless = matches!(name.as_str(), "" | "?column?") && self.doubt != Doubt::None;
            (unknown || nameless || self.doubt == Doubt::All)
                || redactor.blocks(&name)
                || redactor.blocks(&column.origin)
                || self.tainted.contains(&name)
                || list.is_some_and(|list| list[at])
        };
        columns.iter().enumerate().map(secret).collect()
    }

    /// Masks a decoded reply. `by_token` is true when the call holds the placeholder of a secret:
    /// the rows then can hold that secret under any name, such as the `id` of a session.
    pub fn mask_reply(&self, reply: &mut Decoded, by_token: bool, redactor: &Redactor) {
        let unnamed = reply.unnamed;
        let by_token = by_token || self.token_table;
        for ResultSet { columns, rows, .. } in &mut reply.results {
            let columns = columns.as_deref().unwrap_or_default();
            let secret = self.secret_columns(columns, unnamed, redactor);
            for row in rows {
                for ((value, column), secret) in row.iter_mut().zip(columns).zip(&secret) {
                    if *secret && !value.is_null() && !redactor.counts(&column.name, value) {
                        *value = MASK.into();
                    }
                    if by_token && column.text {
                        mask_tokens(value);
                    }
                    mask_text(value, redactor);
                }
            }
        }
        if let Some(error) = &mut reply.error {
            let doubt = by_token || self.writes_secret;
            mask_message(&mut error.message, doubt, redactor);
            if let Some(detail) = &mut error.detail {
                mask_message(detail, doubt, redactor);
            }
        }
    }
}

fn has_secret_word(text: &str, redactor: &Redactor) -> bool {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|word| redactor.blocks(word))
}

/// Masks the fields and patterns of a value, also inside a text that holds JSON.
pub fn mask_text(value: &mut Value, redactor: &Redactor) {
    if let Value::String(text) = value
        && text.starts_with(['{', '['])
        && let Ok(mut json @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str(text)
    {
        redactor.mask_value(&mut json, &HashSet::new());
        *text = json.to_string();
    }
    redactor.mask_value(value, &HashSet::new());
}

/// The claims that identify a session or a token. Their names hold no word of a secret.
const SESSION_CLAIMS: [&str; 6] =
    ["jti", "sid", "nonce", "session_id", "sessionId", "session_state"];

/// Masks the claims that `verify_auth` returned. A subject stays, because it is not a secret and it
/// says whose request it was.
pub fn mask_claims(claims: &mut Value, redactor: &Redactor) {
    redactor.mask_value(claims, &SESSION_CLAIMS.map(str::to_owned).into());
    each_text(claims, &mut |text| mask_text(text, redactor));
}

fn each_text(value: &mut Value, with: &mut impl FnMut(&mut Value)) {
    match value {
        Value::String(_) => with(value),
        Value::Array(items) => items.iter_mut().for_each(|item| each_text(item, with)),
        Value::Object(map) => map.values_mut().for_each(|item| each_text(item, with)),
        _ => {}
    }
}

/// A long word with a digit or an upper case letter, which an email address or a slug is not.
fn is_token(text: &str) -> bool {
    text.len() >= MIN_TOKEN_CHARS
        && !text.contains(|c: char| c.is_whitespace() || c == '@')
        && !text.starts_with(['{', '['])
        && text.contains(|c: char| c.is_ascii_digit() || c.is_uppercase())
        && !is_redacted(text)
}

/// Masks each text that can be a session ID or a key.
pub fn mask_tokens(value: &mut Value) {
    match value {
        Value::String(text) => {
            if is_token(text) {
                MASK.clone_into(text);
            } else if let Ok(mut json @ (Value::Object(_) | Value::Array(_))) =
                serde_json::from_str(text)
            {
                mask_tokens(&mut json);
                *text = json.to_string();
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask_tokens),
        Value::Object(map) => {
            // Extended JSON of MongoDB: an object ID, a date, and the name of a collection.
            let plain = |name: &str| matches!(name, "$oid" | "$date" | "ns");
            map.iter_mut().filter(|(name, _)| !plain(name)).for_each(|(_, v)| mask_tokens(v));
        }
        _ => {}
    }
}

/// Masks the values that a server quotes in an error: `Key (email)=(a@b.c) already exists`,
/// `Duplicate entry 'x' for key 'y'`, and the row after `Failing row contains`.
fn mask_message(message: &mut String, doubt: bool, redactor: &Redactor) {
    if doubt || message.contains("row contains") || has_secret_word(message, redactor) {
        *message = quoted_masked(message);
    }
    redactor.text(message);
}

/// The words before a name that Postgres quotes with `"`, as it does a value.
const NAMED: [&str; 8] =
    ["column ", "relation ", "constraint ", "table ", "index ", "type ", "function ", "schema "];

fn quoted_masked(message: &str) -> String {
    let mut out = String::new();
    let mut rest = message;
    while let Some(at) = rest.find(['\'', '(', '"']) {
        let inner = &rest[at + 1..];
        if rest[at..].starts_with('"') {
            let named = NAMED.iter().any(|word| rest[..at].ends_with(word));
            // Postgres does not escape a quote in a value, so a value goes up to the last one.
            let end = if named { inner.find('"') } else { inner.rfind('"') };
            let Some(end) = end else { return out + &rest[..=at] + MASK };
            out += &rest[..=at];
            out += if named { &inner[..end] } else { MASK };
            out.push('"');
            rest = &inner[end + 1..];
            continue;
        }
        // The name part of `Key (email)=(a@b.c)`.
        if let Some(key) = inner.find(")=(").filter(|_| rest[..at].ends_with("Key ")) {
            out += &rest[..=at + key + 1];
            rest = &inner[key + 1..];
            continue;
        }
        // A value can hold the closing sign, so the text after the value says where it ends.
        let end = if rest[at..].starts_with('\'') {
            inner.find("' for key").or_else(|| inner.find('\''))
        } else if rest[..at].ends_with(['=', ' ']) {
            inner.rfind(')')
        } else {
            inner.find(')')
        };
        let Some(end) = end else {
            return out + &rest[..=at] + MASK;
        };
        let close = &inner[end..=end];
        out += &rest[..=at];
        out += MASK;
        out += close;
        rest = &rest[at + end + 2..];
    }
    out + rest
}
