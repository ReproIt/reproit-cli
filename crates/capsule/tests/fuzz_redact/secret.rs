//! Random secrets, and each form in which an output could hold one. The CLI suite uses this file
//! too. No whole token is in the source, because a secret scanner would block the push.

#![allow(dead_code)] // Each suite uses a part of this module.

use std::collections::BTreeSet;
use std::fmt::Write;

use crate::dst::Rng;

const DIGITS: &str = "0123456789";
const UPPER: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
pub const ALNUM: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
const URL_SAFE: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const BASE64: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const SYMBOLS: &str = "ABCdefGHIjkl0123456789'\"\\ %&+=/:;{}[]()<>,!?#~|^$@*";
/// Letters that no other part of an output puts together, so that a hit is no chance.
const RARE: &str = "QXZJKVW23456789";

/// What an output looks like in front of a token. The control characters are the cases of
/// `readable` and of the escapes in JSON.
pub const FRONTS: [&str; 12] =
    ["", " ", "\0", "\u{1}", "\t", "\r", "\n", "\u{8}", "\u{1b}[31m", "=", ": ", "say \""];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// 4 to 7 bytes: found only by the name of its field.
    Short,
    Long,
    /// 8 or more bytes with quotes, escapes, and separators.
    Symbols,
    /// A vendor prefix or a JWT, which needs no name.
    Token,
    /// 4 to 7 digits.
    Pin,
    Card,
}

#[derive(Clone, Debug)]
pub struct Secret {
    pub text: String,
    pub kind: Kind,
}

impl Secret {
    pub fn new(rng: &mut Rng, kind: Kind) -> Self {
        let text = match kind {
            Kind::Short if rng.chance(15) => rng.text("QXZ", 2) + *rng.pick(&["жщ", "ъэ", "é"]),
            Kind::Short => {
                let len = rng.between(3, 6);
                rng.text("QXZJKVW", 1) + &rng.text(RARE, len)
            }
            Kind::Long => {
                let len = rng.between(8, 40);
                rng.text(ALNUM, len)
            }
            Kind::Symbols => {
                let len = rng.between(2, 20);
                rng.text(ALNUM, 4) + &rng.text(SYMBOLS, len) + &rng.text(ALNUM, 4)
            }
            Kind::Token => token(rng),
            Kind::Pin => {
                let len = rng.between(3, 6);
                rng.text("789", 1) + &rng.text(DIGITS, len)
            }
            Kind::Card => {
                let len = *rng.pick(&[12, 14, 15]);
                rng.text("3456", 1) + &rng.text(DIGITS, len)
            }
        };
        Self { text, kind }
    }

    /// A secret that only its name or its place gives away.
    pub fn named(rng: &mut Rng) -> Self {
        let kinds = [Kind::Short, Kind::Long, Kind::Symbols, Kind::Token, Kind::Pin, Kind::Card];
        let kind = *rng.pick(&kinds);
        Self::new(rng, kind)
    }

    /// Like `named`, for a place whose grammar allows letters and digits only.
    pub fn plain(rng: &mut Rng) -> Self {
        let kind = *rng.pick(&[Kind::Short, Kind::Long, Kind::Pin, Kind::Card]);
        Self::new(rng, kind)
    }

    pub fn token(rng: &mut Rng) -> Self {
        Self::new(rng, Kind::Token)
    }

    pub fn is_number(&self) -> bool {
        matches!(self.kind, Kind::Pin | Kind::Card)
    }

    /// True when redaction looks for the secret also outside the field that held it.
    pub fn spreads(&self) -> bool {
        self.text.len() >= 8
    }

    /// The parts to look for: a rule that cuts a secret at a quote leaves its end in the output.
    fn parts(&self) -> Vec<String> {
        let chars: Vec<char> = self.text.chars().collect();
        if chars.len() < 16 || self.is_number() {
            return vec![self.text.clone()];
        }
        // The first characters of a token are its public prefix.
        let mid = chars.len() / 2;
        [&chars[mid - 4..mid + 4], &chars[chars.len() - 8..]].map(|p| p.iter().collect()).into()
    }

    fn forms(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for part in self.parts() {
            let escaped = json_escaped(&part);
            out.insert(json_escaped(&escaped));
            out.insert(escaped);
            let percent = percent(&part);
            out.extend([percent.to_lowercase(), percent.replace("%20", "+"), percent]);
            let hex = hex(&part);
            out.extend([hex.to_uppercase(), hex]);
            if part.len() >= 8 {
                for text in (0..3).map(|shift| base64_inside(part.as_bytes(), shift)) {
                    out.extend([text.replace('+', "-").replace('/', "_"), text]);
                }
            }
            out.insert(part);
        }
        out
    }

    /// The first form in `out`, with the text around it.
    fn occurs<'a>(&self, out: &'a str) -> Option<&'a str> {
        // Digits inside a longer number or a hash are no secret.
        let joined = |c: Option<char>| self.is_number() && c.is_some_and(char::is_alphanumeric);
        let hit = |form: String| {
            let (at, _) = out.match_indices(&form).find(|(at, _)| {
                !joined(out[..*at].chars().next_back())
                    && !joined(out[at + form.len()..].chars().next())
            })?;
            let from = (0..=at.saturating_sub(90)).rev().find(|at| out.is_char_boundary(*at))?;
            let end = (at + form.len() + 60).min(out.len());
            let to = (end..=out.len()).find(|at| out.is_char_boundary(*at))?;
            Some(&out[from..to])
        };
        self.forms().into_iter().find_map(hit)
    }
}

/// # Panics
/// When a form of one of `secrets` is in `out`.
pub fn assert_gone<'a>(secrets: impl IntoIterator<Item = &'a Secret>, what: &str, out: &str) {
    for secret in secrets {
        if let Some(found) = secret.occurs(out) {
            panic!("{what} holds {secret:?} in:\n  {found}");
        }
    }
}

fn token(rng: &mut Rng) -> String {
    let spec: [(&str, &str, usize); 20] = [
        ("sk_live_", ALNUM, 24),
        ("sk_test_", ALNUM, 99),
        ("rk_live_", ALNUM, 24),
        ("sk-", URL_SAFE, 48),
        ("ghp_", ALNUM, 36),
        ("gho_", ALNUM, 36),
        ("ghs_", ALNUM, 36),
        ("ghu_", ALNUM, 36),
        ("ghr_", ALNUM, 76),
        ("xoxb-", DIGITS, 0),
        ("xoxp-", DIGITS, 0),
        ("xoxa-2-", DIGITS, 0),
        ("xapp-1-A", UPPER, 0),
        ("AIza", URL_SAFE, 35),
        ("glpat-", URL_SAFE, 20),
        ("npm_", ALNUM, 36),
        ("AKIA", UPPER, 16),
        ("ASIA", UPPER, 16),
        ("whsec_", BASE64, 32),
        ("github_pat_", ALNUM, 0),
    ];
    if rng.chance(8) {
        let mut part = |len| rng.text(URL_SAFE, len);
        return ["eyJ", &part(17), ".eyJ", &part(40), ".", &part(43)].concat();
    }
    let (prefix, alphabet, len) = *rng.pick(&spec);
    let body = match prefix {
        "github_pat_" => rng.text(ALNUM, 22) + "_" + &rng.text(ALNUM, 59),
        _ if len == 0 => {
            [rng.text(alphabet, 12), rng.text(DIGITS, 12), rng.text(ALNUM, 24)].join("-")
        }
        _ => rng.text(alphabet, len),
    };
    prefix.to_owned() + &body
}

/// `text` as it stands between the quotes of a JSON string.
pub fn json_escaped(text: &str) -> String {
    let quoted = serde_json::Value::from(text).to_string();
    quoted[1..quoted.len() - 1].to_owned()
}

pub fn hex(text: &str) -> String {
    text.bytes().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// `text` in a query, as `encodeURIComponent` writes it.
pub fn percent(text: &str) -> String {
    text.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
        out
    })
}

/// The characters that `bytes` give in base64 behind `shift` other bytes, without those that also
/// depend on the bytes around them.
fn base64_inside(bytes: &[u8], shift: usize) -> String {
    let all = [&[0, 0, 0][..shift], bytes].concat();
    let bit = |at: usize| usize::from(all[at / 8] >> (7 - at % 8) & 1);
    let first = (shift * 8).div_ceil(6);
    let digit = |at: usize| (at * 6..at * 6 + 6).fold(0, |value, at| value * 2 + bit(at));
    (first..all.len() * 8 / 6).map(|at| char::from(BASE64.as_bytes()[digit(at)])).collect()
}

#[test]
fn an_output_with_an_encoded_secret_is_found() {
    let secret = Secret { text: "Zm\"9vYmFy".to_owned(), kind: Kind::Symbols };
    for out in ["xWm0iOXZZbUZ5", r#"{"a":"Zm\"9vYmFy"}"#, "a=Zm%229vYmFy", "0x005a6d22397659"] {
        let hit = secret.occurs(out).is_some();
        assert_eq!(hit, !out.starts_with("0x"), "{out}");
    }
    assert!(secret.occurs("0x005a6d223976596d467900").is_some());
    let pin = Secret { text: "7321".to_owned(), kind: Kind::Pin };
    assert!(pin.occurs("[7321]").is_some() && pin.occurs("a73210").is_none());
}
