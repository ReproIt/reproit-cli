//! A secret inside a compressed body must leave no sealed text in clear.

use std::collections::BTreeMap;
use std::io::Write;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reproit_capsule::{Hider, Redactor, UNREADABLE, has_unreadable, metadata};
use reproit_record::{
    Body, Call, Capture, CaptureId, CaptureStatus, Effect, ErrorIdentity, FORMAT, HttpRequest,
    HttpResponse, Kind, OpId, Origin, Outcome, Reply, Ticks,
};

const SECRET: &str = "Planted-br-zstd-9f3a";
/// `{"password": SECRET, "items": []}`, from Node's `zlib`.
const BROTLI: &str = "ixaAeyJwYXNzd29yZCI6IlBsYW50ZWQtYnItenN0ZC05ZjNhIiwiaXRlbXMiOltdfQM=";
const ZSTD: &str = "KLUv/SAucQEAeyJwYXNzd29yZCI6IlBsYW50ZWQtYnItenN0ZC05ZjNhIiwiaXRlbXMiOltdfQ==";
const GZIP_THEN_BROTLI: &str = "iyCAH4sIAAAAAAAAE6tWKkgsLi7PL0pRslIKyEnMK0lN0U0q0q0qLknRtUwzTlTSUcos\
                                Sc0tVrKKjq0FAMv106guAAAAAw==";

fn json() -> String {
    format!(r#"{{"password":"{SECRET}","items":[]}}"#)
}

fn packed(bytes: &[u8]) -> Body {
    Body::B64(STANDARD.encode(bytes))
}

fn gzip(text: &[u8]) -> Vec<u8> {
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    out.write_all(text).unwrap();
    out.finish().unwrap()
}

fn deflate(text: &[u8]) -> Vec<u8> {
    let mut out = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    out.write_all(text).unwrap();
    out.finish().unwrap()
}

fn headers(encoding: &str) -> Vec<(String, String)> {
    let mut all = vec![("content-type".to_owned(), "application/json".to_owned())];
    if !encoding.is_empty() {
        all.push(("Content-Encoding".to_owned(), encoding.to_owned()));
    }
    all
}

fn effect(sent: (&str, Body), got: (&str, Body)) -> Effect {
    let call = Call::Http {
        method: "POST".to_owned(),
        url: "https://api.example.com/x".to_owned(),
        headers: headers(sent.0),
        body: sent.1,
    };
    let reply = Reply::Http { status: 200, headers: headers(got.0), body: got.1, trailers: vec![] };
    Effect { key: call.key(), call, reply }
}

/// The app failed with an error that holds the secret.
fn capture() -> Capture {
    let error = ErrorIdentity {
        kind: "Error".to_owned(),
        message: format!("login failed for {SECRET}"),
        frame: None,
    };
    let mut outcome = Outcome::new(500, Some(error));
    outcome.capture_reason = Some(format!("no session for {SECRET}"));
    Capture {
        format: FORMAT,
        id: CaptureId::new(1_700_000_000_000, 7),
        recorded_at_ms: 1_700_000_000_000,
        op_id: OpId::try_from("op1".to_owned()).unwrap(),
        status: CaptureStatus::Failed,
        request: HttpRequest {
            method: "POST".to_owned(),
            target: "/login".to_owned(),
            headers: headers(""),
            body: Body::Text("{}".to_owned()),
        },
        job: None,
        outcome,
        effects: Vec::new(),
        boot: Vec::new(),
        support: Vec::new(),
        ticks: Ticks::default(),
        trace_id: None,
        parent_op_id: None,
        service: None,
        origin: Origin::Recorded,
        kind: Kind::Failure,
        answers: BTreeMap::new(),
        name: None,
        backend_env: None,
        timezone: None,
        python_hash_seed: None,
        kept_secrets: BTreeMap::new(),
    }
}

fn replied(encoding: &str, body: Body) -> Capture {
    let mut capture = capture();
    capture.effects = vec![effect(("", Body::default()), (encoding, body))];
    capture
}

fn leaving_texts(capture: &Capture) -> String {
    let error = capture.outcome.error.as_ref().unwrap();
    let cloud = metadata(&Redactor::new(&[], &[]), capture);
    format!("{} {:?} {cloud}", error.message, capture.outcome.capture_reason)
}

fn assert_masked(mut capture: Capture, case: &str) {
    let before = capture.clone();
    Redactor::new(&[], &[]).redact(&mut capture);
    let shown = leaving_texts(&capture);
    assert!(!shown.contains(SECRET), "{case}: {shown}");
    assert!(shown.contains("login failed for tok_"), "{case}: {shown}");
    // The app gets the same bytes in replay.
    assert_eq!(capture.effects, before.effects, "{case}");
}

#[test]
fn a_secret_of_each_encoding_leaves_the_error() {
    let text = json();
    let fixed = |b64: &str| Body::B64(b64.to_owned());
    assert_masked(replied("gzip", packed(&gzip(text.as_bytes()))), "gzip");
    assert_masked(replied("x-gzip", packed(&gzip(text.as_bytes()))), "x-gzip");
    assert_masked(replied("", packed(&gzip(text.as_bytes()))), "gzip with no header");
    assert_masked(replied("deflate", packed(&deflate(text.as_bytes()))), "deflate");
    assert_masked(replied("br", fixed(BROTLI)), "br");
    assert_masked(replied("zstd", fixed(ZSTD)), "zstd");
    assert_masked(replied("", fixed(ZSTD)), "zstd with no header");
    assert_masked(replied("gzip, br", fixed(GZIP_THEN_BROTLI)), "stacked");
    let twice = gzip(&gzip(text.as_bytes()));
    assert_masked(replied("gzip, gzip", packed(&twice)), "gzip twice");
}

#[test]
fn each_place_of_a_compressed_body_is_read() {
    let body = || packed(&gzip(json().as_bytes()));

    let mut sent = capture();
    sent.effects = vec![effect(("gzip", body()), ("", Body::default()))];
    assert_masked(sent, "outbound request");

    let mut inbound = capture();
    inbound.request.headers = headers("gzip");
    inbound.request.body = body();
    assert_masked(inbound, "inbound request");

    let mut answered = capture();
    let response = HttpResponse { status: 500, headers: headers("gzip"), body: body() };
    answered.outcome.response = Some(response);
    assert_masked(answered, "recorded response");

    let mut boot = capture();
    boot.boot = vec![effect(("", Body::default()), ("gzip", body()))];
    Redactor::new(&[], &[]).redact(&mut boot);
    assert!(!leaving_texts(&boot).contains(SECRET), "boot");
}

#[test]
fn a_body_that_cannot_be_read_masks_the_whole_error() {
    let bomb = packed(&gzip(&vec![b'a'; 8 * 1024 * 1024 + 1]));
    let mut layers = json().into_bytes();
    for _ in 0..5 {
        layers = gzip(&layers);
    }
    let cases = [
        ("unknown encoding", replied("compress", packed(&[0x1f, 0x9d, 0x90, 0xff]))),
        ("broken bytes", replied("br", packed(&[0xff; 32]))),
        ("over the limit", replied("gzip", bomb)),
        ("too many layers", replied("gzip,gzip,gzip,gzip,gzip", packed(&layers))),
    ];
    for (case, mut capture) in cases {
        assert!(has_unreadable(&capture), "{case}");
        Redactor::new(&[], &[]).redact(&mut capture);
        assert_eq!(capture.outcome.error.as_ref().unwrap().message, UNREADABLE, "{case}");
        assert_eq!(capture.outcome.capture_reason.as_deref(), Some(UNREADABLE), "{case}");
    }
    let limit = packed(&gzip(&vec![b'a'; 8 * 1024 * 1024]));
    assert!(!has_unreadable(&replied("gzip", limit)), "at the limit");
}

#[test]
fn a_body_that_the_client_decoded_already_is_not_unreadable() {
    // Some HTTP clients decode the body and keep the header.
    let mut capture = replied("gzip", Body::Text(json()));
    assert!(!has_unreadable(&capture));
    // It is plain text, so it gets the placeholder as any reply does.
    Redactor::new(&[], &[]).redact(&mut capture);
    assert!(!leaving_texts(&capture).contains(SECRET));
}

#[test]
fn a_capture_of_an_earlier_version_is_masked_when_it_is_read() {
    let mut old = replied("gzip", packed(&gzip(json().as_bytes())));
    let effects = old.effects.clone();
    Redactor::new(&[], &[]).mask_unsearched(&mut old);
    assert!(!leaving_texts(&old).contains(SECRET));
    assert_eq!(old.effects, effects);

    let mut plain = capture();
    Redactor::new(&[], &[]).mask_unsearched(&mut plain);
    assert_eq!(plain, capture(), "a capture with no compressed body does not change");
}

#[test]
fn a_shown_compressed_call_prints_none_of_its_bytes() {
    let mut call = effect(("gzip", packed(&gzip(json().as_bytes()))), ("", Body::default())).call;
    Hider::new(&Redactor::new(&[], &[]), &std::collections::BTreeSet::new()).call(&mut call);
    let Call::Http { body, .. } = &call else { unreachable!() };
    assert!(body.as_text().unwrap().starts_with("[REDACTED] (compressed body, "), "{body:?}");
}

/// Field 1 of a protobuf message holds `SECRET`, in one gRPC frame.
fn grpc_reply(encoding: &str) -> Capture {
    let mut message = vec![0x0a, u8::try_from(SECRET.len()).unwrap()];
    message.extend(SECRET.bytes());
    if encoding == "gzip" {
        message = gzip(&message);
    }
    let mut frame = vec![u8::from(!encoding.is_empty())];
    frame.extend(u32::try_from(message.len()).unwrap().to_be_bytes());
    frame.extend(message);
    let mut capture = replied("", packed(&frame));
    let Reply::Http { headers, .. } = &mut capture.effects[0].reply else { unreachable!() };
    *headers = vec![("content-type".to_owned(), "application/grpc".to_owned())];
    if !encoding.is_empty() {
        headers.push(("grpc-encoding".to_owned(), encoding.to_owned()));
    }
    capture
}

#[test]
fn a_string_of_a_grpc_message_leaves_no_error() {
    for encoding in ["", "gzip"] {
        assert_masked(grpc_reply(encoding), encoding);

        let mut old = grpc_reply(encoding);
        Redactor::new(&[], &[]).mask_unsearched(&mut old);
        assert!(!leaving_texts(&old).contains(SECRET), "{encoding}");

        // The replayed app gets the exact message, and prints it again.
        let printed = reproit_capsule::message_strings(&grpc_reply(encoding));
        let none = std::collections::BTreeSet::new();
        let hider = Hider::new(&Redactor::new(&[], &[]), &none).printing_none_of(&printed);
        let mut line = format!("Error: login failed for {SECRET}");
        hider.text(&mut line);
        assert!(!line.contains(SECRET), "{line}");
    }
    // An encoding that cannot be read.
    let mut unreadable = grpc_reply("snappy");
    Redactor::new(&[], &[]).redact(&mut unreadable);
    assert_eq!(unreadable.outcome.error.unwrap().message, UNREADABLE);
}
