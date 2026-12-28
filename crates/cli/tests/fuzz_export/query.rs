//! A call whose query holds a value of the request, percent encoded as one of the usual clients
//! does it. The replayed app reads the value of the exported request and encodes it again.

use std::fmt::Write as _;

use reproit_record::{Body, Call, Effect, Reply};

use crate::plant::Person;

/// How a client writes a value in a query.
#[derive(Clone, Copy)]
pub struct Style {
    /// The signs that stay bare.
    bare: &'static str,
    lower: bool,
    plus: bool,
}

impl Style {
    pub fn new(p: &mut Person) -> Self {
        let bare = *p.rng.pick(&["-_.~", "-_.~!*'()", "-_.~:/", "-_.~@:,"]);
        Self { bare, lower: p.rng.chance(30), plus: p.rng.chance(30) }
    }

    pub fn encode(self, text: &str) -> String {
        text.bytes().fold(String::new(), |mut out, byte| {
            if byte.is_ascii_alphanumeric() || self.bare.as_bytes().contains(&byte) {
                out.push(char::from(byte));
            } else if byte == b' ' && self.plus {
                out.push('+');
            } else if self.lower {
                let _ = write!(out, "%{byte:02x}");
            } else {
                let _ = write!(out, "%{byte:02X}");
            }
            out
        })
    }
}

/// A value with signs that need an escape.
pub fn value(p: &mut Person) -> String {
    let name = p.name();
    match p.rng.below(6) {
        0 => format!("{}:200", p.word()),
        1 => format!("{}:{}", p.email(), p.word()),
        2 => format!("{name}:pending"),
        3 => format!("{}/{}", p.path(), p.word()),
        4 => format!("é {name} & 100%"),
        _ => p.any(),
    }
}

/// The call of the app for `value`. The other parts of the query stay as they are.
pub fn call(style: Style, value: &str) -> Call {
    let at = style.encode(value);
    let url = format!("https://api.example.com/q?at={at}&sep=%3a%2F+%20&bare=%&empty=&at=2");
    Call::Http { method: "GET".into(), url, headers: vec![], body: Body::default() }
}

pub fn effect(style: Style, value: &str) -> Effect {
    let reply = Reply::Http {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Body::Text("{}".into()),
        trailers: vec![],
    };
    Effect::new(call(style, value), reply)
}
