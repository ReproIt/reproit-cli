//! Inputs that once put a private text into an exported file, or made `show` of a file from a
//! stranger use too much time or memory.

use std::time::{Duration, Instant};

use reproit_cli::export::{Keep, file, scrub, scrub_with_notes, show_file};
use reproit_engine::Redactor;
use reproit_proxy::{Backend, encode_msg, error_response};
use reproit_record::{Body, Call, Capture, Effect, ErrorIdentity, HttpResponse, Reply};

#[allow(dead_code)]
#[path = "show/build.rs"]
mod build;
mod common;

use build::{EOF, capture, lenenc, mysql, mysql_column, pg, pg_rows};

/// The exported file and its wire bytes as text.
fn exported(capture: &Capture) -> String {
    let clean = scrub(capture, &[], &[], &Keep::default()).unwrap();
    let mut text = String::from_utf8(file::encode(clean.clone()).unwrap()).unwrap();
    for effect in clean.support.iter().chain(&clean.effects) {
        if let Reply::Postgres { wire } | Reply::Mysql { wire } | Reply::Redis { wire } =
            &effect.reply
        {
            text += &String::from_utf8_lossy(&wire.to_bytes().unwrap());
        }
    }
    text
}

fn gone(capture: &Capture, private: &[&str]) {
    let text = exported(capture);
    for private in private {
        assert!(!text.contains(private), "{private} is in {text}");
    }
}

fn request(target: &str, headers: &[(&str, &str)], body: &str) -> Capture {
    let mut out = capture(vec![]);
    target.clone_into(&mut out.request.target);
    out.request.headers = headers.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())).collect();
    out.request.body = Body::Text(body.to_owned());
    out
}

fn failed_query(code: &str, message: &str) -> Capture {
    let wire = [error_response(code, message), Backend::ready(b'I')].concat();
    capture(vec![pg("INSERT INTO users VALUES (1)", &[], &wire)])
}

#[test]
fn a_column_named_after_its_literal_is_replaced() {
    for value in ["John Smith", "+1 415 555 0134", "alice"] {
        let packets = [vec![1], mysql_column(value, "", 0xFD), lenenc(value), EOF.to_vec()];
        gone(&capture(vec![mysql(&format!("SELECT '{value}'"), &packets)]), &[value]);
    }
    let sql = "SELECT count(*), total FROM orders";
    let columns = ["count(*)", "total"].map(|name| mysql_column(name, "", 0x08));
    let [first, second] = columns;
    let row = [lenenc("3"), lenenc("4")].concat();
    let text = exported(&capture(vec![mysql(sql, &[vec![2], first, second, row, EOF.to_vec()])]));
    assert!(text.contains("\u{8}count(*)") && text.contains("\u{5}total"), "{text}");
}

#[test]
fn every_kind_of_comment_is_replaced() {
    let ok = [vec![0, 0, 0, 2, 0, 0, 0]];
    gone(&capture(vec![mysql("SELECT 1 # refund for John Smith", &ok)]), &["John", "Smith"]);
    let rows = pg_rows(&["n"], &[&[Some("1")]]);
    let sql = "SELECT 1 /* a /* b */ owner John Smith */";
    gone(&capture(vec![pg(sql, &[], &rows)]), &["John", "Smith"]);
}

#[test]
fn headers_queries_and_forms_keep_no_bare_value() {
    let id = "kJhGfDsAqWeRtYuIoP";
    let headers = [
        ("x-auth-request-user", "Maria Garcia"),
        ("x-session-owner", "Aurelio de la Cruz"),
        ("cookie", &format!("{id}; a=1")),
        ("authorization", "Bearer s3cretvalue"),
    ];
    let capture = request(&format!("/verify?{id}&john.smith"), &headers, "");
    gone(&capture, &["Maria", "Aurelio", id, "john.smith", "s3cretvalue"]);
    assert!(exported(&capture).contains("Bearer tok_"));
    let form = [("content-type", "application/x-www-form-urlencoded")];
    gone(&request("/", &form, "CorrectHorseBattery"), &["CorrectHorse"]);
    let json = [("content-type", "application/json")];
    gone(&request("/", &json, r#"{"phone":4.155550134e9}"#), &["4.15555"]);
}

#[test]
fn a_hash_field_that_is_an_id_is_replaced() {
    let wire = b"*6\r\n$18\r\nkJhGfDsAqWeRtYuIoP\r\n$1\r\n1\r\n$10\r\njohn.smith\r\n$1\r\n2\r\n\
        $9\r\nfirstName\r\n$1\r\n3\r\n";
    let args = ["HGETALL", "sessions"].map(|arg| Body::Text(arg.to_owned())).to_vec();
    let reply = Reply::Redis { wire: Body::from_bytes(wire) };
    let capture = capture(vec![Effect::new(Call::Redis { args }, reply)]);
    gone(&capture, &["kJhGfDsAqWeRtYuIoP", "john.smith"]);
    assert!(exported(&capture).contains("firstName"));
}

#[test]
fn database_messages_keep_only_names_of_the_schema() {
    gone(&failed_query("23505", "Customer \"Alice\" already exists"), &["Alice"]);
    gone(&failed_query("42704", "role \"jsmith\" does not exist"), &["jsmith"]);
    let known = exported(&failed_query("42P01", "relation \"users\" does not exist"));
    assert!(known.contains("relation \"users\" does not exist"), "{known}");
    let zone =
        [Backend::parameter_status("TimeZone", "Europe/Ljubljana"), Backend::ready(b'I')].concat();
    let reply = Reply::Postgres { wire: Body::from_bytes(&zone) };
    let mut startup = capture(vec![]);
    startup.support = vec![Effect::new(Call::Postgres { steps: vec![] }, reply)];
    gone(&startup, &["Ljubljana"]);
    let joined = "SELECT u.name FROM pg_class c, users u";
    gone(&capture(vec![pg(joined, &[], &pg_rows(&["name"], &[&[Some("Alice")]]))]), &["Alice"]);
}

#[test]
fn an_error_message_is_always_a_placeholder() {
    let mut out = capture(vec![]);
    let message = "cannot reach billing-prod.internal as Margaret".to_owned();
    out.outcome.error = Some(ErrorIdentity { kind: "Error".into(), message, frame: None });
    gone(&out, &["billing", "internal", "Margaret", "reach"]);
}

#[test]
fn a_dotted_error_type_stays_and_a_host_in_its_place_does_not() {
    let failed = |kind: &str| {
        let mut out = capture(vec![]);
        let error = ErrorIdentity { kind: kind.into(), message: "x".into(), frame: None };
        out.outcome.error = Some(error);
        out
    };
    for kind in ["System.InvalidOperationException", "Npgsql.PostgresException", "a.B+CError"] {
        assert!(exported(&failed(kind)).contains(kind), "{kind}");
    }
    gone(&failed("billing.corp.internal"), &["billing", "corp.internal"]);
    gone(&failed("margaret.error"), &["margaret"]);
    // A value of the capture stays a value, whatever its shape.
    let mut echoed = failed("Margaret.SmithError");
    echoed.request.body = Body::Text(r#"{"name":"Margaret.SmithError"}"#.to_owned());
    gone(&echoed, &["Margaret"]);
}

/// Record time gives the request and the response a placeholder, and a reply keeps the exact
/// secret. Both are one value, so the file holds one placeholder for them.
#[test]
fn a_secret_that_a_reply_holds_exact_gets_the_placeholder_of_the_request() {
    let token = format!("ghp_{}", "a1B2".repeat(9));
    let note = format!("call me, key {token}");
    for cell in [note.as_str(), token.as_str()] {
        let rows = pg_rows(&["note"], &[&[Some(cell)]]);
        let mut recorded = capture(vec![pg("SELECT note FROM t", &[], &rows)]);
        let body = Body::Text(serde_json::json!({ "note": cell }).to_string());
        recorded.request.body = body.clone();
        recorded.outcome.response = Some(HttpResponse { status: 500, headers: vec![], body });
        Redactor::new(&[], &[]).redact(&mut recorded);

        let clean = scrub(&recorded, &[], &[], &Keep::default()).unwrap();
        let body = clean.outcome.response.as_ref().unwrap().body.as_text().unwrap();
        let shown: serde_json::Value = serde_json::from_str(body).unwrap();
        let shown = shown["note"].as_str().unwrap();
        let Reply::Postgres { wire } = &clean.effects[0].reply else { panic!("not Postgres") };
        let wire = String::from_utf8_lossy(&wire.to_bytes().unwrap()).into_owned();
        assert!(wire.contains(shown), "{shown} is not in {wire}");
        gone(&recorded, &[&token]);
    }
}

/// `show` of a file must cost about as much as its bytes, also when a stranger wrote it.
#[test]
fn a_hostile_file_costs_no_more_than_its_size() {
    let mut body = 1u16.to_be_bytes().to_vec();
    body.extend([b"n\0\0\0\0\0\0\0", &1700u32.to_be_bytes()[..], &[0; 7], &[1]].concat());
    let mut numbers = encode_msg(b'T', &body);
    // No digit, but a weight and a scale of tens of thousands.
    let cell = [0u16, 32_767, 0, 65_535].iter().flat_map(|n| n.to_be_bytes()).collect::<Vec<_>>();
    numbers.extend((0..12_000).flat_map(|_| Backend::data_row(&[Some(cell.clone())])));
    numbers.extend(Backend::ready(b'I'));
    let mut row = Backend::data_row(&[Some("1")]);
    row.extend(Backend::ready(b'I'));
    let many = (0..300).map(|n| pg(&format!("SELECT {n} {}", "x ".repeat(2_000)), &[], &row));
    let literals = format!("SELECT f({}'a')", "'a',".repeat(100_000));
    let dir = tempfile::tempdir().unwrap();
    for effects in
        [vec![pg("SELECT n", &[], &numbers)], many.collect(), vec![pg(&literals, &[], &row)]]
    {
        let path = dir.path().join("x.cap");
        std::fs::write(&path, file::encode(capture(effects)).unwrap()).unwrap();
        let start = Instant::now();
        let shown = show_file(&path, true).unwrap();
        let took = start.elapsed();
        assert!(took < Duration::from_secs(20), "{took:?}");
        assert!(shown.text.len() < 64 << 20, "{} bytes", shown.text.len());
        println!("{took:?}, {} bytes", shown.text.len());
    }
}

/// The app sends its own encoding of each value, so each part of a URL or a form that export
/// does not replace keeps its bytes, and a placeholder gets the form of the value that it
/// replaces.
#[test]
fn a_url_and_a_form_keep_their_percent_encoding() {
    let same = "a=%3A&b=%3a&c=1%3a2&d=%20&e=+&f=&g=true&h=1&h=2&%70age=2&i=";
    let clean = |capture: &Capture| scrub(capture, &[], &[], &Keep::default()).unwrap();
    let out = clean(&request(&format!("/v1/a%2Fb?{same}"), &[], ""));
    let (_, query) = out.request.target.split_once('?').unwrap();
    assert_eq!(query, same);
    let form = [("content-type", "application/x-www-form-urlencoded")];
    for (target, want) in [
        ("/x?at=slowly%3A200", "/x?at=str_001%3A200"),
        ("/x?at=slowly%3a200", "/x?at=str_001%3a200"),
        ("/x?at=slowly:200", "/x?at=str_001:200"),
        ("/x?m=a%40corp.example.org", "/x?m=user_1%40example.invalid"),
        ("/x?p=%2B1+415+555+0134", "/x?p=%2B10000000001"),
        ("/x/slowly%3A200", "/x/str_001%3A200"),
        (
            "/x?u=https%3A%2F%2Fapi.corp.example.org%2Fa",
            "/x?u=https%3A%2F%2Fhost-1.example.invalid%2Fa",
        ),
        ("/x?at=slowly%3A200#by%3Ajohn", "/x?at=str_001%3A200#str_002%3Astr_003"),
    ] {
        assert_eq!(clean(&request(target, &[], "")).request.target, want);
    }
    let body = clean(&request("/x", &form, "at=slowly%3a200&ok=%3A&n=")).request.body;
    assert_eq!(body, Body::Text("at=str_001%3a200&ok=%3A&n=".into()));
}

/// The exported bytes hold a kept column in base64, so the user does not see it there.
#[test]
fn a_kept_password_column_of_a_row_gives_a_warning() {
    let hash = "pbkdf2_sha256$600000$c2FsdA$PlantedHashBytes";
    let rows = pg_rows(&["password"], &[&[Some(hash)]]);
    let recorded = capture(vec![pg("SELECT password FROM users", &[], &rows)]);
    let keep = Keep { columns: vec!["password".into()], values: vec![] };
    let (_, notes) = scrub_with_notes(&recorded, &[], &[], &keep).unwrap();
    let warnings = notes.warnings.into_iter().collect::<Vec<_>>().join("\n");
    assert!(warnings.contains("a value of `password`"), "{warnings}");
    assert!(!warnings.contains("PlantedHash"), "{warnings}");
}
