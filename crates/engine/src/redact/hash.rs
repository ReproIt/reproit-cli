//! Masks with the shape of a password hash string. An app parses a stored
//! hash (Rust `PasswordHash::new`), so the mask of a hash must parse too.
//! The salt of a mask starts with `redacted`, which tells it from a real hash.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;

const MARK: &str = "redacted";

/// The hash-shaped mask of a bcrypt or argon2 string, from its HMAC `mac`.
pub(super) fn mask(secret: &str, mac: &[u8]) -> Option<String> {
    if let Some(head) = bcrypt_head(secret) {
        let body = &secret[head.len()..];
        let bcrypt_char = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'/';
        (body.len() == 53 && body.bytes().all(bcrypt_char)).then_some(())?;
        let hex = hex::encode(mac);
        // A `.` ends the salt and the hash, so their unused bits are zero.
        return Some(format!("{head}{MARK}{}.{}.", &hex[..13], &hex[13..43]));
    }
    let head = argon2_head(secret)?;
    let (salt, hash) = secret[head.len()..].split_once('$')?;
    (!salt.is_empty() && !hash.is_empty() && is_b64(salt) && is_b64(hash)).then_some(())?;
    // `redacted` is 6 whole bytes of base64, so the salt stays canonical.
    let (salt, hash) = (
        STANDARD_NO_PAD.encode(&mac[..10]),
        STANDARD_NO_PAD.encode(mac),
    );
    Some(format!("{head}{MARK}{salt}${hash}"))
}

/// True when `text` is a mask that `mask` made.
pub(super) fn is_mask(text: &str) -> bool {
    let hex = |part: &str| part.bytes().all(|b| b.is_ascii_hexdigit());
    if let Some(head) = bcrypt_head(text) {
        let body = &text.as_bytes()[head.len()..];
        let part = |range: std::ops::Range<usize>| std::str::from_utf8(&body[range]).unwrap_or("");
        return body.len() == 53
            && body.starts_with(MARK.as_bytes())
            && hex(part(8..21))
            && body[21] == b'.'
            && hex(part(22..52))
            && body[52] == b'.';
    }
    argon2_head(text)
        .and_then(|head| text[head.len()..].split_once('$'))
        .is_some_and(|(salt, hash)| {
            salt.len() == 22
                && salt.starts_with(MARK)
                && is_b64(salt)
                && hash.len() == 43
                && is_b64(hash)
        })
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
    ["id$", "i$", "d$"]
        .iter()
        .any(|v| variant.starts_with(v))
        .then_some(())?;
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

    use super::super::{Redactor, crypto_digest, is_masked};
    use crate::test_support::{capture_with, http_input};

    const BCRYPT: &str = "$2b$04$abcdefghijklmnopqrstuuABCDEFGHIJKLMNOPQRSTUVWXYZ01234";

    fn argon2_string() -> String {
        let salt = SaltString::encode_b64(b"sixteen byte slt").unwrap();
        argon2::Argon2::default()
            .hash_password(b"hunter22", &salt)
            .unwrap()
            .to_string()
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
