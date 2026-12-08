//! One hooked call and its result. Replay finds the recorded result for a live
//! call by its call key: the digest of the kind and the fields that identify
//! the call. For clock, randomness, timers, and spawns the key is the kind
//! only, so recorded order decides.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::body::Body;
use crate::encode::digest_json;
use crate::operation::OperationId;

/// Headers that hold credentials. They never enter a call key, and redaction replaces their values.
pub const SECRET_HEADERS: &[&str] = &[
    "authorization",
    "cookie",
    "set-cookie",
    "proxy-authorization",
    "x-api-key",
    "x-amz-security-token",
    "x-auth-token",
    "x-csrf-token",
];

pub fn is_secret_header(name: &str) -> bool {
    listed(SECRET_HEADERS, name) || is_secret_name(name)
}

/// The words of a secret name, with `_` where a name can have a separator.
pub const SECRET_WORDS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "access_key",
    "private_key",
    "credential",
    "session_id",
    "signature",
    "cvv",
    "cvc",
    // A full card number is cardholder data. The last four digits are not
    // (PCI DSS), and a value of 4 characters is too short to scrub safely.
    "card_number",
];

/// A JSON key, header, or query parameter name that holds a secret: it
/// contains a `SECRET_WORDS` word in any case, with or without `-`, `_`, or
/// `.`, or it is `session` or `sid`, the session claim of a JWT. A name that
/// ends in `type` names a kind. A card expiry name is secret only next to a
/// card (`CardField`).
pub fn is_secret_name(name: &str) -> bool {
    let compact = compact(name);
    let word = |w: &String| compact.contains(w.as_str());
    (matches!(compact.as_str(), "session" | "sid") || COMPACT_WORDS.iter().any(word))
        && !compact.ends_with("type")
}

/// Person field names (decision 221), with `_` where a name can have a
/// separator, as in `SECRET_WORDS`.
pub const PERSON_FIELDS: &[&str] = &[
    "first_name",
    "last_name",
    "middle_name",
    "full_name",
    "given_name",
    "family_name",
    "surname",
    "address_line1",
    "address_line2",
    "address_line3",
    "postal_code",
    "zip",
    "zip_code",
    "post_code",
    "dob",
    "birth_date",
    "date_of_birth",
];

/// `<person>_name` is a person's name for each of these words.
pub const PERSON_WORDS: &[&str] = &[
    "customer",
    "contact",
    "recipient",
    "holder",
    "cardholder",
    "billing",
    "shipping",
    "user",
    "person",
    "patient",
    "employee",
];

/// A name that ends in one of these words is a person field, except an
/// email address, which the email rule masks.
pub const PERSON_ENDS: &[&str] = &["address", "street"];

/// A JSON key, form field, or column that holds a person's name, address, or
/// birth date (decision 221), in any case, with or without `-`, `_`, or `.`:
/// a `PERSON_FIELDS` name, `<person>_name`, or a name that ends in a
/// `PERSON_ENDS` word. A bare `name` or `city` is not. The check compares
/// bytes in place, with no allocation: redaction asks about every key.
pub fn is_person_field(name: &str) -> bool {
    let ends = |word: &str| {
        let mut back = folded(name).rev();
        word.bytes().rev().all(|b| back.next() == Some(b))
    };
    let is = |word: &&str| folded(name).eq(word.bytes().filter(|b| *b != b'_'));
    let person = |word: &&str| folded(name).eq(word.bytes().chain(*b"name"));
    (PERSON_ENDS.iter().any(|word| ends(word)) && !ends("emailaddress"))
        || PERSON_FIELDS.iter().any(is)
        || (ends("name") && PERSON_WORDS.iter().any(person))
}

fn folded(name: &str) -> impl DoubleEndedIterator<Item = u8> + '_ {
    (name.bytes().filter(|b| !matches!(b, b'-' | b'_' | b'.'))).map(|b| b.to_ascii_lowercase())
}

/// A bare `name`, `username`, or `display_name` in the forms that
/// `is_person_field` reads. It is a person's name only next to a
/// `marks_person` key (`beside_person`) or in a person table (decision 234).
pub fn is_bare_name(name: &str) -> bool {
    (["name", "username", "displayname"].iter()).any(|word| folded(name).eq(word.bytes()))
}

/// A person field, or a key that holds `email` or `phone` in any case.
pub fn marks_person(name: &str) -> bool {
    let contact = |w: &[u8]| w.eq_ignore_ascii_case(b"email") || w.eq_ignore_ascii_case(b"phone");
    is_person_field(name) || name.as_bytes().windows(5).any(contact)
}

pub fn beside_person<'a>(mut keys: impl Iterator<Item = &'a str> + Clone) -> bool {
    keys.clone().any(is_bare_name) && keys.any(marks_person)
}

/// A person field, or a bare name where `person` holds.
pub fn is_person_key(name: &str, person: bool) -> bool {
    is_person_field(name) || (person && is_bare_name(name))
}

/// Tables of people (decision 234). `is_person_table` also takes the plural.
pub const PERSON_TABLES: &[&str] = &[
    "user", "customer", "person", "people", "contact", "member", "account", "employee", "patient",
    "student",
];

pub fn is_person_table(name: &str) -> bool {
    let one = name.strip_suffix(['s', 'S']).unwrap_or(name);
    (PERSON_TABLES.iter()).any(|t| t.eq_ignore_ascii_case(name) || t.eq_ignore_ascii_case(one))
}

/// A card field by its name (decision 197). A CVC is always secret. An
/// expiry is secret only in a JSON object, query, or form body that also
/// holds a card number or a CVC, so a JWT `exp` claim and `cache_expiry`
/// stay. Under a CVC or expiry name a number is masked too, in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardField {
    Number,
    Cvc,
    Expiry,
}

pub fn card_field(name: &str) -> Option<CardField> {
    let lower = name.to_ascii_lowercase();
    if lower.contains("cvv") || lower.contains("cvc") {
        Some(CardField::Cvc)
    } else if is_secret_name(name) && compact(name).contains("cardnumber") {
        Some(CardField::Number)
    } else {
        has_expiry_word(name).then_some(CardField::Expiry)
    }
}

fn compact(name: &str) -> String {
    String::from_utf8(folded(name).collect()).unwrap_or_default()
}

/// `exp` or `expiry` as a word, which ends at a character that is not a letter
/// or digit, a URL escape (`%5D`), or a change to upper case. Not `expires`.
fn has_expiry_word(name: &str) -> bool {
    let word = |w: &str| w.eq_ignore_ascii_case("exp") || w.eq_ignore_ascii_case("expiry");
    let (bytes, mut start, mut at, mut found) = (name.as_bytes(), 0, 0, false);
    while at <= bytes.len() {
        let next = bytes.get(at).copied().unwrap_or(b'%');
        let gap = usize::from(!next.is_ascii_alphanumeric()) + 2 * usize::from(next == b'%');
        let camel = at > start && bytes[at - 1].is_ascii_lowercase() && next.is_ascii_uppercase();
        if gap > 0 || camel {
            found |= name.get(start..at).is_some_and(word);
            start = at + gap;
        }
        at += gap.max(1);
    }
    found
}

/// `SECRET_WORDS` with no `_`, made once: redaction asks about every key it parses.
static COMPACT_WORDS: std::sync::LazyLock<Vec<String>> =
    std::sync::LazyLock::new(|| SECRET_WORDS.iter().map(|w| w.replace('_', "")).collect());

fn listed(names: &[&str], name: &str) -> bool {
    names.iter().any(|listed| listed.eq_ignore_ascii_case(name))
}

named_enum!(EffectKind { Http = "http", Database = "database", Cache = "cache", Clock = "clock",
    Random = "random", Timer = "timer", Env = "env", Crypto = "crypto", Spawn = "spawn", });

named_enum!(
    /// The system of a database or queue call, which its driver adapter
    /// gives. The engine has the same rules for every system.
    #[derive(Default)]
    System { #[default] Postgres = "postgres", Mysql = "mysql", Sqlite = "sqlite",
        Mongodb = "mongodb", Redis = "redis", }
);

impl System {
    /// Captures from before `system` hold Postgres calls without it, so
    /// Postgres stays out of the stored form and the call key.
    pub fn is_postgres(&self) -> bool {
        *self == System::Postgres
    }
}

/// A hooked call, stored as `{"kind": "...", "call": {...}}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "call", rename_all = "snake_case")]
pub enum Call {
    Http {
        method: String,
        url: String,
        headers: Vec<(String, String)>,
        body: Body,
    },
    /// `sql` is the statement: SQL text, canonical JSON for a document or
    /// queue system, or `CONNECT` for a pool connection.
    Database {
        #[serde(default, skip_serializing_if = "System::is_postgres")]
        system: System,
        sql: String,
        params: Vec<Value>,
    },
    /// A Redis command: the stored form of a `System::Redis` call.
    Cache {
        command: String,
        args: Vec<Value>,
    },
    /// `source` is `wall` or `monotonic`.
    Clock {
        source: String,
    },
    /// `api` names the hooked function, for example `Math.random`.
    Random {
        bytes: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api: Option<String>,
    },
    Timer {
        delay_ms: u64,
    },
    Env {
        name: String,
    },
    /// `op` names the operation, for example `jwt_verify` or `argon2_verify`.
    Crypto {
        op: String,
        input_digest: String,
        key_digest: String,
    },
    Spawn {
        child: OperationId,
    },
}

impl Call {
    pub fn kind(&self) -> EffectKind {
        match self {
            Call::Http { .. } => EffectKind::Http,
            Call::Database { .. } => EffectKind::Database,
            Call::Cache { .. } => EffectKind::Cache,
            Call::Clock { .. } => EffectKind::Clock,
            Call::Random { .. } => EffectKind::Random,
            Call::Timer { .. } => EffectKind::Timer,
            Call::Env { .. } => EffectKind::Env,
            Call::Crypto { .. } => EffectKind::Crypto,
            Call::Spawn { .. } => EffectKind::Spawn,
        }
    }

    /// The call key from the "Call key" table in `docs/design.md`.
    pub fn key(&self) -> String {
        let fields = match self {
            Call::Http {
                method,
                url,
                headers,
                body,
            } => json!({
                "method": method.to_ascii_uppercase(),
                "url": sorted_query(url),
                "headers": key_headers(headers),
                "body": body.digest(),
            }),
            Call::Database {
                system,
                sql,
                params,
            } => {
                let mut fields = json!({ "sql": collapse_whitespace(sql), "params": params });
                if !system.is_postgres() {
                    fields["system"] = json!(system);
                }
                fields
            }
            Call::Cache { command, args } => json!({
                "command": command.to_ascii_uppercase(),
                "args": args,
            }),
            Call::Env { name } => json!({ "name": name }),
            Call::Crypto {
                op,
                input_digest,
                key_digest,
            } => json!({ "op": op, "input": input_digest, "key": key_digest }),
            Call::Clock { .. } | Call::Random { .. } | Call::Timer { .. } | Call::Spawn { .. } => {
                Value::Null
            }
        };
        digest_json(&json!({ "kind": self.kind().as_str(), "fields": fields }))
    }

    /// The call without its values: SQL without parameters, a URL without
    /// its query and with each path segment that holds a digit as `*`, a
    /// cache command without arguments. The path of an operation is the
    /// sequence of its shapes, and `diff` aligns effects by shape.
    pub fn shape(&self) -> String {
        match self {
            Call::Http { method, url, .. } => {
                let url = url.split(['?', '#']).next().unwrap_or_default();
                let host_end = url.find("://").map_or(0, |at| {
                    let rest = &url[at + 3..];
                    at + 3 + rest.find('/').unwrap_or(rest.len())
                });
                let (origin, path) = url.split_at(host_end);
                let digit = |part: &str| part.bytes().any(|b| b.is_ascii_digit());
                let masked = |part| if digit(part) { "*" } else { part };
                let parts: Vec<&str> = path.split('/').map(masked).collect();
                let method = method.to_ascii_uppercase();
                format!("http {method} {origin}{}", parts.join("/"))
            }
            Call::Database { sql, .. } => format!("database {}", collapse_whitespace(sql)),
            Call::Cache { command, .. } => format!("cache {}", command.to_ascii_uppercase()),
            Call::Env { name } => format!("env {name}"),
            Call::Crypto { op, .. } => format!("crypto {op}"),
            other => other.kind().as_str().to_owned(),
        }
    }

    /// A database or cache call as its system, statement, and parameters.
    pub fn statement(&self) -> Option<(System, &str, &[Value])> {
        match self {
            Call::Database {
                system,
                sql,
                params,
            } => Some((*system, sql, params)),
            Call::Cache { command, args } => Some((System::Redis, command, args)),
            _ => None,
        }
    }

    /// True when seeded replay runs this call live: a call of a system with a
    /// seed part, which starts a temporary server and writes recorded state.
    pub fn runs_seeded(&self) -> bool {
        use System::{Mongodb, Mysql, Postgres, Redis};
        let system = self.statement().map(|(system, ..)| system);
        matches!(system, Some(Postgres | Mysql | Redis | Mongodb))
    }

    /// The parameters of a database or cache call, to change in place.
    pub fn params_mut(&mut self) -> Option<&mut Vec<Value>> {
        match self {
            Call::Database { params, .. } => Some(params),
            Call::Cache { args, .. } => Some(args),
            _ => None,
        }
    }

    /// A short description for a `diverged` message.
    pub fn summary(&self) -> String {
        let text = match self {
            Call::Http { method, url, .. } => format!("http {method} {url}"),
            Call::Database { sql, params, .. } => {
                format!("database {} {}", collapse_whitespace(sql), json!(params))
            }
            Call::Cache { command, args } => format!("cache {command} {}", json!(args)),
            Call::Clock { source } => format!("clock {source}"),
            Call::Random { bytes, api } => match api {
                Some(api) => format!("random {bytes} bytes from {api}"),
                None => format!("random {bytes} bytes"),
            },
            Call::Timer { delay_ms } => format!("timer {delay_ms} ms"),
            Call::Env { .. } | Call::Crypto { .. } => self.shape(),
            Call::Spawn { child } => format!("spawn {child}"),
        };
        text.chars().take(400).collect()
    }
}

/// One recorded call: its start (`call`) and its end. The stored form
/// flattens both into it (decision 279).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Effect {
    pub seq: u32,
    #[serde(flatten)]
    pub call: Call,
    pub call_key: String,
    #[serde(flatten)]
    pub end: End,
    /// When the call finished, on the clock of `Span`. Seeded replay runs the
    /// database and cache calls of overlapping operations in this order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_us: Option<u64>,
}

/// How a call ended (decision 279).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "end", rename_all = "snake_case")]
pub enum End {
    /// Production gave this result.
    Result { result: Value },
    /// No end: the process ended `waited_ms` after the call started, and
    /// replay never answers the call (decision 240).
    Missing { waited_ms: u64 },
    /// A developer gave this result with `--answer`. A verdict names it.
    Answer { result: Value },
}

impl Effect {
    pub fn new(seq: u32, call: Call, result: Value) -> Effect {
        let mut effect = Effect::unkeyed(seq, call, result, None);
        effect.call_key = effect.call.key();
        effect
    }

    /// Record mode keeps every operation in memory but captures few, so it
    /// computes keys later, only for captured operations.
    pub fn unkeyed(seq: u32, call: Call, result: Value, at_us: Option<u64>) -> Effect {
        let (call_key, end) = (String::new(), End::Result { result });
        Effect {
            seq,
            call,
            call_key,
            end,
            at_us,
        }
    }

    pub fn kind(&self) -> EffectKind {
        self.call.kind()
    }

    /// The result of the end, or null for a call with no end.
    pub fn result(&self) -> &Value {
        match &self.end {
            End::Result { result } | End::Answer { result } => result,
            End::Missing { .. } => &Value::Null,
        }
    }

    /// Runs `change` on the call and its result. A missing end gives a null.
    pub fn parts_mut<T>(&mut self, change: impl FnOnce(&mut Call, &mut Value) -> T) -> T {
        let mut none = Value::Null;
        let result = match &mut self.end {
            End::Result { result } | End::Answer { result } => result,
            End::Missing { .. } => &mut none,
        };
        change(&mut self.call, result)
    }

    /// The time from the start of a call with no end to the crash.
    pub fn waited_ms(&self) -> Option<u64> {
        match self.end {
            End::Missing { waited_ms } => Some(waited_ms),
            _ => None,
        }
    }

    pub fn is_answer(&self) -> bool {
        matches!(self.end, End::Answer { .. })
    }

    /// This effect, with its result given by a developer, not production.
    #[must_use]
    pub fn into_answer(self) -> Effect {
        let End::Result { result } = self.end else {
            return self;
        };
        Effect {
            end: End::Answer { result },
            ..self
        }
    }
}

pub fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Secret parameters stay out, as secret headers do: the app can make them
/// from a constant that redaction masked.
fn sorted_query(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_owned();
    };
    let kept = |p: &&str| !p.is_empty() && !is_secret_name(p.split('=').next().unwrap_or(""));
    let mut pairs: Vec<&str> = query.split('&').filter(kept).collect();
    pairs.sort_unstable();
    format!("{base}?{}", pairs.join("&"))
}

/// `host` repeats the URL, and `user-agent` names the client runtime (OS and
/// Node.js version in the AWS SDK), which differs between record and replay.
const UNKEYED_HEADERS: &[&str] = &["host", "user-agent"];

fn key_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    let keyed = |name: &str| !is_secret_header(name) && !listed(UNKEYED_HEADERS, name);
    let lower = |(name, value): &(String, String)| (name.to_ascii_lowercase(), value.clone());
    let kept = headers.iter().filter(|(name, _)| keyed(name));
    let mut kept: Vec<_> = kept.map(lower).collect();
    kept.sort();
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_drops_values() {
        let query = |id: i64| Call::Database {
            system: System::Postgres,
            sql: "SELECT *\n FROM todos WHERE id = $1".into(),
            params: vec![json!(id)],
        };
        assert_eq!(query(1).shape(), query(2).shape());
        assert_eq!(
            query(1).shape(),
            "database SELECT * FROM todos WHERE id = $1"
        );
        let get = |url: &str| Call::Http {
            method: "get".into(),
            url: url.into(),
            headers: vec![],
            body: Body::Empty,
        };
        let shape = get("http://s3.test/b/todos/12/a1b2?x=1").shape();
        assert_eq!(shape, "http GET http://s3.test/b/todos/*/*");
        assert_eq!(get("http://s3.test/b/todos/7/c3").shape(), shape);
        let cache = Call::Cache {
            command: "get".into(),
            args: vec![json!("session:1")],
        };
        assert_eq!(cache.shape(), "cache GET");
    }

    #[test]
    fn database_key_ignores_whitespace_but_not_params() {
        let first = Call::Database {
            system: System::Postgres,
            sql: "SELECT *\n  FROM todos WHERE id = $1".into(),
            params: vec![json!(1)],
        };
        let second = Call::Database {
            system: System::Postgres,
            sql: "SELECT * FROM todos WHERE id = $1".into(),
            params: vec![json!(1)],
        };
        let third = Call::Database {
            system: System::Postgres,
            sql: "SELECT * FROM todos WHERE id = $1".into(),
            params: vec![json!(2)],
        };
        assert_eq!(first.key(), second.key());
        assert_ne!(first.key(), third.key());
    }

    #[test]
    fn http_key_sorts_query_and_skips_secret_headers() {
        let call = |url: &str, auth: &str| Call::Http {
            method: "get".into(),
            url: url.into(),
            headers: vec![
                ("Authorization".into(), auth.into()),
                ("accept".into(), "*/*".into()),
            ],
            body: Body::Empty,
        };
        assert_eq!(
            call("http://s3/a?b=2&a=1", "one").key(),
            call("http://s3/a?a=1&b=2", "two").key()
        );
        assert_eq!(
            call("http://s3/a?a=1&access_token=x", "one").key(),
            call("http://s3/a?access_token=y&a=1", "one").key()
        );
        let custom = |value: &str| Call::Http {
            method: "get".into(),
            url: "http://s3/a".into(),
            headers: vec![("X-Session-Id".into(), value.into())],
            body: Body::Empty,
        };
        assert_eq!(custom("one").key(), custom("two").key());
    }

    /// Regression (step 13 adoption trial): `password_hash`, `reset_token`,
    /// `x-access-token`, `x-session-id`, and `?access_token=` were stored.
    #[test]
    fn secret_names_are_found_in_any_case_and_form() {
        for name in [
            "password_hash",
            "reset_token",
            "x-access-token",
            "X-Session-Id",
            "accessToken",
            "API_KEY",
            "apiKey",
            "AWS_SECRET_ACCESS_KEY",
            "aws.access.key",
            "privateKey",
            "client_secret",
            "credentials",
            "session",
            "sid",
            "X-Amz-Signature",
            "card_cvc",
            "cvv",
            "Passwd",
        ] {
            assert!(is_secret_name(name) && is_secret_header(name), "{name}");
        }
        for name in [
            "email",
            "token_type",
            "id",
            "sessions",
            "side",
            "session_started_at",
            "keyboard",
            "author",
            "content-type",
            "x-request-id",
            "description",
        ] {
            assert!(!is_secret_name(name), "{name}");
        }
    }

    /// Regression (trial 17): a customer name and a shipping address were
    /// clear with the default rules (decision 221).
    #[test]
    fn person_fields_are_found_in_any_case_and_form() {
        for name in [
            "customer_name",
            "customerName",
            "Customer-Name",
            "CUSTOMER.NAME",
            "first_name",
            "lastName",
            "surname",
            "cardholder_name",
            "user_name",
            "username",
            "shipping_address",
            "address",
            "ip_address",
            "street",
            "billingStreet",
            "address_line2",
            "postal_code",
            "zip",
            "ZipCode",
            "postcode",
            "dob",
            "date_of_birth",
            "birthDate",
        ] {
            assert!(is_person_field(name), "{name}");
        }
        for name in [
            "name",
            "city",
            "product_name",
            "email_address",
            "emailAddress",
            "address_type",
            "zipper",
            "streets",
            "hostname",
            "company_name",
            "",
        ] {
            assert!(!is_person_field(name), "{name}");
        }
    }

    /// Decision 234: the keys and tables that make a bare name a person's.
    #[test]
    fn bare_names_person_keys_and_person_tables_are_found_in_any_form() {
        for name in [
            "name",
            "Name",
            "user_name",
            "userName",
            "display_name",
            "displayName",
        ] {
            assert!(is_bare_name(name), "{name}");
        }
        for name in [
            "product_name",
            "names",
            "hostname",
            "first_name",
            "nickname",
        ] {
            assert!(!is_bare_name(name), "{name}");
        }
        for key in [
            "email",
            "userEmail",
            "Email_Address",
            "phone",
            "PhoneNumber",
            "dob",
        ] {
            assert!(marks_person(key), "{key}");
        }
        for key in ["sku", "price", "token", "name", "display_name", "city"] {
            assert!(!marks_person(key), "{key}");
        }
        for table in [
            "users", "Users", "user", "PEOPLE", "persons", "students", "Accounts",
        ] {
            assert!(is_person_table(table), "{table}");
        }
        for table in [
            "products",
            "orders",
            "usersx",
            "bench_items",
            "user_roles",
            "",
        ] {
            assert!(!is_person_table(table), "{table}");
        }
    }

    /// Regression (step 13 adoption trial 9): a full card number is
    /// cardholder data, and its last four digits may stay in clear.
    #[test]
    fn a_card_number_is_secret_and_its_last_four_digits_are_not() {
        for name in [
            "card_number",
            "cardNumber",
            "Card-Number",
            "payment.card_number",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in ["card_last4", "last4", "cardBrand", "card_type"] {
            assert!(!is_secret_name(name), "{name}");
        }
    }

    /// Regression (trial 15): the card expiry under `card.exp` was stored in
    /// clear. `exp` and `expiry` count only as a whole word. An expiry name
    /// alone is not secret (decision 197): it is secret only next to a card.
    #[test]
    fn card_fields_have_their_names() {
        for name in ["cvc", "cvv", "cvv2", "card-cvv", "cardCVC", "card[cvc]"] {
            assert_eq!(card_field(name), Some(CardField::Cvc), "{name}");
            assert!(is_secret_name(name), "{name}");
        }
        for name in ["card_number", "cardNumber", "payment.card_number"] {
            assert_eq!(card_field(name), Some(CardField::Number), "{name}");
        }
        let expiry = [
            "exp",
            "expiry",
            "exp_month",
            "exp_year",
            "expMonth",
            "EXP_YEAR",
            "expiryYear",
            "card_exp",
            "cardExpiry",
            "card[exp]",
            "card[exp_month]",
            "card%5Bexp%5D",
            "card%5Bexp_year%5D",
            "card.exp",
            "CardExp",
            "cache_expiry",
            "EXP",
        ];
        for name in expiry {
            assert_eq!(card_field(name), Some(CardField::Expiry), "{name}");
            assert!(!is_secret_name(name), "{name}");
        }
        let others = [
            "expires",
            "expires_at",
            "export",
            "expected",
            "regexp",
            "expiration_policy",
            "experience",
            "cardexpress",
            "e_x_p",
            "ex",
            "",
            "month",
            "year",
            "password",
            "card_last4",
            "card_number_type",
            "%",
        ];
        for name in others {
            assert_eq!(card_field(name), None, "{name}");
        }
    }

    #[test]
    fn ordered_kinds_key_on_kind_only() {
        let first = Call::Timer { delay_ms: 5 };
        let second = Call::Timer { delay_ms: 50 };
        assert_eq!(first.key(), second.key());
        assert_ne!(
            first.key(),
            Call::Clock {
                source: "wall".into()
            }
            .key()
        );
    }

    /// Kept checks and captures made before `system` existed must keep their
    /// call keys, or every one of them diverges.
    #[test]
    fn a_postgres_call_keeps_its_stored_form_and_key() {
        let stored = json!({"kind": "database", "call": {"sql": "SELECT $1", "params": [1]}});
        let call: Call = serde_json::from_value(stored.clone()).unwrap();
        assert!(matches!(
            call,
            Call::Database {
                system: System::Postgres,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(&call).unwrap(), stored);
        let fields = json!({"sql": "SELECT $1", "params": [1]});
        let key = digest_json(&json!({"kind": "database", "fields": fields}));
        assert_eq!(call.key(), key);
        let Call::Database { sql, params, .. } = call else {
            unreachable!()
        };
        let mysql = Call::Database {
            system: System::Mysql,
            sql,
            params,
        };
        assert_ne!(mysql.key(), key);
        assert_eq!(
            serde_json::to_value(&mysql).unwrap()["call"]["system"],
            "mysql"
        );
    }

    #[test]
    fn redis_postgres_and_mongodb_have_seed_parts_and_other_systems_replay_recorded() {
        let get = Call::Cache {
            command: "GET".into(),
            args: vec![json!("k")],
        };
        assert_eq!(get.statement().map(|s| s.0), Some(System::Redis));
        let query = |system| Call::Database {
            system,
            sql: "SELECT 1".into(),
            params: vec![],
        };
        assert!(get.runs_seeded() && query(System::Postgres).runs_seeded());
        assert!(query(System::Mongodb).runs_seeded());
        assert!(query(System::Mysql).runs_seeded());
        assert!(!query(System::Sqlite).runs_seeded());
        assert!(!Call::Env { name: "X".into() }.runs_seeded());
    }

    #[test]
    fn effect_serializes_with_flat_kind() {
        let effect = Effect::new(
            0,
            Call::Env {
                name: "PORT".into(),
            },
            json!({"value": "x"}),
        );
        let value = serde_json::to_value(&effect).unwrap();
        assert_eq!(value["kind"], "env");
        assert_eq!(value["call"]["name"], "PORT");
        let back: Effect = serde_json::from_value(value).unwrap();
        assert_eq!(back, effect);
    }
}
