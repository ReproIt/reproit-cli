//! Zero planted values in an exported file and in `reproit show <file.cap>`. Each seed builds one
//! capture whose calls hold names, emails, phone numbers, paths, hosts, and secrets where an app
//! puts them. The file must also still serve every call that the app makes.

use std::collections::{BTreeMap, BTreeSet};

use reproit_cli::export::{Keep, file, scrub, show_file};
use reproit_engine::{Redactor, Replayer, likeness};
use reproit_proxy::{Attribution, Hub, Replayed};
use reproit_record::{Body, Call, Capture, Effect, ErrorIdentity, HttpResponse, Reply};
use serde_json::{Value, json};

#[allow(dead_code)]
#[path = "show/build.rs"]
mod build;
mod common;
#[path = "../../record/tests/dst/mod.rs"]
mod dst;
#[path = "fuzz_export/plant.rs"]
mod plant;
#[path = "fuzz_export/query.rs"]
mod query;
#[path = "../../capsule/tests/fuzz_redact/secret.rs"]
mod secret;
#[path = "fuzz_export/shell.rs"]
mod shell;
#[path = "fuzz_export/wire.rs"]
mod wire;

use plant::Person;
use secret::assert_gone;

const TEST: &str = "-p reproit-cli --test fuzz_export";
/// Seeds whose list of binary numbers holds digits of a token by chance.
const REGRESSIONS: [u64; 4] = [21061, 32727, 41778, 47710];

#[test]
fn no_planted_value_reaches_an_exported_file() {
    dst::run(TEST, &REGRESSIONS, |rng| {
        let mut person = Person::new(rng);
        let mut capture = capture(&mut person);
        let (style, at) = (query::Style::new(&mut person), query::value(&mut person));
        ask_with(&mut capture, style, &at);
        let mut gone = std::mem::take(&mut person.gone);
        // A PIN such as 7000 can equal a fixed part of a placeholder UUID.
        gone.retain(|secret| secret.text.len() != 4 || !secret.text.ends_with("000"));
        let clean = scrub(&capture, &[], &[], &Keep::default()).unwrap();
        for (old, new) in calls(&capture).zip(calls(&clean)) {
            assert!(likeness(&new.call, &old.call).is_some(), "{:?}\n{:?}", new.call, old.call);
            wire::same_shape(&old.reply, &new.reply);
        }
        let bytes = file::encode(clean).unwrap();
        let mut text = String::from_utf8(bytes.clone()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bug.cap");
        file::write(&path, &bytes).unwrap();
        let read = file::read(&path).unwrap();
        let mut numbers = String::new();
        for effect in calls(&read) {
            let (bytes, in_binary) = wire::decoded(&effect.reply);
            text += &bytes;
            numbers += &in_binary;
        }
        assert_gone(&gone, "the file", &text);
        let numeric = gone.iter().filter(|secret| secret.is_number());
        assert_gone(numeric, "a binary number of the file", &numbers);
        let shown = show_file(&path, true).unwrap();
        assert_gone(&gone, "show", &shown.text);
        assert_gone(&gone, "show --json", &shown.json.to_string());
        shell::needs_its_backends(&mut person, &read);
        app_encodes_again(read.clone(), style, &at);
        serves(read, &capture);
    });
}

/// Record time gives the request and the response a placeholder, and the replies of a database
/// and a cache keep the exact secret. The file holds one value for all of them.
#[test]
fn a_secret_has_one_placeholder_in_each_part_of_an_exported_file() {
    dst::run(TEST, &[], |rng| {
        let mut person = Person::new(rng);
        let (token, name) = (person.token(), person.first());
        let note = match person.rng.below(3) {
            0 => token.clone(),
            1 => format!("{name} key {token}"),
            _ => json!({ "from": name, "text": format!("key {token}") }).to_string(),
        };
        let rows = build::pg_rows(&["note"], &[&[Some(&note)]]);
        let cached = build::redis(&["GET", "note:1"], &build::bulk(&note));
        let effects = vec![build::pg("SELECT note FROM t", &[], &rows), cached];
        let mut capture = build::capture(effects);
        let body = Body::Text(json!({ "note": note }).to_string());
        capture.request.body = body.clone();
        capture.outcome.response = Some(HttpResponse { status: 500, headers: vec![], body });
        Redactor::new(&[], &[]).redact(&mut capture);

        let clean = scrub(&capture, &[], &[], &Keep::default()).unwrap();
        let body = clean.outcome.response.as_ref().unwrap().body.as_text().unwrap();
        let shown: Value = serde_json::from_str(body).unwrap();
        let shown = shown["note"].as_str().unwrap();
        for effect in &clean.effects {
            let wire = wire::decoded(&effect.reply).0;
            assert!(wire.contains(shown), "{note:?}: {shown:?} is not in {wire:?}");
            assert_gone(&person.gone, "a reply of the file", &wire);
        }
        assert_gone(&person.gone, "the response of the file", body);
    });
}

/// Puts `at` in the request, and a call of the app that sends it on.
fn ask_with(capture: &mut Capture, style: query::Style, at: &str) {
    let text = capture.request.body.as_text().unwrap();
    let mut body: Value = serde_json::from_str(text).unwrap();
    body["at"] = at.into();
    capture.request.body = Body::Text(body.to_string());
    capture.effects.push(query::effect(style, at));
}

/// The app reads the value of the exported request, and its call finds the recorded one.
fn app_encodes_again(clean: Capture, style: query::Style, at: &str) {
    let body: Value = serde_json::from_str(clean.request.body.as_text().unwrap()).unwrap();
    let new = body["at"].as_str().unwrap();
    // With no sign that the old value lacked, the recorded call has the bytes of the app.
    let signs = |text: &str| {
        text.chars().filter(|c| !c.is_ascii_alphanumeric() && !"-_.~".contains(*c)).collect()
    };
    let (now, before): (BTreeSet<char>, BTreeSet<char>) = (signs(new), signs(at));
    if now.is_subset(&before) {
        let Call::Http { url, .. } = &clean.effects.last().unwrap().call else { panic!() };
        assert!(url.contains(&format!("at={}&", style.encode(new))), "{at:?} {new:?} {url}");
    }
    let call = query::call(style, new);
    let want = clean.effects.last().unwrap().reply.clone();
    let (op, request) = (clean.op_id.clone(), clean.request.clone());
    let replayer = Replayer::portable(clean, BTreeMap::new());
    reproit_engine::Control::start(&*replayer, op, request, reproit_record::TraceLink::default());
    assert_eq!(replayer.replay(&call), Some(Replayed::Recorded(want)), "{call:?}");
}

fn calls(capture: &Capture) -> impl Iterator<Item = &Effect> {
    capture.support.iter().chain(&capture.boot).chain(&capture.effects)
}

/// The app sends its real constants, and replay must give each call the reply of its own record.
fn serves(clean: Capture, original: &Capture) {
    let replies: Vec<Reply> = clean.effects.iter().map(|e| e.reply.clone()).collect();
    let op = clean.op_id.clone();
    let request = clean.request.clone();
    let replayer = Replayer::portable(clean, BTreeMap::new());
    reproit_engine::Control::start(&*replayer, op, request, reproit_record::TraceLink::default());
    assert_eq!(replayer.attribute(reproit_record::Protocol::Http, None), Attribution::Dropped);
    for (effect, want) in original.effects.iter().zip(replies) {
        let got = replayer.replay(&effect.call);
        assert_eq!(got, Some(Replayed::Recorded(want)), "{:?}", effect.call);
    }
}

fn capture(p: &mut Person) -> Capture {
    let mut effects: Vec<Effect> = (0..p.rng.between(2, 6)).map(|at| wire::effect(p, at)).collect();
    p.rng.shuffle(&mut effects);
    let mut capture = build::capture(effects);
    let (name, email, id) = (p.name(), p.email(), p.uuid());
    let (token, phone, ip) = (p.token(), p.phone(), p.ip());
    let request = &mut capture.request;
    "POST".clone_into(&mut request.method);
    request.target = format!(
        "/users/{id}/orders?email={}&name={}&page=2&{}",
        secret::percent(&email),
        secret::percent(&name),
        p.token()
    );
    request.headers = [
        ("Authorization", format!("Bearer {token}")),
        ("Cookie", format!("sid={}; {}; theme=1", p.secret(), p.token())),
        ("X-Forwarded-For", ip.clone()),
        ("Host", p.host()),
        ("X-Tenant", p.name()),
        ("X-Auth-User", p.name()),
        ("content-type", "application/json".to_owned()),
    ]
    .map(|(name, value)| (name.to_owned(), value))
    .to_vec();
    let body = json!({"email": email, "name": name, "phone": phone, "qty": 3, "vip": true,
        "note": p.sentence(), "password": p.secret(), "nested": {"home": p.path(), "n": null}});
    request.body = Body::Text(body.to_string());
    let error = format!("cannot bill {name} <{email}>");
    let frame = Some(format!("bill ({}:22:9)", p.path() + "/server.js"));
    capture.outcome.error =
        Some(ErrorIdentity { kind: "TypeError".to_owned(), message: error, frame });
    capture.outcome.capture_reason = Some(p.sentence());
    capture.ticks.env =
        [("API_KEY".to_owned(), Some(p.secret())), ("HOME".to_owned(), Some(p.path()))].into();
    capture.ticks.uuid = vec![p.uuid()];
    capture.ticks.auth = vec![json!({"sub": p.email(), "name": p.name(), "exp": 1_797_166_490})];
    let random = p.hex(32);
    capture.ticks.values = BTreeMap::from([
        ("plan".to_owned(), vec![json!({"owner": p.name(), "seats": 4})]),
        ("reproit:random/16".to_owned(), vec![Value::from(random)]),
    ]);
    capture.name = Some(format!("Bug of {}", p.first()));
    capture.service = Some("billing".to_owned());
    capture.backend_env =
        Some([("DATABASE_URL".to_owned(), "postgres:///customer_db".to_owned())].into());
    capture
}
