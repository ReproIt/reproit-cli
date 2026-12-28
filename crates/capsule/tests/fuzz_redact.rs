//! Zero planted secrets in what Cloud reads. Each seed builds one capture with secrets under
//! sensitive names, in listed patterns, and as echoes of both, and then redacts it.

use reproit_capsule::{Redactor, metadata};
use reproit_record::{Body, Call, Capture, Effect, ErrorIdentity, HttpResponse, PgStep, Reply};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

#[path = "../../record/tests/dst/mod.rs"]
mod dst;
#[path = "fuzz_redact/replay.rs"]
mod replay;
#[path = "fuzz_redact/secret.rs"]
mod secret;

use dst::Rng;
use replay::{assert_replays, printed};
use secret::{ALNUM, FRONTS, Kind, Secret, assert_gone, hex, json_escaped, percent};

const TEST: &str = "-p reproit-capsule --test fuzz_redact";
const FIELDS: [&str; 16] = [
    "password",
    "newPassword",
    "passwd",
    "client_secret",
    "api_key",
    "X-Api-Key",
    "accessToken",
    "refresh-token",
    "private_key",
    "aws.credential",
    "cvv",
    "ssn",
    "cardNumber",
    "card_number",
    "aws_access_key_id",
    "authorization",
];
/// The names that free text gives a value without quotes.
const BARE: [&str; 9] = [
    "password",
    "newPassword",
    "db_pwd",
    "client_secret",
    "API_KEY",
    "cvv",
    "token",
    "card_number",
    "reproit_key",
];

/// Seeds that failed before a fix.
const CLOUD_SEEDS: [u64; 8] = [
    6,   // a token after the letter of an escape, as in `\n`
    8,   // a number or a driver error with the name of the secret
    24,  // a token in hex
    12,  // one secret of a list under a blocked name
    23,  // a number in JSON inside JSON
    5,   // a percent encoded echo
    3,   // a number in a recorded value
    443, // a `whsec_` token with `%2B` in it
];
const REPLAY_SEEDS: [u64; 5] = [
    2,  // the spaces and the order of names in JSON inside JSON
    1,  // a secret with an escape in JSON inside JSON
    10, // a secret that is a JSON text itself
    25, // a number in a recorded value
    0,  // a secret that holds another one, or is a part of a cookie line
];

struct Case<'a> {
    rng: &'a mut Rng,
    /// Found in the input or by a pattern: gone from the metadata.
    all: Vec<Secret>,
    /// Found in the input: gone from the whole capture, when it is long enough to spread.
    input: Vec<Secret>,
    /// The numbers and the lists in a text that holds JSON. They stay exact in the capture, because
    /// the app can use that text as it is.
    inner: Vec<Secret>,
    in_text: bool,
}

impl Case<'_> {
    fn input(&mut self, secret: Secret) -> String {
        let text = secret.text.clone();
        self.input.push(secret);
        text
    }

    fn token(&mut self) -> String {
        let secret = Secret::token(self.rng);
        let text = secret.text.clone();
        self.all.push(secret);
        text
    }

    /// A token in a sentence, often behind a control character.
    fn sentence(&mut self) -> String {
        let front = *self.rng.pick(&FRONTS);
        let token = self.token();
        // Text before `front` must not touch a token that starts at a word boundary only.
        let before = if front.is_empty() { "" } else { *self.rng.pick(&["got", "got a "]) };
        format!("{before}{front}{token}{}", self.rng.pick(&["", " end"]))
    }

    fn object(&mut self, depth: usize) -> Value {
        let mut out = Map::new();
        out.insert("keep".into(), "keep".into());
        for _ in 0..self.rng.between(1, 3) {
            let name = *self.rng.pick(&FIELDS);
            if out.contains_key(name) {
                continue;
            }
            let mut secret = Secret::named(self.rng);
            if self.rng.chance(5) {
                // The whole text is the secret, not only the value in it.
                secret = Secret::new(self.rng, Kind::Long);
                secret.text = format!("{{\"n\": 1, \"k\": \"{0}{0}\"}}", secret.text);
            }
            let number = secret.is_number() && self.rng.chance(60);
            let list = self.rng.chance(10);
            let text = if self.in_text && (number || list) {
                self.inner.push(secret.clone());
                secret.text
            } else {
                self.input(secret)
            };
            let value = if number { text.parse::<u64>().unwrap().into() } else { text.into() };
            // A list or an object under a sensitive name is one secret.
            out.insert(name.into(), if list { json!([value]) } else { value });
        }
        if self.rng.chance(40) {
            let text = self.sentence();
            out.insert("note".into(), text.into());
        }
        if self.rng.chance(20) {
            let token = self.token();
            out.insert(token, 1.into());
        }
        if self.rng.chance(20) {
            // A body also holds log lines, URLs, and an ID that is equal to a secret elsewhere.
            let cookie = format!("GET /\nCookie: a={}\nHost: b", self.echo(str::to_owned));
            let log = if self.rng.chance(30) { cookie } else { self.message() };
            out.insert("log".into(), log.into());
            let id = self.echo(str::to_owned);
            out.insert("id".into(), id.parse::<u64>().map_or(id.into(), Value::from));
        }
        if depth > 0 && self.rng.chance(50) {
            let inner = self.object(depth - 1);
            out.insert("list".into(), json!([inner]));
        }
        Value::Object(out)
    }

    fn pairs(&mut self) -> String {
        let mut out = vec!["n=1".to_owned()];
        for _ in 0..self.rng.between(1, 2) {
            let name = self.rng.pick(&FIELDS).replace('_', "%5F");
            let secret = Secret::named(self.rng);
            out.push(format!("{name}={}", percent(&self.input(secret))));
        }
        if self.rng.chance(40) {
            out.push(format!("q={}", percent(&self.sentence())));
        }
        out.join("&")
    }

    fn headers(&mut self, reply: bool) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut add = |name: &str, value: String| out.push((name.to_owned(), value));
        let plain = |case: &mut Self| {
            let kind = *case.rng.pick(&[Kind::Long, Kind::Token]);
            let secret = Secret::new(case.rng, kind);
            case.input(secret)
        };
        for _ in 0..self.rng.between(0, 3) {
            let value = plain(self);
            match self.rng.below(5) {
                0 if reply => add("Set-Cookie", format!("sid={value}; Path=/; HttpOnly")),
                0 => add("cookie", format!("lang=en; sid={value}; __Host-a={}", plain(self))),
                1 => {
                    add(
                        "Authorization",
                        format!("{} {value}", self.rng.pick(&["Bearer", "Basic"])),
                    );
                }
                2 => add("X-Api-Key", value),
                3 => add("x-auth-token", value),
                _ => add("x-note", format!("Bearer {value}")),
            }
        }
        if self.rng.chance(20) {
            add("x-info", self.sentence());
        }
        out
    }

    fn body(&mut self, headers: &mut Vec<(String, String)>) -> Body {
        let mut mime = |name: &str| headers.push(("Content-Type".into(), name.to_owned()));
        Body::Text(match self.rng.below(5) {
            0 => {
                mime("application/x-www-form-urlencoded");
                self.pairs()
            }
            1 => self.sentence(),
            // A queue event holds each message as text.
            2 => {
                self.in_text = true;
                let inner = self.object(1);
                self.in_text = false;
                let inner = printed(self.rng, &inner);
                printed(self.rng, &json!({"body": inner, "n": 7}))
            }
            _ => {
                mime("application/json");
                let body = self.object(2);
                printed(self.rng, &body)
            }
        })
    }

    /// A secret of the input, as the app writes it in a URL, in JSON, or as it is.
    fn echo(&mut self, encode: impl Fn(&str) -> String) -> String {
        let long: Vec<&Secret> = self.input.iter().filter(|s| s.spreads()).collect();
        if long.is_empty() { "keep".to_owned() } else { encode(&self.rng.pick(&long).text) }
    }

    fn effects(&mut self) -> Vec<Effect> {
        let mut headers = self.headers(true);
        let body = self.body(&mut headers);
        let reply = Reply::Http { status: 200, headers, body, trailers: Vec::new() };
        let call = Call::Http {
            method: "POST".into(),
            url: format!("http://api/{}?q={}", self.echo(percent), self.echo(percent)),
            headers: vec![("x-id".into(), self.echo(str::to_owned))],
            body: Body::Text(
                json!({"note": format!("a {}", self.echo(str::to_owned))}).to_string(),
            ),
        };
        let text = |text: String| Some(Body::Text(text));
        let params = vec![text(self.echo(str::to_owned)), text(self.object_echo()), None];
        let sql = "SELECT 1 FROM a WHERE b = $1".to_owned();
        let step = PgStep { sql, params, execute: true, ..PgStep::default() };
        let args = ["SET".to_owned(), "a".to_owned(), self.echo(str::to_owned)];
        vec![
            Effect::new(call, reply),
            Effect::new(
                Call::Postgres { steps: vec![step] },
                Reply::Postgres { wire: Body::default() },
            ),
            Effect::new(
                Call::Redis { args: args.map(Body::Text).into() },
                Reply::Redis { wire: Body::default() },
            ),
        ]
    }

    fn object_echo(&mut self) -> String {
        json!({"a": self.echo(str::to_owned)}).to_string()
    }

    /// One part of an error message.
    fn message(&mut self) -> String {
        let named = |case: &mut Self, plain: bool| {
            let secret = if plain { Secret::plain(case.rng) } else { Secret::named(case.rng) };
            case.all.push(secret.clone());
            secret.text
        };
        let name = *self.rng.pick(&FIELDS);
        match self.rng.below(12) {
            // Any secret of the input, also a short one, raw or as a driver quotes it.
            0 | 1 if !self.input.is_empty() => {
                let known: Vec<&Secret> = self.input.iter().chain(&self.inner).collect();
                let text = self.rng.pick(&known).text.clone();
                let form = self.rng.pick(&[str::to_owned, json_escaped, percent])(&text);
                self.rng
                    .pick(&["no user for {}!", "invalid uuid: \"{}\"", "Duplicate entry '{}'"])
                    .replace("{}", &form)
            }
            2 => {
                let text = named(self, false);
                match text.parse::<u64>() {
                    Ok(number) if self.rng.chance(50) => format!("card {{ {name}: {number} }}"),
                    Ok(number) => json!({"body": json!({name: number}).to_string()}).to_string(),
                    Err(_) => json!({name: text, "n": 1}).to_string(),
                }
            }
            3 => json!({"body": json!({name: named(self, false)}).to_string()}).to_string(),
            4 => format!("{name}='{}' refused", named(self, true)),
            5 => {
                let front = *self.rng.pick(&FRONTS);
                let text = format!("{front}{}={}", self.rng.pick(&BARE), named(self, true));
                if self.rng.chance(50) { text } else { json!({"line": text}).to_string() }
            }
            6 => json!({"line": self.sentence()}).to_string(),
            7 if self.rng.chance(40) => format!("bytes \\x{} end", hex(&self.sentence())),
            7 => percent(&self.sentence()),
            8 => format!("GET http://u:{}@db/a refused", named(self, true)),
            9 => format!("Key (id, {name})=(1, {}) already exists.", named(self, true)),
            10 => format!("Duplicate entry '{}' for key 'u.{name}'", named(self, true)),
            _ => self.sentence(),
        }
    }
}

fn build(rng: &mut Rng) -> (Capture, Vec<Secret>, Vec<Secret>) {
    let mut case =
        Case { rng, all: Vec::new(), input: Vec::new(), inner: Vec::new(), in_text: false };
    let mut headers = case.headers(false);
    let body = case.body(&mut headers);
    let path = if case.rng.chance(30) { case.token() } else { "keep".to_owned() };
    let target = format!("/cb/{path}?{}", case.pairs());
    let mut reply_headers = case.headers(true);
    let reply = case.body(&mut reply_headers);
    let auth = case.object(1);
    let values = json!({"flag": [case.object(0), case.sentence()]});
    let effects = case.effects();
    let parts: Vec<String> = (0..case.rng.between(1, 4)).map(|_| case.message()).collect();
    let (name, kind) = (case.sentence(), case.sentence());
    let error = ErrorIdentity { kind, message: parts.join("\n"), frame: Some(case.sentence()) };
    let reason = case.message();
    let mut capture: Capture = serde_json::from_value(json!({
        "format": reproit_record::FORMAT, "id": "f-1700000000000-00000007",
        "recorded_at_ms": 1_700_000_000_000_u64, "op_id": "op",
        "request": {"method": "POST", "target": target, "headers": headers, "body": body},
        "outcome": {"status": 500, "error": null}, "effects": effects, "boot": [], "support": [],
        "ticks": {"clock": [], "rand": [], "uuid": [], "env": {}, "auth": [auth], "values": values},
        "name": name,
    }))
    .unwrap();
    // An assert has a reason and no error.
    if case.rng.chance(70) {
        capture.outcome.error = Some(error);
    } else {
        capture.outcome.capture_reason = Some(reason);
    }
    let response = HttpResponse { status: 500, headers: reply_headers, body: reply };
    capture.outcome.response = Some(response);
    case.all.append(&mut case.inner);
    (capture, case.all, case.input)
}

#[test]
fn no_planted_secret_reaches_the_cloud_metadata() {
    dst::run(TEST, &CLOUD_SEEDS, |rng| {
        let (mut capture, all, input) = build(rng);
        let keep = rng.chance(25);
        let redactor = Redactor::new(&[], &[]);
        let redactor = if keep { redactor.keep_inbound() } else { redactor };
        redactor.redact(&mut capture);
        // Values and columns are cut at 500 characters, which must not matter here.
        assert_gone(
            all.iter().chain(&input),
            "metadata",
            &metadata(&redactor, &capture).to_string(),
        );
        if !keep {
            // The error is in clear in the metadata, and the name is only masked there.
            (capture.outcome.error, capture.outcome.capture_reason, capture.name) =
                (None, None, None);
            // The claims keep a value under a secret name, and the sealed map names it for replay.
            capture.ticks.auth.clear();
            capture.kept_secrets.clear();
            let sealed = serde_json::to_string(&capture).unwrap();
            assert_gone(input.iter().filter(|s| s.spreads()), "the capture", &sealed);
        }
    });
}

/// The app gets the placeholder of a token and looks it up, so each place must hold the same one.
#[test]
fn one_secret_has_one_placeholder_in_a_capture_and_another_in_the_next() {
    dst::run(TEST, &[], |rng| {
        let (mut capture, _, _) = build(rng);
        let kind = *rng.pick(&[Kind::Long, Kind::Symbols, Kind::Token]);
        let secret = Secret::new(rng, kind).text;
        let mark = rng.text(ALNUM, 12);
        let at = |text: &str| format!("{mark}<{text}>");
        let (raw, url, json) = (at(&secret), at(&percent(&secret)), json!({"a": at(&secret)}));
        let field = *rng.pick(&FIELDS);
        capture.request.body = Body::Text(json!({field: secret, "note": raw}).to_string());
        capture.request.target = format!("/{url}?{field}={}", percent(&secret));
        for effect in &mut capture.effects {
            match &mut effect.call {
                Call::Http { url: to, headers, body, .. } => {
                    *to += &url;
                    headers.push(("x-a".into(), raw.clone()));
                    *body = Body::Text(json.to_string());
                }
                Call::Postgres { steps } => steps[0].params = vec![Some(Body::Text(raw.clone()))],
                Call::Redis { args } => args.push(Body::Text(json.to_string())),
                _ => unreachable!(),
            }
        }
        capture.outcome.error = Some(ErrorIdentity { kind: "E".into(), message: raw, frame: None });
        let redacted = [1, 2].map(|_| {
            let mut capture = capture.clone();
            Redactor::new(&[], &[]).redact(&mut capture);
            let text = serde_json::to_string(&capture).unwrap();
            let rest = text.split(&mark).skip(1);
            let shown: Vec<&str> = rest
                .map(|r| r.trim_start_matches(['<', '%', '3', 'C']).get(..20).unwrap())
                .collect();
            assert_eq!(shown.len(), 8, "{text}");
            let one: BTreeSet<&str> = shown.iter().copied().collect();
            assert!(one.len() == 1 && shown[0].starts_with("tok_"), "{secret:?}: {one:?}\n{text}");
            let field = &serde_json::from_str::<Value>(capture.request.body.as_text().unwrap())
                .unwrap()[field];
            assert_eq!(field, shown[0]);
            assert!(capture.request.target.ends_with(&format!("={}", shown[0])), "{text}");
            capture.effects.iter().for_each(|effect| effect.validate().unwrap());
            placeholders(&text)
        });
        assert!(redacted[0].is_disjoint(&redacted[1]), "two captures share a placeholder");
        assert_eq!(redacted[0].len(), redacted[1].len());
    });
}

/// In replay, the app gets the redacted texts and sends them on, and the recorded calls must match.
#[test]
fn a_text_that_the_app_sends_on_matches_its_recorded_call() {
    dst::run(TEST, &REPLAY_SEEDS, |rng| {
        let (mut capture, _, _) = build(rng);
        let keep = rng.chance(20);
        let redactor = Redactor::new(&[], &[]);
        let redactor = if keep { redactor.keep_inbound() } else { redactor };
        assert_replays(&mut capture, &redactor, keep);
    });
}

fn placeholders(text: &str) -> BTreeSet<String> {
    let hex = |t: &&str| t.len() == 16 && t.bytes().all(|b| b.is_ascii_hexdigit());
    text.split("tok_").skip(1).filter_map(|t| t.get(..16)).filter(hex).map(str::to_owned).collect()
}
