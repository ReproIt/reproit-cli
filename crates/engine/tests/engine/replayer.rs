use std::collections::BTreeMap;
use std::time::Duration;

use reproit_engine::{Control, Replayer};
use reproit_proxy::{Hub, Replayed};
use reproit_record::{
    Answer, Body, Call, Effect, EngineMsg, Protocol, RedisValue, Reply, Ticks, TraceLink,
};
use serde_json::{Value, json};

use crate::common::{capture, http_call, op, outcome, redis, redis_call, request};
use Step::{End, Send, Start, StartOther};
use Want::{Answer as Ans, Miss, Recorded as Rec};

type Pairs = &'static [(&'static [&'static str], &'static str)];

#[derive(Clone, Copy)]
enum Step {
    Start,
    StartOther,
    End,
    Send(&'static [&'static str], Want),
}

#[derive(Clone, Copy)]
enum Want {
    Recorded(&'static str),
    Answer(&'static str),
    Miss,
}

struct Case {
    name: &'static str,
    boot: Pairs,
    effects: Pairs,
    support: Pairs,
    answers: Pairs,
    steps: &'static [Step],
    /// The `actual` and `expected` call args of the first divergence.
    divergence: Option<(&'static [&'static str], Option<&'static [&'static str]>)>,
}

fn effects(pairs: Pairs) -> Vec<Effect> {
    pairs.iter().map(|(args, reply)| redis(args, reply)).collect()
}

const GA: &[&str] = &["GET", "a"];
const HELLO: &[&str] = &["HELLO", "3"];
const BASE: Case = Case {
    name: "",
    boot: &[],
    effects: &[],
    support: &[],
    answers: &[],
    steps: &[],
    divergence: None,
};
const CASES: &[Case] = &[
    Case {
        name: "duplicates match in recorded order",
        effects: &[(GA, "1"), (GA, "2")],
        steps: &[Start, Send(GA, Rec("1")), Send(GA, Rec("2")), Send(GA, Miss)],
        divergence: Some((GA, None)),
        ..BASE
    },
    Case {
        name: "answers override recorded",
        effects: &[(GA, "1")],
        answers: &[(GA, "ans")],
        steps: &[Start, Send(GA, Ans("ans")), Send(GA, Ans("ans"))],
        ..BASE
    },
    Case {
        name: "support is reusable in every phase",
        support: &[(HELLO, "hi")],
        steps: &[Send(HELLO, Rec("hi")), Start, Send(HELLO, Rec("hi")), Send(HELLO, Rec("hi"))],
        ..BASE
    },
    Case {
        name: "boot list before start, effects after",
        boot: &[(GA, "boot")],
        effects: &[(GA, "op")],
        steps: &[Send(GA, Rec("boot")), StartOther, Send(GA, Miss), Start, Send(GA, Rec("op"))],
        divergence: Some((GA, None)),
        ..BASE
    },
    Case {
        name: "expected is the first unused call of the protocol",
        effects: &[(GA, "1"), (&["SET", "x"], "OK")],
        steps: &[Start, Send(&["SET", "y"], Miss), Send(&["GET", "z"], Miss)],
        divergence: Some((&["SET", "y"], Some(GA))),
        ..BASE
    },
    Case {
        name: "a miss after the end is no divergence",
        steps: &[Start, End, Send(GA, Miss)],
        ..BASE
    },
];

#[test]
fn matching_and_divergence() {
    for case in CASES {
        let mut answers = BTreeMap::new();
        for (args, text) in case.answers {
            let answer = Answer::parse(Protocol::Redis, &json!(text)).unwrap();
            answers.insert(redis_call(args).key(), answer);
        }
        let cap = capture(effects(case.effects), effects(case.boot), effects(case.support));
        let id = cap.id.clone();
        let replayer = Replayer::new(cap, answers);
        for step in case.steps {
            match *step {
                Start => drop(replayer.start(op("op1"), request(), TraceLink::default())),
                StartOther => drop(replayer.start(op("health"), request(), TraceLink::default())),
                End => drop(replayer.end(op("op1"), outcome(500), Ticks::default())),
                Send(args, want) => {
                    let got = replayer.replay(&redis_call(args));
                    let want = match want {
                        Rec(text) => {
                            Some(Replayed::Recorded(Reply::Redis { wire: Body::Text(text.into()) }))
                        }
                        Ans(text) => {
                            Some(Replayed::Answer(Answer::Redis(RedisValue::Bulk(text.into()))))
                        }
                        Miss => None,
                    };
                    assert_eq!(got, want, "{}", case.name);
                }
            }
        }
        let got = serde_json::to_value(replayer.divergence()).unwrap();
        let want = case.divergence.map_or(Value::Null, |(actual, expected)| {
            let key = redis_call(actual).key();
            json!({
                "actual": {"key": key, "call": redis_call(actual)},
                "expected": expected.map(|e| json!({"key": redis_call(e).key(), "call": redis_call(e)})),
                "answer": format!("reproit {id} --answer {key} answer.json"),
            })
        });
        assert_eq!(got, want, "{}", case.name);
    }
}

#[test]
fn answer_files_parse_and_serve_by_protocol() {
    let http = http_call("http://pay/charge", &[], "{}");
    let pg_call = crate::common::pg("SELECT price FROM items WHERE id = $1", "1").call;
    let rows = Answer::Rows {
        columns: vec!["id".into()],
        types: vec![reproit_record::PgType::Int4],
        rows: vec![vec![Some("1".into())], vec![None]],
        command: "SELECT 2".into(),
    };
    let pg_error = Answer::PgError { code: "1".into(), message: "m".into() };
    let simple = Answer::Redis(RedisValue::Simple("OK".into()));
    let cases: Vec<(&str, Call, Value, Option<Answer>)> = vec![
        (
            "http object body is JSON text",
            http.clone(),
            json!({"status": 402, "body": {"ok": false}}),
            Some(Answer::Http {
                status: 402,
                headers: vec![],
                body: Body::Text("{\"ok\":false}".into()),
            }),
        ),
        ("http status out of range", http, json!({"status": 700}), None),
        ("pg rows", pg_call.clone(), json!({"columns": ["id"], "rows": [[1], [null]]}), Some(rows)),
        ("pg error", pg_call, json!({"error": {"code": "1", "message": "m"}}), Some(pg_error)),
        ("redis status", redis_call(&["SET", "k"]), json!({"status": "OK"}), Some(simple)),
        ("redis bad object", redis_call(&["GET", "k"]), json!({"nope": 1}), None),
    ];
    for (name, call, value, want) in cases {
        let parsed = Answer::parse(call.protocol(), &value).ok();
        assert_eq!(parsed, want, "{name}");
        let Some(answer) = parsed else { continue };
        let replayer = Replayer::new(
            capture(vec![], vec![], vec![]),
            BTreeMap::from([(call.key(), answer.clone())]),
        );
        assert_eq!(replayer.replay(&call), Some(Replayed::Answer(answer)), "{name}");
        assert!(replayer.divergence().is_none(), "{name}");
    }
}

#[tokio::test]
async fn ticks_go_to_the_capture_op_and_wait_end_sees_the_outcome() {
    let cap = capture(vec![], vec![], vec![]);
    let ticks = cap.ticks.clone();
    let replayer = Replayer::new(cap, BTreeMap::new());
    assert_eq!(replayer.wait_end(Duration::from_millis(20)).await, None);
    let cases = [("health", Ticks::default()), ("op1", ticks)];
    for (id, want) in cases {
        assert_eq!(
            replayer.start(op(id), request(), TraceLink::default()),
            EngineMsg::Ticks { ticks: want, payload: None },
            "{id}"
        );
    }
    let waiter = std::sync::Arc::clone(&replayer);
    let wait = tokio::spawn(async move { waiter.wait_end(Duration::from_secs(5)).await });
    assert_eq!(replayer.end(op("op1"), outcome(502), Ticks::default()), EngineMsg::Ok);
    assert_eq!(wait.await.unwrap(), Some(outcome(502)));
}

#[test]
fn a_job_capture_gives_its_payload_to_its_own_op_only() {
    let mut cap = capture(vec![], vec![], vec![]);
    cap.request.method = "JOB".to_owned();
    cap.request.target = "/charge".to_owned();
    cap.request.body = Body::from_bytes(br#"{"order":7}"#);
    assert_eq!(cap.job_name(), Some("charge"));
    let replayer = Replayer::new(cap, BTreeMap::new());
    let payload = |id| match replayer.start(op(id), request(), TraceLink::default()) {
        EngineMsg::Ticks { payload, .. } => payload,
        other => panic!("{other:?}"),
    };
    assert_eq!(payload("other"), None);
    assert_eq!(payload("op1"), Some(Body::from_bytes(br#"{"order":7}"#)));
}
