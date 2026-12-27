//! Fixed inputs of the bugs that a seed found. A seed changes its meaning with the generator.

use reproit_cli::replay::Verdict;
use reproit_record::{CaptureStatus, Outcome};

use crate::answer::{Answer, Fate};
use crate::cloud::{self, Reply};
use crate::common::failed_capture;
use crate::plan::Plan;

/// The replay of a bug whose app now says `end`, and answers `bytes` up to `fate`.
fn plan(bytes: Vec<u8>, fate: Fate, end: Option<Outcome>) -> Plan {
    Plan {
        capture: failed_capture(1_797_166_490_000, None),
        boot: vec![],
        calls: vec![],
        reads_queue: false,
        end,
        end_first: true,
        answer: Answer { status: 200, bytes, fate },
        hop: None,
        diff: false,
    }
}

fn verdict(plan: &Plan) -> Option<Verdict> {
    crate::replay(plan).ok().map(|report| report.result)
}

/// Each answer passes only with its last byte. The client could not follow these, and took a cut
/// one for a whole one.
#[test]
fn an_answer_that_is_hard_to_follow_passes_only_when_whole() {
    let large = vec![b'x'; (4 << 20) + 1];
    let ok = "HTTP/1.1 200 OK\r\n";
    let headers = "x-many: v\r\n".repeat(140);
    let chunked = format!("{:x}\r\n", large.len());
    let answers: [(&str, Vec<u8>); 6] = [
        ("interim", format!("HTTP/1.1 103 X\r\n\r\n{ok}content-length: 0\r\n\r\n").into()),
        ("many headers", format!("{ok}{headers}content-length: 4\r\n\r\nbody").into()),
        ("not UTF-8", [ok.as_bytes(), b"x: \xe9\r\ncontent-length: 4\r\n\r\nbody"].concat()),
        (
            "two codings",
            format!("{ok}transfer-encoding: gzip, chunked\r\n\r\n1\r\nx\r\n0\r\n\r\n").into(),
        ),
        (
            "large",
            [format!("{ok}content-length: {}\r\n\r\n", large.len()).as_bytes(), &large].concat(),
        ),
        (
            "large chunk",
            [
                format!("{ok}transfer-encoding: chunked\r\n\r\n{chunked}").as_bytes(),
                &large,
                b"\r\n0\r\n\r\n",
            ]
            .concat(),
        ),
    ];
    for (name, bytes) in answers {
        let cut = if name == "interim" { 18 } else { bytes.len() - 1 };
        for end in [None, Some(Outcome::new(200, None))] {
            let whole = plan(bytes.clone(), Fate::Whole, end.clone());
            assert_eq!(verdict(&whole), Some(Verdict::Fixed), "{name}, whole, {end:?}");
            let cut = plan(bytes.clone(), Fate::Cut(cut), end.clone());
            assert_eq!(verdict(&cut), None, "{name}, cut, {end:?}");
        }
    }
}

/// The status is the one of the final response, not of the interim one before it.
#[test]
fn an_interim_response_is_not_the_answer() {
    let bytes = b"HTTP/1.1 103 X\r\n\r\nHTTP/1.1 500 X\r\ncontent-length: 0\r\n\r\n".to_vec();
    assert_eq!(verdict(&plan(bytes, Fate::Whole, None)), Some(Verdict::StillFails));
}

/// A service of a trace that got its request and never ended it was `not_called`, which passes.
#[test]
fn a_hop_that_hangs_was_called() {
    let mut hung = Plan { hop: Some(true), ..plan(vec![], Fate::Whole, None) };
    assert_eq!(verdict(&hung), None);
    hung.capture.status = CaptureStatus::ProcessCrashed;
    assert_eq!(verdict(&hung), Some(Verdict::StillFails));
    hung.hop = Some(false);
    assert_eq!(verdict(&hung), Some(Verdict::NotCalled));
}

/// A refusal whose body did not come whole was an outage, which only warns.
#[test]
fn a_refusal_with_a_cut_body_still_fails_ci() {
    for status in [401, 402, 403] {
        let bytes = format!("HTTP/1.1 {status} X\r\ncontent-length: 9\r\n\r\nhalf").into_bytes();
        let done = cloud::run(&Reply {
            status,
            sent: bytes.len(),
            head: bytes.len() - 4,
            bytes,
            list: false,
            cloud_sink: true,
            markdown: false,
        });
        assert_eq!(done.code, 2, "{}", done.text);
    }
}
