//! Which checks one `reproit check` runs: `--route` keeps the captures of some routes, and
//! `--shard` gives each of several CI jobs its own part. Both depend only on the checks and the
//! flags, so CI jobs need no shared state.

use std::str::FromStr;

use anyhow::{Result, ensure};
use reproit_record::HttpRequest;

const MAX_SHARDS: usize = 1000;

/// `--shard I/N`: part `I`, from 1, of `N` parts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shard {
    index: usize,
    count: usize,
}

impl FromStr for Shard {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let parts = text.split_once('/').and_then(|(index, count)| {
            let number = |t: &str| t.bytes().all(|b| b.is_ascii_digit()).then(|| t.parse().ok())?;
            Some((number(index)?, number(count)?))
        });
        match parts {
            Some((index, count)) if (1..=MAX_SHARDS).contains(&count) && index >= 1 => {
                if index > count {
                    return Err(format!("there is no shard {index} of {count}"));
                }
                Ok(Self { index, count })
            }
            _ => Err(format!("use I/N, such as 1/4, with N from 1 to {MAX_SHARDS}")),
        }
    }
}

impl std::fmt::Display for Shard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.index, self.count)
    }
}

impl Shard {
    /// Each item is in one shard, and the sizes of two shards differ by one at most.
    #[must_use]
    pub fn of<T>(self, items: Vec<T>) -> Vec<T> {
        items.into_iter().skip(self.index - 1).step_by(self.count).collect()
    }
}

/// `--route '[METHOD ]/path'`. In the path, `*` is any one segment, and `**` at the end is any
/// rest, also an empty one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    method: Option<String>,
    segments: Vec<String>,
    any_rest: bool,
}

impl FromStr for Route {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let (method, path) = match text.split_once(' ') {
            Some((method, path)) => (Some(method.to_ascii_uppercase()), path.trim()),
            None => (None, text),
        };
        if !path.starts_with('/') || path.contains(['?', ' ']) {
            return Err("use '[METHOD ]/path' with no query, such as 'GET /orders/*'".to_owned());
        }
        let mut segments: Vec<String> = path.split('/').map(str::to_owned).collect();
        let any_rest = segments.last().is_some_and(|last| last == "**");
        if any_rest {
            segments.pop();
        }
        if segments.iter().any(|segment| segment.len() > 1 && segment.contains('*')) {
            return Err("`*` stands for one whole segment, and `**` only for the end".to_owned());
        }
        Ok(Self { method, segments, any_rest })
    }
}

impl Route {
    #[must_use]
    pub fn matches(&self, request: &HttpRequest) -> bool {
        let path = request.target.split(['?', '#']).next().unwrap_or_default();
        let path: Vec<&str> = path.split('/').collect();
        let long_enough = if self.any_rest {
            path.len() >= self.segments.len()
        } else {
            path.len() == self.segments.len()
        };
        let method = self.method.as_ref();
        long_enough
            && method.is_none_or(|method| request.method.eq_ignore_ascii_case(method))
            && self.segments.iter().zip(&path).all(|(want, got)| want == "*" || want == got)
    }
}

/// A pattern that matches nothing is mostly a mistake, and CI must not stay green on one.
///
/// # Errors
/// `kept` is 0.
pub fn ensure_matched(kept: usize, routes: usize) -> Result<()> {
    let noun = if routes == 1 { "the --route pattern" } else { "any --route pattern" };
    ensure!(kept > 0, "no check matches {noun}. `reproit list --kept` shows the routes");
    Ok(())
}

#[cfg(test)]
mod tests {
    use reproit_record::{Body, HttpRequest};

    use super::{Route, Shard};

    #[test]
    fn shards_hold_each_item_once() {
        for count in [1, 2, 3, 7, 12] {
            let items: Vec<usize> = (0..10).collect();
            let parts: Vec<Vec<usize>> = (1..=count)
                .map(|index| format!("{index}/{count}").parse::<Shard>().unwrap().of(items.clone()))
                .collect();
            let (most, least) =
                (parts.iter().map(Vec::len).max(), parts.iter().map(Vec::len).min());
            assert!(most.unwrap() - least.unwrap() <= 1, "{parts:?}");
            let mut all: Vec<usize> = parts.concat();
            all.sort_unstable();
            assert_eq!(all, items);
        }
    }

    #[test]
    fn a_bad_shard_is_refused() {
        for text in ["0/4", "5/4", "1/0", "1/1001", "1", "a/b", "+1/4", "1/4/2", "", "/"] {
            assert!(text.parse::<Shard>().is_err(), "{text}");
        }
    }

    #[test]
    fn routes_match_whole_segments() {
        let request = |method: &str, target: &str| HttpRequest {
            method: method.into(),
            target: target.into(),
            headers: vec![],
            body: Body::default(),
        };
        let matches = |pattern: &str, method: &str, target: &str| {
            pattern.parse::<Route>().unwrap().matches(&request(method, target))
        };
        assert!(matches("/orders/*", "GET", "/orders/7?full=1"));
        assert!(matches("get /orders/*", "GET", "/orders/7"));
        assert!(!matches("POST /orders/*", "GET", "/orders/7"));
        assert!(!matches("/orders/*", "GET", "/orders/7/items"));
        assert!(!matches("/orders/*", "GET", "/orders"));
        assert!(matches("/orders/**", "GET", "/orders"));
        assert!(matches("/orders/**", "GET", "/orders/7/items"));
        assert!(!matches("/orders/**", "GET", "/orders-old/7"));
        assert!(matches("/**", "GET", "/"));
        for bad in ["orders", "/or*", "/a/**/b", "/a?b=1", "GET  ", ""] {
            assert!(bad.parse::<Route>().is_err(), "{bad}");
        }
    }
}
