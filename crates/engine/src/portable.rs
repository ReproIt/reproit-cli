//! Matching for an exported capture. Export replaces every text, also the constants in the code of
//! the app, so a live call and its recorded call differ where the recorded one has a placeholder.
//! Every other byte must be equal. The host of a URL is not compared, because export replaces it.

use std::cmp::Reverse;

use reproit_capsule::placeholder_ranges;
use reproit_record::{Body, Call, Effect, PgStep, Reply, collapse_sql};

use crate::matcher::{PARSE_COMPLETE, eval_sha1, without_parse};

/// The reply of the most similar unused effect in `list`, else of a `support` effect. A fresh
/// process can also parse a statement again, or send `EVAL` for a recorded `EVALSHA`.
pub(crate) fn find(
    list: &[Effect],
    used: &mut [bool],
    support: &[Effect],
    call: &Call,
) -> Option<Reply> {
    let mut take = |call: &Call| {
        let free = list.iter().enumerate().filter(|(at, _)| !used[*at]);
        let at = free.filter_map(|(at, e)| Some((likeness(&e.call, call)?, Reverse(at)))).max();
        at.map(|(_, Reverse(at))| {
            used[at] = true;
            list[at].reply.clone()
        })
    };
    if let Some(reply) = take(call) {
        return Some(reply);
    }
    if let Some(Reply::Postgres { wire }) = without_parse(call).and_then(|run| take(&run)) {
        let wire = [PARSE_COMPLETE, &wire.to_bytes().ok()?].concat();
        return Some(Reply::Postgres { wire: Body::from_bytes(&wire) });
    }
    if let (Some(sha), Call::Redis { args }) = (eval_sha1(call), call) {
        let name = ["EVALSHA", &sha].map(|text| Body::Text(text.to_owned()));
        let args = name.into_iter().chain(args.iter().skip(2).cloned()).collect();
        if let Some(reply) = take(&Call::Redis { args }) {
            return Some(reply);
        }
    }
    let similar = support.iter().filter_map(|e| Some((likeness(&e.call, call)?, e)));
    similar.max_by_key(|(equal, _)| *equal).map(|(_, e)| e.reply.clone())
}

/// How many parts of the two calls are equal without a placeholder, or `None` when the calls
/// differ. The recorded call with the most equal parts is the right one.
#[must_use]
pub fn likeness(recorded: &Call, live: &Call) -> Option<usize> {
    match (recorded, live) {
        (
            Call::Http { method, url, headers, body },
            Call::Http { method: live_method, url: live_url, body: live_body, .. },
        ) if method.eq_ignore_ascii_case(live_method) => {
            let form = is_form(headers);
            let body =
                if form { forms(body, live_body) } else { bodies(Some(body), Some(live_body)) };
            Some(url_likeness(url, live_url)? + body?)
        }
        (Call::Postgres { steps }, Call::Postgres { steps: live }) if steps.len() == live.len() => {
            steps.iter().zip(live).map(|(a, b)| step(a, b)).sum()
        }
        (Call::Redis { args }, Call::Redis { args: live }) if args.len() == live.len() => {
            args.iter().zip(live).map(|(a, b)| bodies(Some(a), Some(b))).sum()
        }
        (
            Call::Mysql { sql, params, execute },
            Call::Mysql { sql: live_sql, params: live_params, execute: live_execute },
        ) if execute == live_execute => Some(texts(sql, live_sql)? + all(params, live_params)?),
        _ => None,
    }
}

/// True when all of `text` is one placeholder.
#[must_use]
pub fn is_placeholder(text: &str) -> bool {
    placeholder_ranges(text).first().is_some_and(|hole| *hole == (0..text.len()))
}

fn step(recorded: &PgStep, live: &PgStep) -> Option<usize> {
    let same = recorded.execute == live.execute
        && (recorded.messages.is_empty() || recorded.messages == live.messages);
    let sql = same.then(|| texts(&recorded.sql, &live.sql))??;
    Some(sql + all(&recorded.params, &live.params)?)
}

fn texts(recorded: &str, live: &str) -> Option<usize> {
    like(&collapse_sql(recorded), &collapse_sql(live)).map(usize::from)
}

fn all(recorded: &[Option<Body>], live: &[Option<Body>]) -> Option<usize> {
    let pairs = (recorded.len() == live.len()).then(|| recorded.iter().zip(live))?;
    pairs.map(|(a, b)| bodies(a.as_ref(), b.as_ref())).sum()
}

fn bodies(recorded: Option<&Body>, live: Option<&Body>) -> Option<usize> {
    let (recorded, live) = match (recorded, live) {
        (None, None) => return Some(1),
        (Some(recorded), Some(live)) => (recorded, live),
        _ => return None,
    };
    if recorded == live {
        return Some(1);
    }
    let text = recorded.as_text()?;
    match live.as_text() {
        Some(live) => like(text, live).map(usize::from),
        // A binary parameter that export could not read is one placeholder.
        None => is_placeholder(text).then_some(0),
    }
}

/// The path and the query of `url`, with the query pairs in name order.
fn split_url(url: &str) -> (Vec<&str>, Vec<&str>) {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let path = rest.find(['/', '?']).map_or("/", |at| &rest[at..]);
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let mut pairs: Vec<&str> = query.split('&').filter(|pair| !pair.is_empty()).collect();
    pairs.sort_by_key(|pair| pair.split('=').next());
    (path.trim_start_matches('/').split('/').collect(), pairs)
}

fn url_likeness(recorded: &str, live: &str) -> Option<usize> {
    let ((path, query), (live_path, live_query)) = (split_url(recorded), split_url(live));
    Some(parts(&path, &live_path, false)? + parts(&query, &live_query, true)?)
}

fn is_form(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("content-type")
            && value.to_ascii_lowercase().starts_with("application/x-www-form-urlencoded")
    })
}

/// Two form bodies, pair by pair in their order.
fn forms(recorded: &Body, live: &Body) -> Option<usize> {
    let (Some(a), Some(b)) = (recorded.as_text(), live.as_text()) else {
        return bodies(Some(recorded), Some(live));
    };
    let (a, b): (Vec<&str>, Vec<&str>) = (a.split('&').collect(), b.split('&').collect());
    let equal = parts(&a, &b, true)?;
    Some(usize::from(equal == a.len()))
}

/// How many parts of a URL or a form are equal. An app can encode a value in another way than
/// export wrote its placeholder, and the placeholder forms start at a word, which `%3A` hides.
/// So a part with a placeholder is also compared decoded.
fn parts(recorded: &[&str], live: &[&str], plus_is_space: bool) -> Option<usize> {
    let one = |(a, b): (&&str, &&str)| {
        like(a, b).or_else(|| {
            let plain = percent_decode(a, plus_is_space);
            placeholder_ranges(&plain).first()?;
            like(&plain, &percent_decode(b, plus_is_space)).map(|_| false)
        })
    };
    let mut pairs = recorded.iter().zip(live);
    let same = recorded.len() == live.len();
    same.then(|| pairs.try_fold(0, |sum, pair| Some(sum + usize::from(one(pair)?))))?
}

/// The text of one part of a URL or a form. A `+` is a space in a query and a form only.
#[must_use]
pub fn percent_decode(text: &str, plus_is_space: bool) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut at) = (Vec::with_capacity(bytes.len()), 0);
    while let Some(&byte) = bytes.get(at) {
        if let Some(escaped) = escaped_byte(&bytes[at..]) {
            out.push(escaped);
            at += 3;
        } else {
            out.push(if byte == b'+' && plus_is_space { b' ' } else { byte });
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The byte of the `%XX` at the start of `bytes`.
#[must_use]
pub fn escaped_byte(bytes: &[u8]) -> Option<u8> {
    let [b'%', high, low, ..] = *bytes else { return None };
    let digit = |byte: u8| char::from(byte).to_digit(16);
    u8::try_from(digit(high)? * 16 + digit(low)?).ok()
}

/// `Some(true)` for equal texts, and `Some(false)` when they differ only where `recorded` has a
/// placeholder.
#[must_use]
pub fn like(recorded: &str, live: &str) -> Option<bool> {
    if recorded == live {
        return Some(true);
    }
    let holes = placeholder_ranges(recorded);
    let first = holes.first()?;
    let mut rest = live.strip_prefix(&recorded[..first.start])?;
    for (at, hole) in holes.iter().enumerate() {
        let end = holes.get(at + 1).map_or(recorded.len(), |next| next.start);
        let after = &recorded[hole.end..end];
        // Export cannot find the end of an unclear literal, so it replaces the rest of the SQL.
        if after.ends_with(CUT) {
            return Some(false);
        }
        let last = at + 1 == holes.len();
        let len = if last {
            rest.strip_suffix(after)?.len()
        } else if after.is_empty() {
            0
        } else {
            rest.find(after)?
        };
        let quote = recorded[..hole.start].chars().next_back();
        if quote.is_some_and(|quote| closes(&rest[..len], quote)) {
            return None;
        }
        rest = &rest[len + after.len()..];
    }
    Some(false)
}

/// What export puts after the placeholder of an unclear rest of a statement.
pub const CUT: &str = "/*cut*/";

/// True when `value`, which starts after `quote`, holds the end of the quoted text: the match then
/// runs over other parts of the statement, such as a condition that a fix added.
fn closes(value: &str, quote: char) -> bool {
    if !matches!(quote, '\'' | '"') {
        return false;
    }
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            chars.next();
        } else if c == quote && chars.next_if_eq(&quote).is_none() {
            return true;
        }
    }
    false
}
