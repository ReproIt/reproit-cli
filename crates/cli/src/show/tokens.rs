//! The tokens of recorded SQL, for the masks of `mask`.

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

/// The tokens of `sql`. A backslash in a literal means different ends in different servers, so
/// the literal then goes to the end of the text. `MySQL` also writes a literal as `"x"`.
pub fn tokens(sql: &str, mysql: bool) -> Vec<Token> {
    let (mut out, mut at) = (Vec::new(), 0);
    while let Some(first) = sql[at..].chars().next() {
        let rest = &sql[at..];
        let after = at + first.len_utf8();
        let run = |from: usize| {
            let end = sql[from..].find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$')));
            end.map_or(sql.len(), |len| from + len)
        };
        let next = if rest.starts_with("--") {
            rest.find('\n').map_or(sql.len(), |len| at + len)
        } else if rest.starts_with("/*") {
            rest.find("*/").map_or(sql.len(), |len| at + len + 2)
        } else {
            match first {
                '\'' | '"' if first == '\'' || mysql => {
                    let end = literal_end(sql, after, first);
                    push_literal(&mut out, sql, (at, end));
                    end
                }
                '"' | '`' | '[' => {
                    let close = if first == '[' { ']' } else { first };
                    let end = sql[after..].find(close).map_or(sql.len(), |len| after + len);
                    out.push(Token::Name(sql[after..end].to_lowercase()));
                    (end + 1).min(sql.len())
                }
                '$' if sql[after..].starts_with(|c: char| c.is_ascii_digit()) => {
                    out.push(Token::Param);
                    run(after)
                }
                // A dollar-quoted text.
                '$' => {
                    let mark = sql[after..].find('$').map(|len| &sql[at..=after + len]);
                    let body = mark.map(|mark| (at + mark.len(), mark));
                    let end = body.and_then(|(from, mark)| {
                        sql[from..].find(mark).map(|len| from + len + mark.len())
                    });
                    let end = end.unwrap_or(sql.len());
                    out.push(Token::Literal(at, end));
                    end
                }
                '?' => {
                    out.push(Token::Param);
                    after
                }
                '@' => {
                    out.push(Token::Param);
                    run(after)
                }
                _ if first.is_alphabetic() || first == '_' => {
                    let end = run(at);
                    out.push(Token::Name(sql[at..end].to_lowercase()));
                    end
                }
                '0'..='9' => {
                    out.push(Token::Number(at, run(at)));
                    run(at)
                }
                _ if first.is_whitespace() => after,
                _ => {
                    out.push(Token::Symbol(first));
                    after
                }
            }
        };
        at = next;
    }
    out
}

/// Adds a literal. The key after a JSON operator (`d->>'password'`, `d #>> '{a,password}'`) is a
/// name and no value. A JSON path in a function call can be both, so its names come after it.
fn push_literal(out: &mut Vec<Token>, sql: &str, (from, to): (usize, usize)) {
    let text = &sql[from..to];
    let arrow = sql[..from].trim_end().trim_end_matches('>');
    let key = sql[..from].trim_end().ends_with('>') && arrow.ends_with(['-', '#']);
    let json = |t: &Token| matches!(t, Token::Name(name) if name.starts_with("json"));
    let argument = matches!(out.last(), Some(Token::Symbol('(' | ','))) && out.iter().any(json);
    if !key {
        out.push(Token::Literal(from, to));
    }
    if key || argument {
        let names = text.split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-')));
        let names = names.filter(|name| !name.is_empty());
        out.extend(names.map(|name| Token::Name(name.to_lowercase())));
    }
}

fn literal_end(sql: &str, from: usize, quote: char) -> usize {
    let mut chars = sql[from..].char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => return sql.len(),
            _ if c == quote && chars.next_if(|(_, next)| *next == quote).is_none() => {
                return from + at + 1;
            }
            _ => {}
        }
    }
    sql.len()
}
