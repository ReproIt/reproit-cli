//! The mask of a secret: a stable keyed digest of its value that keeps the
//! shape of the value (an email stays an email, a URL a URL, a password hash
//! a parseable hash), so input validation in the replayed app still passes.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use reproit_record::digest;
use reproit_record::limits::REDACT_KEY_MIN_BYTES;
use sha2::Sha256;

use super::{Redactor, pii};

pub(super) const MASK_PREFIX: &str = "redacted-";
const MASK_DOMAIN: &str = "@redacted.invalid";
pub(super) const MASK_HEX_CHARS: usize = 32;
/// The start of the salt of a hash mask, which tells it from a real hash.
const HASH_MARK: &str = "redacted";

/// True when `text` is a mask that this module made.
pub fn is_masked(text: &str) -> bool {
    is_hash_mask(text) || mask_hex(text).is_some()
}

/// The hex digest inside a mask. A password hash mask has none.
pub fn mask_hex(text: &str) -> Option<&str> {
    let body = match text.split_once("://") {
        Some((scheme, rest)) if !scheme.is_empty() => rest.strip_suffix(".invalid").unwrap_or(""),
        _ => text.strip_suffix(MASK_DOMAIN).unwrap_or(text),
    };
    body.strip_prefix(MASK_PREFIX)
        .filter(|hex| hex.len() == MASK_HEX_CHARS && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

/// `REPROIT_REDACT_KEY`, the secret of the deployment that makes masks
/// stable across processes, as the HMAC key (its SHA-256). It never comes
/// from configuration, so a mask cannot be made again from the repository.
/// The error says what is wrong with the key.
pub fn deployment_key() -> Result<[u8; 32], String> {
    match std::env::var_os("REPROIT_REDACT_KEY") {
        Some(key) => checked_key(&key.into_encoded_bytes()),
        None => Err("REPROIT_REDACT_KEY is not set".into()),
    }
}

/// The deployment key of record mode, which stays off without it (decision
/// 222). The error also says how to make a new key.
pub fn record_key() -> Result<[u8; 32], String> {
    deployment_key().map_err(|problem| {
        format!(
            "{problem}. Set it to a random secret of {REDACT_KEY_MIN_BYTES} or more bytes, \
             for example from `openssl rand -hex 32`"
        )
    })
}

pub fn checked_key(key: &[u8]) -> Result<[u8; 32], String> {
    match key.len() {
        0 => Err("REPROIT_REDACT_KEY is empty".into()),
        has if has < REDACT_KEY_MIN_BYTES => Err(format!(
            "REPROIT_REDACT_KEY has {has} bytes, below {REDACT_KEY_MIN_BYTES}"
        )),
        _ => Ok(<Sha256 as sha2::Digest>::digest(key).into()),
    }
}

/// The digest of a secret crypto input or key. A mask stays as it is, so
/// replay (which only sees masks) computes the digest that record redacted.
pub fn crypto_digest(input: &[u8]) -> String {
    match std::str::from_utf8(input) {
        Ok(text) if is_masked(text) => text.to_owned(),
        _ => digest(input),
    }
}

/// The one form of a subject's text before its mask (decision 221): trimmed,
/// lowercase, with one space for each run of white space. So `remove
/// --subject "jane doe"` finds `Jane  Doe`. A mask stays as it is.
pub fn subject_form(text: &str) -> String {
    if is_masked(text) {
        return text.to_owned();
    }
    let words: Vec<String> = text.split_whitespace().map(str::to_lowercase).collect();
    words.join(" ")
}

impl Redactor {
    /// The mask of `secret`. An email is trimmed and lowercased first, and a
    /// phone number or SSN gets one form (`pii::normal_form`), so `remove
    /// --subject` finds it in any case or format.
    pub fn mask(&self, secret: &str) -> String {
        if is_masked(secret) {
            return secret.to_owned();
        }
        let scheme_char = |c: char| c.is_ascii_alphanumeric() || c == '+';
        let scheme = secret.split_once("://").map(|(scheme, _)| scheme);
        let scheme = scheme.filter(|s| !s.is_empty() && s.chars().all(scheme_char));
        let email = scheme.is_none()
            && (secret.trim().split_once('@')).is_some_and(|(local, domain)| {
                !local.is_empty() && domain.contains('.') && !domain.contains(char::is_whitespace)
            });
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.key)
            .expect("HMAC accepts any key length");
        let text = if email {
            secret.trim().to_lowercase()
        } else {
            pii::normal_form(secret).unwrap_or_else(|| secret.to_owned())
        };
        mac.update(text.as_bytes());
        let mac = mac.finalize().into_bytes();
        if let Some(masked) = hash_mask(secret, &mac) {
            return masked;
        }
        let hex = hex::encode(mac);
        let name = format!("{MASK_PREFIX}{}", &hex[..MASK_HEX_CHARS]);
        match scheme {
            Some(scheme) => format!("{scheme}://{name}.invalid"),
            None if email => format!("{name}{MASK_DOMAIN}"),
            None => name,
        }
    }
}

/// The hash-shaped mask of a bcrypt or argon2 string, from its HMAC `mac`.
/// An app parses a stored hash (Rust `PasswordHash::new`), so its mask must
/// parse too.
fn hash_mask(secret: &str, mac: &[u8]) -> Option<String> {
    if let Some(head) = bcrypt_head(secret) {
        let body = &secret[head.len()..];
        let bcrypt_char = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'/';
        (body.len() == 53 && body.bytes().all(bcrypt_char)).then_some(())?;
        let hex = hex::encode(mac);
        // A `.` ends the salt and the hash, so their unused bits are zero.
        return Some(format!("{head}{HASH_MARK}{}.{}.", &hex[..13], &hex[13..43]));
    }
    let head = argon2_head(secret)?;
    let (salt, hash) = secret[head.len()..].split_once('$')?;
    (!salt.is_empty() && !hash.is_empty() && is_b64(salt) && is_b64(hash)).then_some(())?;
    // `redacted` is 6 whole bytes of base64, so the salt stays canonical.
    let salt = STANDARD_NO_PAD.encode(&mac[..10]);
    let hash = STANDARD_NO_PAD.encode(mac);
    Some(format!("{head}{HASH_MARK}{salt}${hash}"))
}

/// The byte ranges of the masks in `text`, in order. The scrub must not
/// change a mask: a secret of 4 characters, such as a CVC `9876`, is part of
/// the hex of about one mask in 2,000.
pub(super) fn mask_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut spans: Vec<std::ops::Range<usize>> = Vec::new();
    for (at, _) in text.match_indices(HASH_MARK) {
        let rest = &text[at..];
        let all = |range: std::ops::Range<usize>, ok: fn(u8) -> bool| {
            rest.get(range).is_some_and(|part| part.bytes().all(ok))
        };
        let hex = |b: u8| b.is_ascii_hexdigit();
        let b64 = |b: u8| b.is_ascii_alphanumeric() || b == b'+' || b == b'/';
        let dot = |b: u8| b == b'.';
        let len = if rest.starts_with(MASK_PREFIX) && all(9..41, hex) {
            41
        } else if all(8..21, hex) && all(22..52, hex) && all(21..22, dot) && all(52..53, dot) {
            53
        } else if all(8..22, b64) && all(23..66, b64) && all(22..23, |b| b == b'$') {
            66
        } else {
            continue;
        };
        if spans.last().is_none_or(|last| last.end <= at) {
            spans.push(at..at + len);
        }
    }
    spans
}

fn is_hash_mask(text: &str) -> bool {
    // The tail after the head must be exactly one mask span of the length
    // that the hash kind gives: 53 bytes for bcrypt, 66 for argon2.
    let whole = |head: &str, len: usize| {
        let body = &text[head.len()..];
        body.len() == len && mask_spans(body).first() == Some(&(0..len))
    };
    match bcrypt_head(text) {
        Some(head) => whole(head, 53),
        None => argon2_head(text).is_some_and(|head| whole(head, 66)),
    }
}

/// `$2b$10$`: the version and cost of a bcrypt string.
fn bcrypt_head(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let version = match bytes {
        [b'$', b'2', b'$', ..] => 3,
        [b'$', b'2', b'a' | b'b' | b'x' | b'y', b'$', ..] => 4,
        _ => return None,
    };
    match bytes.get(version..version + 3)? {
        [cost_1, cost_2, b'$'] if cost_1.is_ascii_digit() && cost_2.is_ascii_digit() => {
            Some(&text[..version + 3])
        }
        _ => None,
    }
}

/// `$argon2id$v=19$m=19456,t=2,p=1$`: all of a PHC string before its salt.
fn argon2_head(text: &str) -> Option<&str> {
    let variant = text.strip_prefix("$argon2")?;
    matches!(variant.split_once('$'), Some(("id" | "i" | "d", _))).then_some(())?;
    let (head, _hash) = text.rsplit_once('$')?;
    let (head, _salt) = head.rsplit_once('$')?;
    let param = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b"=,$".contains(&b);
    (head.len() <= 128 && head.bytes().all(param)).then(|| &text[..=head.len()])
}

fn is_b64(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

#[cfg(test)]
mod tests {
    use argon2::password_hash::{PasswordHash, PasswordHasher, SaltString};
    use reproit_record::config::{JsonPath, Redact};
    use reproit_record::{Call, System, digest, encode_capture};
    use serde_json::{Value, json};

    use super::*;
    use crate::test_support::{capture_with, http_input};

    const BCRYPT: &str = "$2b$04$abcdefghijklmnopqrstuuABCDEFGHIJKLMNOPQRSTUVWXYZ01234";

    fn argon2_string() -> String {
        let salt = SaltString::encode_b64(b"sixteen byte slt").unwrap();
        argon2::Argon2::default()
            .hash_password(b"hunter22", &salt)
            .unwrap()
            .to_string()
    }

    fn keyed(fields: &[&str]) -> Redactor {
        let fields = fields
            .iter()
            .map(|f| JsonPath::try_from((*f).to_owned()).unwrap());
        let rules = Redact {
            fields: fields.collect(),
            ..Redact::default()
        };
        Redactor::with_key(rules, checked_key(&[9; 32]).ok())
    }

    #[test]
    fn masks_keep_shape_and_are_recognized() {
        let fields = ["$.email", "$.password", "$.token"]
            .map(|path| JsonPath::try_from(path.to_owned()).unwrap())
            .to_vec();
        let redactor = Redactor::with_test_key([7; 32], fields);
        let email = redactor.mask("alice@example.com");
        assert!(email.ends_with("@redacted.invalid") && is_masked(&email));
        let url = redactor.mask("postgres://u:p@db/todo");
        assert!(url.starts_with("postgres://redacted-") && is_masked(&url));
        let token = redactor.mask("eyJhbGciOi.payload.sig");
        assert!(token.starts_with("redacted-") && is_masked(&token));
        assert_eq!(redactor.mask(&token), token);
        assert!(!is_masked("redacted-xyz"));
        assert_eq!(crypto_digest(token.as_bytes()), token);
        assert_eq!(crypto_digest(b"plain"), digest(b"plain"));
    }

    #[test]
    fn a_deployment_key_makes_masks_stable_and_is_checked() {
        let (one, two) = (keyed(&[]), keyed(&[]));
        assert_eq!(one.mask("Bob@Corp.io "), two.mask("bob@corp.io"));
        assert_eq!(one.key_id(), two.key_id());
        assert_eq!(one.key_id().unwrap().len(), 16);
        let process = Redactor::with_key(Redact::default(), None);
        assert_eq!(process.key_id(), None);
        assert_ne!(process.mask("bob@corp.io"), one.mask("bob@corp.io"));
        let short = checked_key(&[1; REDACT_KEY_MIN_BYTES - 1]).unwrap_err();
        assert_eq!(short, "REPROIT_REDACT_KEY has 31 bytes, below 32");
        assert_eq!(checked_key(b"").unwrap_err(), "REPROIT_REDACT_KEY is empty");
        assert!(checked_key(&[1; REDACT_KEY_MIN_BYTES]).is_ok());
        // Only emails are normalized: other values keep their case.
        assert_ne!(one.mask("ABC-123"), one.mask("abc-123"));
    }

    #[test]
    fn hash_masks_keep_the_shape_and_parse() {
        let redactor = Redactor::new(Redact::default());
        let bcrypt = redactor.mask(BCRYPT);
        assert!(bcrypt.starts_with("$2b$04$redacted") && bcrypt.len() == BCRYPT.len());
        assert!(is_masked(&bcrypt), "{bcrypt}");
        assert_eq!(
            redactor.mask(&bcrypt),
            bcrypt,
            "masking a mask changes nothing"
        );
        assert_eq!(crypto_digest(bcrypt.as_bytes()), bcrypt);
        let real = argon2_string();
        let masked = redactor.mask(&real);
        assert!(is_masked(&masked) && !is_masked(&real), "{masked}");
        assert_eq!(redactor.mask(&masked), masked);
        let (head, _) = real.split_at(real.find("$c2l4").unwrap());
        assert!(masked.starts_with(&format!("{head}$redacted")), "{masked}");
        let parsed = PasswordHash::new(&masked).unwrap();
        assert_eq!(parsed.to_string(), masked, "a parsed mask prints as itself");
        // Other text keeps the plain mask.
        assert!(!is_masked(BCRYPT) && !is_masked("$2b$04$short"));
        assert!(redactor.mask("$2b$04$short").starts_with("redacted-"));
        assert!(
            redactor
                .mask("$argon2id$v=19$m=1$a$b!")
                .starts_with("redacted-")
        );
    }

    /// Regression (step 13 adoption trial): a `bcrypt_hash` output and the
    /// INSERT parameter that stored it held the raw hash.
    #[test]
    fn a_hash_output_is_masked_everywhere_and_verifies_with_its_mask() {
        let redactor = Redactor::new(Redact {
            fields: vec![JsonPath::try_from("$.password".to_owned()).unwrap()],
            ..Redact::default()
        });
        let input = http_input("POST", "/signup", json!({"password": "hunter22"}));
        let effects = vec![
            reproit_record::Effect::new(
                0,
                Call::Crypto {
                    op: "bcrypt_hash".into(),
                    input_digest: digest(b"hunter22"),
                    key_digest: digest(b""),
                },
                json!({"ok": {"output": BCRYPT}}),
            ),
            reproit_record::Effect::new(
                1,
                Call::Database {
                    system: System::Postgres,
                    sql: "INSERT INTO users (h) VALUES ($1)".into(),
                    params: vec![json!(BCRYPT)],
                },
                json!({"ok": {"rows": [{"h": BCRYPT}]}}),
            ),
            reproit_record::Effect::new(
                2,
                Call::Crypto {
                    op: "bcrypt_verify".into(),
                    input_digest: digest(b"hunter22"),
                    key_digest: digest(BCRYPT.as_bytes()),
                },
                json!({"ok": {"valid": true}}),
            ),
        ];
        let capture = capture_with(input, effects, json!({"stored": BCRYPT}));
        let redacted = redactor.redact(capture);
        let text = String::from_utf8(encode_capture(&redacted).unwrap()).unwrap();
        assert!(!text.contains(BCRYPT) && !text.contains(&digest(BCRYPT.as_bytes())));
        let mask = redactor.mask(BCRYPT);
        let effects = &redacted.target.effects;
        assert_eq!(effects[0].result["ok"]["output"], json!(mask));
        assert_eq!(
            effects[1].call,
            Call::Database {
                system: System::Postgres,
                sql: "INSERT INTO users (h) VALUES ($1)".into(),
                params: vec![json!(mask)],
            }
        );
        // Replay verifies with the mask, which is its own digest.
        let Call::Crypto { key_digest, .. } = &effects[2].call else {
            panic!("crypto call expected");
        };
        assert_eq!(key_digest, &crypto_digest(mask.as_bytes()));
        let journaled = |json: Value| {
            let json = json.to_string();
            let out = redactor.journal(json.as_bytes(), true).unwrap();
            String::from_utf8(out.into_owned()).unwrap()
        };
        let hash = json!({"t": "effect", "id": "h1", "call": {"kind": "crypto", "call":
            {"op": "argon2_hash", "input_digest": "sha256:00", "key_digest": "sha256:01"}},
            "result": {"ok": {"output": argon2_string()}}});
        let out = journaled(hash);
        assert!(
            !out.contains(&argon2_string()) && out.contains("$redacted"),
            "{out}"
        );
    }
}
