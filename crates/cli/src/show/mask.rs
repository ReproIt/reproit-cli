//! Secrets in recorded database calls and rows. Reply bytes are never redacted at record time, so
//! this is the only step between a stored secret and the reader. It masks by name (also behind an
//! alias) and by pattern, and it masks too much when a statement leaves a doubt.

use std::collections::HashSet;

use reproit_engine::wire::{Column, Decoded, ResultSet};
use reproit_record::Protocol;
use serde_json::Value;

use super::masker::{MASK, Masker, mask_tokens, names_secret, words};
use super::tokens::{Token, tokens};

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

/// What a result column holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Holds {
    Data,
    /// Perhaps a secret, so its value says nothing about an equal text elsewhere.
    Doubt,
    Secret,
}

/// What the text of a statement says about secrets.
#[derive(Debug, Default)]
pub struct Statement {
    /// Result names whose expression reads a secret column.
    tainted: HashSet<String>,
    /// Whether each entry of the first select list is a secret. Empty after a `*`, which stands for
    /// any number of columns.
    list: Vec<bool>,
    /// The statement compares, sets, or inserts a secret column, so its values can be secrets.
    pub writes_secret: bool,
    doubt: Doubt,
    /// The statement names sessions or tokens, whose IDs are secrets under any column name.
    token_table: bool,
}

/// One entry of a select list.
struct Item<'a> {
    tokens: &'a [Token],
    main: bool,
}

impl Item<'_> {
    /// The names that the result column can get: the alias, or without one the name of a function.
    fn names(&self, sql: &str) -> Vec<String> {
        // SQL Server: `SELECT p = password`.
        if let [Token::Name(alias), Token::Symbol('='), ..] = self.tokens {
            return vec![alias.clone()];
        }
        match self.tokens {
            [.., Token::Name(name)] if name != "end" => return vec![name.clone()],
            // `password AS 'p'`, or in MySQL `password "p"`.
            [_, .., Token::Literal(from, to)] => {
                return vec![sql[*from..*to].trim_matches(['\'', '"']).to_lowercase()];
            }
            _ => {}
        }
        // A `CAST` gets the name of the function inside it.
        let functions = (0..self.tokens.len()).filter_map(|at| match &self.tokens[at..] {
            [Token::Name(name), Token::Symbol('('), ..] => Some(name),
            [Token::Name(name), ..] if at == 0 => Some(name),
            _ => None,
        });
        let mut names: Vec<String> = functions.cloned().collect();
        if names.iter().any(|name| name == "trim") {
            // The names of `trim(...)` in Postgres.
            names.extend(["btrim", "ltrim", "rtrim"].map(str::to_owned));
        }
        names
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
    pub fn read(sql: &str, protocol: Protocol, masker: &Masker) -> Self {
        let tokens = tokens(sql, protocol);
        let (items, ranges) = select_items(&tokens);
        let mut tainted = HashSet::new();
        for _ in 0..MAX_ALIAS_DEPTH {
            let secret = |name: &str| masker.blocks(name) || tainted.contains(name);
            let read = items.iter().filter(|item| item.reads(&secret));
            let found: HashSet<String> = read.flat_map(|item| item.names(sql)).collect();
            if found.is_subset(&tainted) {
                break;
            }
            tainted.extend(found);
        }
        let secret = |name: &str| masker.blocks(name) || tainted.contains(name);
        let star = items.iter().any(Item::is_star);
        let list = items.iter().filter(|item| item.main && !star).map(|item| item.reads(&secret));
        let list = list.collect();
        let outside = columns(&tokens)
            .filter(|(at, _)| !ranges.iter().any(|(from, to)| (from..to).contains(&at)))
            .any(|(_, name)| masker.blocks(name));
        let inside = items.iter().any(|item| item.has_value() && item.reads(&secret));
        // `ALTER USER a IDENTIFIED BY 'x'`.
        let outside = outside || tokens.contains(&Token::Name("identified".to_owned()));
        // A JSON literal: `d @> '{"password": "x"}'`.
        let in_json = tokens.iter().any(|token| match token {
            Token::Literal(from, to) => {
                sql[*from..*to].contains('{') && names_secret(&sql[*from..*to], masker)
            }
            _ => false,
        });
        let named = outside || !tainted.is_empty();
        let token_table = tokens.iter().any(|token| {
            matches!(token, Token::Name(name) if name.contains("session") || name.contains("token"))
        });
        let unread_secret = tokens.iter().any(|token| match token {
            Token::Literal(from, to) if *to == sql.len() && sql[*from..].contains('\\') => {
                names_secret(&sql[*from..], masker)
            }
            _ => false,
        });
        Self {
            list,
            writes_secret: outside || inside || in_json || unread_secret,
            doubt: match unread_secret {
                true => Doubt::All,
                false if named && renames_by_position(&tokens) => Doubt::All,
                false if named => Doubt::Nameless,
                false => Doubt::None,
            },
            token_table,
            tainted,
        }
    }

    /// `sql` for display. Its literals are masked when one of them can be a secret.
    #[must_use]
    pub fn shown(&self, sql: &str, protocol: Protocol, masker: &Masker) -> String {
        let mut out = String::new();
        let (mut copied, mut limit) = (0, false);
        for token in tokens(sql, protocol).into_iter().filter(|_| self.writes_secret) {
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
        masker.text(&mut out);
        reproit_record::collapse_sql(&out)
    }

    pub fn mask_param(&self, value: &mut Value, masker: &Masker) {
        if self.writes_secret && !value.is_null() {
            *value = MASK.into();
        }
        masker.value(value);
    }

    /// What each column holds.
    pub fn secret_columns(&self, columns: &[Column], unnamed: bool, masker: &Masker) -> Vec<Holds> {
        let complete = self.list.len() == columns.len();
        let holds = |(at, column): (usize, &Column)| {
            let name = column.name.to_lowercase();
            // Without names, only a complete select list can say that a column is safe.
            let unknown = unnamed && !complete;
            let nameless = matches!(name.as_str(), "" | "?column?") && self.doubt != Doubt::None;
            // MySQL names a column by the text of its expression.
            if names_secret(&name, masker)
                || masker.blocks(&column.origin)
                || self.tainted.contains(&name)
                || (complete && self.list[at])
            {
                Holds::Secret
            } else if unknown || nameless || self.doubt == Doubt::All {
                Holds::Doubt
            } else {
                Holds::Data
            }
        };
        columns.iter().enumerate().map(holds).collect()
    }

    fn mask_cell(value: &mut Value, column: &Column, holds: Holds, masker: &Masker) {
        let mut secret = words(&column.name).filter(|word| masker.blocks(word)).peekable();
        let counts = secret.peek().is_some() && secret.all(|word| masker.counts(word, value));
        if holds == Holds::Data || value.is_null() || counts {
            return;
        }
        if holds == Holds::Secret { masker.named(value) } else { *value = MASK.into() }
    }

    /// Masks the rows of a kept answer, whose names are in another list.
    pub fn mask_answer(&self, columns: &[Column], row: &mut [Value], masker: &Masker) {
        let holds = self.secret_columns(columns, false, masker);
        for ((value, column), holds) in row.iter_mut().zip(columns).zip(holds) {
            Self::mask_cell(value, column, holds, masker);
        }
    }

    /// Masks a decoded reply. `by_token` is true when the call holds the placeholder of a secret:
    /// the rows then can hold that secret under any name, such as the `id` of a session.
    pub fn mask_reply(&self, reply: &mut Decoded, by_token: bool, masker: &Masker) {
        let unnamed = reply.unnamed;
        let by_token = by_token || self.token_table;
        for ResultSet { columns, rows, .. } in &mut reply.results {
            let columns = columns.as_deref().unwrap_or_default();
            let secret = self.secret_columns(columns, unnamed, masker);
            for row in rows {
                for ((value, column), holds) in row.iter_mut().zip(columns).zip(&secret) {
                    Self::mask_cell(value, column, *holds, masker);
                    if by_token && column.text {
                        mask_tokens(value);
                    }
                    masker.value(value);
                }
            }
        }
        if let Some(error) = &mut reply.error {
            let doubt = by_token || self.writes_secret;
            mask_message(&mut error.message, doubt, masker);
            if let Some(detail) = &mut error.detail {
                mask_message(detail, doubt, masker);
            }
        }
    }
}

/// Masks the values that a server quotes in an error: `Key (email)=(a@b.c) already exists`,
/// `Duplicate entry 'x' for key 'y'`, and the row after `Failing row contains`.
fn mask_message(message: &mut String, doubt: bool, masker: &Masker) {
    if doubt || message.contains("row contains") || names_secret(message, masker) {
        *message = quoted_masked(message);
    }
    masker.text(message);
}

/// The words before a name that Postgres quotes with `"`, as it does a value.
const NAMED: [&str; 8] =
    ["column ", "relation ", "constraint ", "table ", "index ", "type ", "function ", "schema "];

/// The words before a name that the other servers quote with `'`, as they do a value.
const QUOTED_NAMES: [&str; 6] =
    ["constraint ", "object ", "Table ", "Unknown column ", "for key ", "for column "];
/// What follows a value in `'` that can hold a `'`.
const VALUE_ENDS: [&str; 3] = ["' for key", "' for column", "' to data type"];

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
            let ends = VALUE_ENDS.iter().find_map(|end| inner.find(end));
            let named = QUOTED_NAMES.iter().any(|word| rest[..at].ends_with(word));
            ends.or_else(|| if named { inner.find('\'') } else { inner.rfind('\'') })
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
