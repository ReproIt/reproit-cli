//! Zero planted secrets in `reproit show` and `reproit bugreport`. Each seed builds one capture
//! whose calls hold secrets where a server or a driver puts them, saves it, and reads it back with
//! both commands.

use reproit_cli::bugreport;
use reproit_cli::project::Project;
use reproit_cli::show::show;
use reproit_engine::Redactor;
use reproit_record::{Body, Capture, CaptureId, Effect, ErrorIdentity};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU32, Ordering};

#[allow(dead_code)]
#[path = "show/build.rs"]
mod build;
mod common;
#[path = "../../record/tests/dst/mod.rs"]
mod dst;
#[path = "fuzz_show/other.rs"]
mod other;
#[path = "../../capsule/tests/fuzz_redact/secret.rs"]
mod secret;
#[path = "fuzz_show/sql.rs"]
mod sql;

use dst::Rng;
use secret::{FRONTS, Kind, Secret, assert_gone, hex, json_escaped, percent};

const TEST: &str = "-p reproit-cli --test fuzz_show_bugreport";
/// Names of columns and fields. A `*_pwd`, `*_pin`, or `*_cvv` column often holds a number.
pub const NAMES: [&str; 14] = [
    "password",
    "password_hash",
    "api_key",
    "PasswordHash",
    "user_pwd",
    "client_secret",
    "refresh_token",
    "card_number",
    "cvv",
    "ssn",
    "login_pin",
    "card_cvv",
    "admin_pwd",
    "userPin",
];

/// Seeds that failed before a fix.
const SEEDS: [u64; 15] = [
    1,    // the name and the error of the capture, and a `*_pin` column
    3,    // a token as a JSON key
    6,    // a secret in a JSON literal, echoed by the error
    7,    // an echo of a stored secret, and a token in hex
    12,   // an encoded echo
    8,    // a token after the letter of an escape
    14,   // `IDENTIFIED BY`
    2,    // a kept answer under an alias
    22,   // a MySQL column with the text of its expression as name
    49,   // `AS 'x'`
    127,  // base64 of MongoDB bytes
    173,  // a Redis key such as `user_pwd:<secret>`
    564,  // a kept answer for a MySQL view
    731,  // `x = password` of SQL Server
    1063, // a pattern that cut a literal before the SQL rules
];

/// The plants of one capture.
pub struct Case<'a> {
    pub rng: &'a mut Rng,
    pub gone: Vec<Secret>,
    /// Secrets that a call names without a doubt, so an echo elsewhere is known too.
    pub named: Vec<Secret>,
    /// False when the latest statement hides which of its columns hold the secrets.
    pub sure: bool,
    /// Each select with its columns and its row, for a kept answer.
    pub selects: Vec<(String, Value)>,
}

impl Case<'_> {
    pub fn plant(&mut self, secret: &Secret) -> String {
        self.gone.push(secret.clone());
        secret.text.clone()
    }

    pub fn secret(&mut self) -> Secret {
        let secret = Secret::named(self.rng);
        self.plant(&secret);
        secret
    }

    /// The columns and the row of a select of this capture.
    #[must_use]
    pub fn select(&self, sql: &str) -> Option<Value> {
        self.selects.iter().find(|(known, _)| known == sql).map(|(_, answer)| answer.clone())
    }

    pub fn name(&mut self) -> &'static str {
        self.rng.pick(&NAMES)
    }

    /// Text under a neutral name that a rule must still find: a token, a named value in JSON, or
    /// an echo of a secret that another call names.
    pub fn neutral(&mut self) -> String {
        let long: Vec<&Secret> = self.named.iter().filter(|s| s.spreads()).collect();
        if !long.is_empty() && self.rng.chance(40) {
            let echo = &self.rng.pick(&long).text;
            return match self.rng.below(3) {
                0 => format!("/cb?q={}&n=1", percent(echo)),
                1 => format!("was \"{}\"", json_escaped(echo)),
                _ => format!("was {echo}."),
            };
        }
        match self.rng.below(5) {
            0 => "keep".to_owned(),
            // As Postgres prints a `bytea`.
            4 => {
                let token = Secret::token(self.rng);
                format!("\\x{}", hex(&self.plant(&token)))
            }
            1 => self.object().to_string(),
            _ => self.sentence(),
        }
    }

    pub fn sentence(&mut self) -> String {
        let front = *self.rng.pick(&FRONTS);
        let before = if front.is_empty() { "" } else { *self.rng.pick(&["got", "got a "]) };
        let token = Secret::token(self.rng);
        format!("{before}{front}{}{}", self.plant(&token), self.rng.pick(&["", " end", "\0"]))
    }

    /// A secret as a JSON value, a number when it has only digits.
    pub fn json_value(&mut self) -> Value {
        let secret = self.secret();
        match secret.text.parse::<u64>() {
            Ok(number) if self.rng.chance(60) => number.into(),
            _ => secret.text.into(),
        }
    }

    pub fn object(&mut self) -> Value {
        let mut out = json!({"keep": "keep", "token_count": 3});
        out[self.name()] = self.json_value();
        match self.rng.below(5) {
            0 => out["list"] = json!([{ self.name(): self.json_value() }, self.sentence()]),
            1 => out["inner"] = self.object().to_string().into(),
            2 => {
                let token = Secret::token(self.rng);
                out[self.plant(&token)] = json!({"a": 1});
            }
            _ => {}
        }
        out
    }
}

fn build(case: &mut Case) -> Capture {
    // A saved seed can run twice at the same time, and each run needs its own file in the store.
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let id = CaptureId::new(1_797_166_490_000, NEXT.fetch_add(1, Ordering::Relaxed));
    // The saved seeds have this draw.
    case.rng.next_u64();
    let effects: Vec<Effect> = (0..case.rng.between(3, 6))
        .map(|_| match case.rng.below(8) {
            0..=2 => sql::postgres(case),
            3 | 4 => sql::mysql(case),
            5 => sql::mssql(case),
            6 => other::redis(case),
            _ => match case.rng.below(3) {
                0 => other::mongo(case),
                1 => other::broker(case),
                _ => other::http(case),
            },
        })
        .collect();
    let mut capture = build::capture(effects);
    if case.rng.chance(30) {
        capture.boot = vec![capture.effects.remove(0)];
    }
    capture.id = id;
    let token = Secret::token(case.rng);
    // A name has at most 80 characters.
    capture.name = (token.text.len() < 80).then(|| case.plant(&token));
    if case.rng.chance(15) {
        // A capture without a placeholder has fewer rules, because no reply can hold a session.
        return capture;
    }
    let token = Secret::new(case.rng, Kind::Long);
    capture.request.headers =
        vec![("Authorization".into(), format!("Bearer {}", case.plant(&token)))];
    capture.request.body = Body::Text(case.object().to_string());
    capture.ticks = serde_json::from_value(json!({
        "clock": [1.0], "rand": [], "uuid": [], "env": {},
        "auth": [{"sub": "keep", "jti": case.secret().text, "meta": case.object(),
            "note": case.neutral()}],
        "values": {"flag": [case.object(), case.neutral()], "reproit:random/8": [case.secret().text]},
    }))
    .unwrap();
    let (kind, message) = (case.sentence(), format!("bad: {}", case.neutral()));
    capture.outcome.error = Some(ErrorIdentity { kind, message, frame: Some(case.sentence()) });
    capture
}

#[test]
fn no_planted_secret_reaches_show_or_the_bug_report() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(common::reproit(tmp.path(), &[], &["init"]).status.success());
    // `bugreport` reads the current folder. This test is the only one here that uses it.
    std::env::set_current_dir(tmp.path()).unwrap();
    let project = Project::open().unwrap();
    dst::run(TEST, &SEEDS, |rng| {
        let mut case =
            Case { rng, gone: Vec::new(), named: Vec::new(), sure: true, selects: Vec::new() };
        let mut capture = build(&mut case);
        let redactor = Redactor::new(&[], &[]);
        let redactor = if case.rng.chance(25) { redactor.keep_inbound() } else { redactor };
        redactor.redact(&mut capture);
        // A developer adds an answer later, by the key of a redacted call.
        other::answers(&mut case, &mut capture);
        let gone = &case.gone;
        let id = capture.id.clone();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let full = case.rng.chance(80);
        let (shown, report) = runtime.block_on(async {
            project.store.save(&capture).await.unwrap();
            let shown = show(&project, &id, full).await.unwrap();
            let report = bugreport::run(Some(id.as_str()), None).await.unwrap();
            // Each save reads the whole folder, so a long run must not fill it.
            project.store.remove(&id).await.unwrap();
            (shown, report)
        });
        for (what, done) in [("show", &shown), ("bugreport", &report)] {
            assert_gone(gone, &format!("{what} --json"), &done.json.to_string());
            assert_gone(gone, what, &done.text);
        }
        let shown = shown.json;
        let calls = report.json["capture"]["calls"].as_array().map(Vec::len);
        assert_eq!(calls, shown["calls"].as_array().map(Vec::len));
        // A reply that does not decode would hide a leak behind its size.
        assert!(!shown.to_string().contains("undecoded"), "{shown}");
    });
}
