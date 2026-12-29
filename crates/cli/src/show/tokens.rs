//! The tokens of recorded SQL, for the masks of `mask`.

use reproit_record::Protocol;

#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    /// A name in lower case, without quotes.
    Name(String),
    /// A string literal, as its byte range with the quotes.
    Literal(usize, usize),
    Number(usize, usize),
    Param,
    Symbol(char),
}

/// What a part of a statement is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Comment,
    Space,
    Word,
    /// A name in quotes.
    Quoted,
    Literal,
    Number,
    Param,
    Symbol,
}

/// The parts of `sql` as byte ranges, which cover all of it. A backslash in a literal means
/// different ends in different servers, so the literal then goes to the end of the text. `MySQL`
/// also writes a literal as `"x"`, and it reads `--x` as two minus signs. Only SQL
/// Server writes a name as `[x]`.
pub fn parts(sql: &str, protocol: Protocol) -> Vec<(Part, usize, usize)> {
    let mysql = protocol == Protocol::Mysql;
    let (mut out, mut at) = (Vec::new(), 0);
    while let Some(first) = sql[at..].chars().next() {
        let rest = &sql[at..];
        let after = at + first.len_utf8();
        let run = |from: usize| {
            let end = sql[from..].find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$')));
            end.map_or(sql.len(), |len| from + len)
        };
        let dashes = rest.strip_prefix("--").is_some_and(|text| {
            !mysql || text.is_empty() || text.starts_with(|c: char| c.is_whitespace())
        });
        let (part, end) = if dashes || mysql && first == '#' {
            (Part::Comment, rest.find('\n').map_or(sql.len(), |len| at + len))
        } else if rest.starts_with("/*") {
            (Part::Comment, comment_end(sql, at, !mysql))
        } else {
            match first {
                '\'' | '"' if first == '\'' || mysql => {
                    (Part::Literal, quoted_end(sql, after, first, true))
                }
                '"' | '`' | '[' if first != '[' || protocol == Protocol::Mssql => {
                    let close = if first == '[' { ']' } else { first };
                    (Part::Quoted, quoted_end(sql, after, close, false))
                }
                '$' if sql[after..].starts_with(|c: char| c.is_ascii_digit()) => {
                    (Part::Param, run(after))
                }
                '$' => (Part::Literal, dollar_end(sql, at)),
                '?' => (Part::Param, after),
                '@' => (Part::Param, run(after)),
                _ if first.is_alphabetic() || first == '_' => (Part::Word, run(at)),
                '0'..='9' => (Part::Number, run(at)),
                _ if first.is_whitespace() => (Part::Space, after),
                _ => (Part::Symbol, after),
            }
        };
        out.push((part, at, end));
        at = end;
    }
    out
}

/// The tokens of `sql`, without comments.
pub fn tokens(sql: &str, protocol: Protocol) -> Vec<Token> {
    let mut out = Vec::new();
    // Whether the first `seen` tokens name a JSON function, so that each is read once.
    let (mut seen, mut json) = (0, false);
    let is_json = |t: &Token| matches!(t, Token::Name(name) if name.starts_with("json"));
    for (part, from, to) in parts(sql, protocol) {
        json |= out[seen..].iter().any(is_json);
        seen = out.len();
        let text = &sql[from..to];
        match part {
            Part::Comment | Part::Space => {}
            Part::Word => out.push(Token::Name(text.to_lowercase())),
            Part::Quoted => {
                out.push(Token::Name(inner(text).unwrap_or(&text[1..]).to_lowercase()));
            }
            Part::Literal => push_literal(&mut out, sql, (from, to), json),
            Part::Number => out.push(Token::Number(from, to)),
            Part::Param => out.push(Token::Param),
            Part::Symbol => out.extend(text.chars().next().map(Token::Symbol)),
        }
    }
    out
}

/// The end of the comment at `from`. A comment can hold another one, except in `MySQL`.
fn comment_end(sql: &str, from: usize, nested: bool) -> usize {
    let (mut depth, mut at) = (1, from + 2);
    while let Some(len) = sql[at..].find(['*', '/']) {
        let rest = &sql[at + len..];
        at += len + if rest.starts_with("*/") || rest.starts_with("/*") { 2 } else { 1 };
        if rest.starts_with("*/") {
            depth -= 1;
        } else if nested && rest.starts_with("/*") {
            depth += 1;
        }
        if depth == 0 {
            return at;
        }
    }
    sql.len()
}

/// The end of the dollar-quoted text at `from`.
fn dollar_end(sql: &str, from: usize) -> usize {
    let mark = sql[from + 1..].find('$').map(|len| &sql[from..=from + 1 + len]);
    let end = mark.and_then(|mark| {
        let body = from + mark.len();
        sql[body..].find(mark).map(|len| body + len + mark.len())
    });
    end.unwrap_or(sql.len())
}

/// Adds a literal. The key after a JSON operator (`d->>'password'`, `d #>> '{a,password}'`) is a
/// name and no value. A JSON path in a function call can be both, so its names come after it.
fn push_literal(out: &mut Vec<Token>, sql: &str, (from, to): (usize, usize), json: bool) {
    let text = &sql[from..to];
    let key = is_json_key(sql, from);
    let argument = matches!(out.last(), Some(Token::Symbol('(' | ','))) && json;
    if !key {
        out.push(Token::Literal(from, to));
    }
    if key || argument {
        let names = text.split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-')));
        let names = names.filter(|name| !name.is_empty());
        out.extend(names.map(|name| Token::Name(name.to_lowercase())));
    }
}

/// True for the literal at `from` after a JSON operator, such as `d->>'name'`.
pub fn is_json_key(sql: &str, from: usize) -> bool {
    let before = sql[..from].trim_end();
    before.ends_with('>') && before.trim_end_matches('>').ends_with(['-', '#'])
}

/// The end of the text in quotes whose inner text starts at `from`. A doubled quote is a part of it.
fn quoted_end(sql: &str, from: usize, close: char, escapes: bool) -> usize {
    let mut chars = sql[from..].char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' if escapes => return sql.len(),
            _ if c == close && chars.next_if(|(_, next)| *next == close).is_none() => {
                return from + at + 1;
            }
            _ => {}
        }
    }
    sql.len()
}

/// The text of a literal or of a name in quotes, or `None` when its end is not certain.
pub fn inner(raw: &str) -> Option<&str> {
    if let Some(after) = raw.strip_prefix('$') {
        let mark = &raw[..=after.find('$')? + 1];
        return raw.strip_prefix(mark)?.strip_suffix(mark);
    }
    let close = if raw.starts_with('[') { "]" } else { &raw[..1] };
    raw[1..].strip_suffix(close).filter(|text| !text.contains('\\'))
}
