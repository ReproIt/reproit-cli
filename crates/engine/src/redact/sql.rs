//! Column names for positional SQL parameters, read from the SQL text. A
//! value bound as `$1` has no name, so the name rules miss it. Only two
//! simple forms are read: `INSERT INTO t (a, b) VALUES ($1, $2), ...` and
//! `a = $1` (in `SET` and `WHERE`). Other SQL gives no names.

/// Longer SQL is not read. One pass over the bytes, with no backtracking.
const MAX_SQL_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq)]
enum Token<'a> {
    Word(&'a str),
    /// `$n`, as an index from 0.
    Param(usize),
    Punct(u8),
    /// A literal or an operator.
    Other,
}

/// The column of each parameter that has one, as (index from 0, name).
pub(crate) fn param_names(sql: &str) -> Vec<(usize, &str)> {
    let Some(tokens) = tokens(sql) else {
        return Vec::new();
    };
    let mut names: Vec<(usize, &str)> = tokens
        .windows(3)
        .filter_map(|w| match w {
            [Token::Word(name), Token::Punct(b'='), Token::Param(index)] => Some((*index, *name)),
            _ => None,
        })
        .collect();
    names.extend(insert_names(&tokens).unwrap_or_default());
    names
}

/// `None` for SQL that is too long or has text this reader does not know:
/// a comment or a dollar-quoted string can hold any text.
fn tokens(sql: &str) -> Option<Vec<Token<'_>>> {
    let bytes = sql.as_bytes();
    if bytes.len() > MAX_SQL_BYTES {
        return None;
    }
    let mut tokens = Vec::new();
    let mut at = 0;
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
            b'\'' | b'"' => {
                // A doubled quote inside is an escape: two tokens, no harm.
                at += memchr::memchr(byte, &bytes[at..])? + 1;
                match byte {
                    b'"' => Token::Word(&sql[start + 1..at - 1]),
                    _ => Token::Other,
                }
            }
            b'$' => {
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
    use reproit_record::{Call, Effect, encode_capture};
    use serde_json::{Value, json};

    use super::super::{Redactor, is_masked};
    use super::{MAX_SQL_BYTES, param_names};
    use crate::test_support::{capture_with, http_input};

    #[test]
    fn simple_forms_name_their_parameters() {
        let insert = "INSERT INTO public.users (email, \"Reset_Code\", n) \
            VALUES ($1, $2, 5), ($3, $4, DEFAULT) RETURNING id";
        assert_eq!(
            param_names(insert),
            [
                (0, "email"),
                (1, "Reset_Code"),
                (2, "email"),
                (3, "Reset_Code")
            ]
        );
        let update = "UPDATE users SET reset_code=$1, n = n + 1 WHERE u.id = $2 AND a <= $3";
        assert_eq!(param_names(update), [(0, "reset_code"), (1, "id")]);
        assert_eq!(
            param_names("SELECT * FROM t WHERE token = $1"),
            [(0, "token")]
        );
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
            assert_eq!(param_names(sql).len(), 0, "{sql}");
        }
        // The `=` form still names `a`, but no row of the INSERT is read.
        assert_eq!(
            param_names("INSERT INTO t (a) VALUES (lower($1)) ON CONFLICT DO UPDATE SET a = $1"),
            [(0, "a")]
        );
        let at_limit = format!(
            "SELECT a FROM t WHERE a = $1{}",
            " ".repeat(MAX_SQL_BYTES - 28)
        );
        assert_eq!(at_limit.len(), MAX_SQL_BYTES);
        assert_eq!(param_names(&at_limit), [(0, "a")]);
        assert_eq!(param_names(&format!("{at_limit} ")).len(), 0);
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
