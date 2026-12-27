//! A small SQL scanner for the rules in `session`. It tells names, literals, and comments apart,
//! so that quoting or a comment cannot hide a value. It gives up (`None`) on text that two
//! servers read in different ways, and the caller then treats the SQL as app SQL.

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Token {
    /// A keyword or a name without quotes, in lower case.
    Word(String),
    /// `"x"` or `` `x` ``. A name, or in MySQL a string.
    Quoted(String),
    Text(String),
    Number(String),
    /// `$1`, `?`, or `:name`.
    Param,
    /// `@x`, a MySQL user variable or a SQL Server parameter.
    Variable,
    /// `@@x` or `@@session.x`, without the scope.
    System(String),
    Symbol(char),
}

/// The tokens of `sql`, or `None` when it has a backslash in a literal, a literal or comment
/// with no end, a comment that servers end at different places, or a comment that can hold a
/// value of a request (`/*user='a@x'*/`), because support goes into every later capture.
pub(crate) fn scan(sql: &str) -> Option<Vec<Token>> {
    let mut out = Vec::new();
    let mut rest = sql;
    while let Some(first) = rest.chars().next() {
        let used = if first.is_whitespace() {
            first.len_utf8()
        } else if rest.starts_with("--") {
            let end = rest.find('\n').unwrap_or(rest.len());
            constant_line(&rest[..end]).then_some(end)?
        } else if rest.starts_with("/*") {
            // SQL commenters add `key='value'` pairs. MySQL runs the text of `/*! ... */`.
            let text = comment_text(rest)?;
            let constant = !text.contains(['@', '\'', '=', '!']) && !text.contains("/*");
            constant.then_some(text.len() + 4)?
        } else {
            let (token, used) = token(rest, first)?;
            out.push(token);
            used
        };
        rest = &rest[used..];
    }
    Some(out)
}

/// The start and the inner text of each `/* ... */` comment of `sql`. The text of a literal, a
/// name, or another comment is no comment. It ends early at text that two servers read in different
/// ways, so that a tag is missed and never cut out of a value. `brackets` is for `[name]`.
pub(crate) fn comments(sql: &str, brackets: bool) -> impl Iterator<Item = (usize, &str)> {
    let mut at = 0;
    std::iter::from_fn(move || {
        loop {
            let (start, rest) = (at, &sql[at..]);
            let first = rest.chars().next()?;
            if rest.starts_with("/*") {
                let inner = comment_text(rest)?;
                at += inner.len() + 4;
                // Only some servers nest comments. A literal in text that a server runs can hold
                // the `*/` that ends the comment for the others.
                let sure = !inner.contains("/*") && !runs_text(inner);
                return sure.then_some((start, inner));
            }
            at += if first.is_whitespace() {
                first.len_utf8()
            } else if rest.starts_with("--") {
                let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
                let text = line[2..].strip_suffix('\r').unwrap_or(&line[2..]);
                // MySQL needs an ASCII space here. Without one it reads two minus signs.
                let spaced = text.starts_with(|c: char| c.is_ascii_whitespace());
                // Only Postgres ends the comment at a lone CR.
                let sure = !text.contains('\r')
                    && (spaced || !text.contains(QUOTES) && !text.contains("/*"));
                sure.then_some(line.len())?
            } else if brackets && first == '[' {
                bracketed_len(rest)?
            } else {
                // `#` starts a comment in MySQL only.
                (first != '#').then(|| token(rest, first))??.1
            };
        }
    })
}

/// The text of the `/* */` comment at the start of `rest`. The `*` that opens it does not close
/// it, so `/*/` has no end.
fn comment_text(rest: &str) -> Option<&str> {
    let text = &rest[2..];
    Some(&text[..text.find("*/")?])
}

/// True for the text of a comment that MySQL (`/*! */`) or `MariaDB` (`/*M! */`) runs.
pub(crate) fn runs_text(comment: &str) -> bool {
    comment.starts_with('!') || comment.starts_with("M!")
}

/// The length of the `[name]` at the start of `rest`. `]]` in it is one `]` of the name.
fn bracketed_len(rest: &str) -> Option<usize> {
    let mut at = 1;
    loop {
        at += rest[at..].find(']')? + 1;
        if !rest[at..].starts_with(']') {
            return Some(at);
        }
        at += 1;
    }
}

const QUOTES: [char; 4] = ['\'', '"', '`', '$'];

/// True for a `--` comment without a sign of a value. A driver explains its SQL here, so `=`
/// (Npgsql writes `typtype=b`) and an apostrophe inside a word (`Don't`) are no signs. Any other
/// apostrophe can quote a value. Postgres ends the comment at a lone CR, and MySQL does not.
fn constant_line(line: &str) -> bool {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let quotes = |(at, _): (usize, &str)| {
        let letter = |c: char| c.is_alphabetic();
        !(line[..at].ends_with(letter) && line[at + 1..].starts_with(letter))
    };
    !line.contains(['@', '\r']) && !line.match_indices('\'').any(quotes)
}

fn is_name(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The length of the start of `text` whose characters all pass `part`.
fn span(text: &str, part: impl Fn(char) -> bool) -> usize {
    text.find(|c| !part(c)).unwrap_or(text.len())
}

/// The first token of `rest`, which starts with `first`, and its length in bytes.
fn token(rest: &str, first: char) -> Option<(Token, usize)> {
    let after = &rest[first.len_utf8()..];
    Some(match first {
        '\'' => quoted(rest, '\'').map(|(text, used)| (Token::Text(text), used))?,
        '"' | '`' => quoted(rest, first).map(|(text, used)| (Token::Quoted(text), used))?,
        '$' => {
            let name = span(after, |c| is_name(c) && c != '$');
            if after[name..].starts_with('$') {
                let mark = &rest[..name + 2];
                let end = rest[mark.len()..].find(mark)? + mark.len();
                (Token::Text(rest[mark.len()..end].to_owned()), end + mark.len())
            } else {
                (Token::Param, 1 + name)
            }
        }
        '?' => (Token::Param, 1),
        ':' if after.starts_with(|c: char| c.is_ascii_alphanumeric()) => {
            (Token::Param, 1 + span(after, is_name))
        }
        // A cast, so that its type is not taken for a parameter.
        ':' if after.starts_with(':') => (Token::Symbol(':'), 2),
        '@' if after.starts_with('@') => {
            let used = 2 + span(&after[1..], |c| is_name(c) || c == '.');
            let name = rest[2..used].to_ascii_lowercase();
            let scopes = ["session.", "local.", "global."];
            let bare = scopes.iter().find_map(|scope| name.strip_prefix(scope));
            (Token::System(bare.unwrap_or(&name).to_owned()), used)
        }
        '@' => (Token::Variable, 1 + span(after, is_name)),
        '0'..='9' => {
            let used = span(rest, |c| c.is_ascii_alphanumeric() || c == '.');
            (Token::Number(rest[..used].to_owned()), used)
        }
        _ if is_name(first) => {
            let used = span(rest, is_name);
            (Token::Word(rest[..used].to_lowercase()), used)
        }
        _ => (Token::Symbol(first), first.len_utf8()),
    })
}

/// The text in quotes at the start of `rest`, with doubled quotes made single. A backslash
/// escapes in MySQL and in some Postgres literals only, so it ends the scan.
fn quoted(rest: &str, quote: char) -> Option<(String, usize)> {
    let mut text = String::new();
    let mut chars = rest.char_indices().skip(1).peekable();
    while let Some((at, c)) = chars.next() {
        if c == '\\' {
            return None;
        }
        if c != quote {
            text.push(c);
        } else if chars.next_if(|&(_, next)| next == quote).is_some() {
            text.push(quote);
        } else {
            return Some((text, at + 1));
        }
    }
    None
}
