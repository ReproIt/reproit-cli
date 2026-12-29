use std::collections::BTreeMap;
use std::time::Duration;

use reproit_engine::{Control, Replayer};
use reproit_proxy::{Attribution, Hub, Replayed};
use reproit_record::{
    Answer, Body, Call, Effect, EngineMsg, MssqlKind, PgStep, PgType, Protocol, RedisValue, Reply,
    Ticks, TraceLink, answer_template,
};
use serde_json::{Value, json};

use crate::common::{capture, http_call, op, outcome, pg, redis, redis_call, request};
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
        // The first call without a reply came before the replayed request.
        let first = case.steps.iter().find(|step| matches!(step, Start | Send(_, Miss)));
        let startup = matches!(first, Some(Send(..)));
        let want = case.divergence.map_or(Value::Null, |(actual, expected)| {
            let key = redis_call(actual).key();
            let template = answer_template(Protocol::Redis, redis_call(actual).is_write());
            json!({
                "actual": {"key": key, "call": redis_call(actual)},
                "expected": expected.map(|e| json!({"key": redis_call(e).key(), "call": redis_call(e)})),
                "startup": startup,
                "answer": format!("reproit {id} --answer {key} answer.json"),
                "answer_template": format!("reproit {id} --answer '{key}={template}'"),
            })
        });
        assert_eq!(got, want, "{}", case.name);
    }
}

/// A fresh replay process of a `SQLAlchemy` request opens and rolls back a transaction when it
/// connects. A plain BEGIN or ROLLBACK reuses its recorded reply, so the request keeps its own.
/// A COMMIT, a ROLLBACK TO, and other SQL do not reuse a reply. ROLLBACK, SAVEPOINT, and RELEASE
/// also get a reply when the capture has none.
#[test]
fn begin_and_rollback_reuse_their_recorded_reply() {
    let tx = |sql: &str| {
        let step =
            PgStep { sql: sql.to_owned(), params: vec![], execute: true, ..Default::default() };
        let call = Call::Postgres { steps: vec![step] };
        let reply = Reply::Postgres { wire: Body::Text(sql.to_owned()) };
        Effect::new(call, reply)
    };
    let sqls = ["BEGIN;", "ROLLBACK;", "COMMIT", "ROLLBACK TO SAVEPOINT s", "SELECT 1"];
    let effects: Vec<Effect> = sqls.iter().map(|sql| tx(sql)).collect();
    let replayer = Replayer::new(capture(effects.clone(), vec![], vec![]), BTreeMap::new());
    drop(replayer.start(op("op1"), request(), TraceLink::default()));
    for effect in &effects {
        assert_eq!(replayer.replay(&effect.call), Some(Replayed::Recorded(effect.reply.clone())));
    }
    for (effect, again) in effects.iter().zip([true, true, false, false, false]) {
        let want = again.then(|| Replayed::Recorded(effect.reply.clone()));
        assert_eq!(replayer.replay(&effect.call), want, "{:?}", effect.call);
    }

    let replayer = Replayer::new(capture(vec![], vec![], vec![]), BTreeMap::new());
    drop(replayer.start(op("op1"), request(), TraceLink::default()));
    let made_up =
        [("ROLLBACK", "ROLLBACK"), ("SAVEPOINT \"_pg3_1\"", "SAVEPOINT"), ("RELEASE s", "RELEASE")];
    for (sql, command) in made_up {
        let (columns, types, rows) = (vec![], vec![], vec![]);
        let want = Answer::Rows { columns, types, rows, command: command.to_owned() };
        assert_eq!(replayer.replay(&tx(sql).call), Some(Replayed::Answer(want)), "{sql}");
    }
    assert!(replayer.divergence().is_none());
    for sql in ["BEGIN", "COMMIT", "ROLLBACK TO s", "ROLLBACK; SELECT 1"] {
        assert_eq!(replayer.replay(&tx(sql).call), None, "{sql}");
    }
}

/// A named statement that the recorded connection had prepared has no Parse. A process that parses
/// it again gets the recorded reply, to which the proxy adds a `ParseComplete`.
#[test]
fn a_parsed_statement_takes_the_reply_of_its_prepared_form() {
    let effect = crate::common::pg("SELECT $1", "7");
    let Call::Postgres { steps: run } = effect.call.clone() else { panic!("not postgres") };
    let parse = |sql: &str| {
        let step = PgStep { sql: sql.into(), params: vec![], execute: false, ..Default::default() };
        Call::Postgres { steps: [vec![step], run.clone()].concat() }
    };
    let replayer = Replayer::new(capture(vec![effect], vec![], vec![]), BTreeMap::new());
    drop(replayer.start(op("op1"), request(), TraceLink::default()));
    assert_eq!(replayer.replay(&parse("SELECT 2")), None, "another statement");
    let wire = Body::from_bytes(b"Z");
    let want = Some(Replayed::Recorded(Reply::Postgres { wire }));
    assert_eq!(replayer.replay(&parse("SELECT $1")), want);
    assert_eq!(replayer.replay(&parse("SELECT $1")), None, "each recorded call serves one call");
}

/// The recorded connection had prepared one statement of a batch and not the other. The values
/// must still be equal.
#[test]
fn a_parsed_batch_takes_the_reply_of_its_prepared_form() {
    let step = |sql: &str, param: Option<&str>| PgStep {
        sql: sql.into(),
        params: param.map(|text| Some(Body::Text(text.into()))).into_iter().collect(),
        execute: param.is_some(),
        ..Default::default()
    };
    let batch = |steps: Vec<PgStep>| Call::Postgres { steps };
    let reply = Reply::Postgres { wire: Body::from_bytes(b"Z") };
    let recorded =
        batch(vec![step("A $1", Some("7")), step("B $1", None), step("B $1", Some("7"))]);
    let effect = Effect::new(recorded, reply.clone());
    let replayer = Replayer::new(capture(vec![effect], vec![], vec![]), BTreeMap::new());
    drop(replayer.start(op("op1"), request(), TraceLink::default()));
    let fresh = |param| {
        let [a, b] = ["A $1", "B $1"].map(|sql| [step(sql, None), step(sql, Some(param))]);
        replayer.replay(&batch([a, b].concat()))
    };
    assert_eq!(fresh("8"), None, "another value");
    assert_eq!(fresh("7"), Some(Replayed::Recorded(reply)));
}

/// ioredis sends a `defineCommand` script as `EVAL` first on each connection, then as `EVALSHA`.
/// A warm recorded connection holds the second form, and a fresh replay process sends the first.
#[test]
fn eval_takes_the_reply_of_the_recorded_evalsha() {
    const SHA: &str = "e0e1f9fabfc9d4800c877a703b823ac0578ff8db"; // Of `return 1`.
    let effects = vec![
        redis(&["evalsha", SHA, "1", "k:7"], "-NOSCRIPT No matching script.\r\n"),
        redis(&["evalsha", SHA, "1", "k:8"], ":8\r\n"),
        redis(&["evalsha", SHA, "1", "k:7"], ":7\r\n"),
    ];
    let replayer = Replayer::new(capture(effects, vec![], vec![]), BTreeMap::new());
    drop(replayer.start(op("op1"), request(), TraceLink::default()));
    let eval = |script, key| replayer.replay(&redis_call(&["eval", script, "1", key]));
    let want = Reply::Redis { wire: Body::Text(":7\r\n".into()) };
    assert_eq!(eval("return 1", "k:7"), Some(Replayed::Recorded(want)));
    assert!(replayer.divergence().is_none());
    assert_eq!(eval("return 1", "k:7"), None, "each recorded call serves one call");
    assert_eq!(eval("return 2", "k:8"), None, "another script");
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
                trailers: vec![],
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
    for (id, want) in [("health", Ticks::default()), ("op1", ticks)] {
        assert_eq!(
            replayer.start(op(id), request(), TraceLink::default()),
            EngineMsg::Ticks { ticks: want, payload: None, metadata: vec![] },
            "{id}"
        );
    }
    let waiter = std::sync::Arc::clone(&replayer);
    let wait = tokio::spawn(async move { waiter.wait_end(Duration::from_secs(5)).await });
    assert_eq!(replayer.end(op("op1"), outcome(502), Ticks::default()), EngineMsg::OK);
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

/// asyncpg prepares a statement for a cursor (Parse, Describe) and binds it in a round trip of its
/// own. Both have one call key. With the Bind reply for the Parse, the driver waits without end.
#[tokio::test]
async fn a_bind_and_a_parse_of_one_statement_keep_their_own_replies() {
    let store = crate::common::local_store("trips");
    let recorder = crate::common::recorder_over(&store);
    let trip = |messages: &str, sql: &str, reply: &str| {
        let messages = messages.to_owned();
        let step = PgStep { sql: sql.into(), messages, ..PgStep::default() };
        let wire = Body::Text(reply.to_owned());
        Effect::new(Call::Postgres { steps: vec![step] }, Reply::Postgres { wire })
    };
    let trips = [trip("PD", "S", "parsed"), trip("B", "S", "bound"), trip("P", "S", "bare")];
    for effect in trips.clone() {
        recorder.record(Attribution::Dropped, effect, true);
    }
    crate::common::fail(&recorder, "a", 500, None);
    recorder.flush().await;
    let kept = store.load(&store.list().await.unwrap()[0]).await.unwrap().support;
    assert_eq!(kept.len(), 3, "{kept:?}");
    // A capture from before the messages were recorded still serves any of them.
    let old = trip("", "OLD", "old");
    let support = [kept, vec![old.clone()]].concat();
    let replayer = Replayer::new(capture(vec![], vec![], support), [].into());
    for effect in trips {
        assert_eq!(replayer.replay(&effect.call), Some(Replayed::Recorded(effect.reply)));
    }
    let new = trip("PD", "OLD", "").call;
    assert_eq!(replayer.replay(&new), Some(Replayed::Recorded(old.reply)));
    // Never the reply to other messages: replay reports a divergence and does not hang the app.
    assert_eq!(replayer.replay(&trip("BD", "S", "").call), None);
}

/// Record keeps a `SET` that can hold a request value with its own op, so a capture can miss one
/// that a pool hook sent for an earlier request. The fresh replay process sends it again.
#[test]
fn a_set_that_the_capture_does_not_have_gets_a_made_up_reply() {
    let tx = |sql: &str| {
        let step = PgStep { sql: sql.to_owned(), execute: true, ..PgStep::default() };
        let reply = Reply::Postgres { wire: Body::Text("Z".to_owned()) };
        Effect::new(Call::Postgres { steps: vec![step] }, reply)
    };
    let effects = vec![tx("SET app.user_id = '7'")];
    let replayer = Replayer::new(capture(effects, vec![], vec![]), BTreeMap::new());
    drop(replayer.start(op("op1"), request(), TraceLink::default()));
    let rows = |columns: &[&str], rows: &[&str], command: &str| {
        Some(Replayed::Answer(Answer::Rows {
            columns: columns.iter().map(|&name| name.to_owned()).collect(),
            types: columns.iter().map(|_| PgType::Text).collect(),
            rows: rows.iter().map(|&value| vec![Some(value.to_owned())]).collect(),
            command: command.to_owned(),
        }))
    };
    let set = rows(&[], &[], "SET");
    assert_eq!(replayer.replay(&tx("SET search_path TO shop, public").call), set);
    let schema = rows(&["current_schema"], &["shop"], "SELECT 1");
    assert_eq!(replayer.replay(&tx("select current_schema()").call), schema);
    let config = rows(&["set_config"], &["7"], "SELECT 1");
    let call = pg("SELECT set_config('app.tenant', $1, false)", "7").call;
    assert_eq!(replayer.replay(&call), config);
    let mysql =
        Call::Mysql { sql: "SET @tenant = 'shop'".to_owned(), params: vec![], execute: true };
    let ok = Answer::MysqlOk { affected_rows: 0, last_insert_id: 0 };
    assert_eq!(replayer.replay(&mysql), Some(Replayed::Answer(ok)));
    assert!(replayer.divergence().is_none());

    // The op itself sets this name, so another value is a change of the app.
    assert_eq!(replayer.replay(&tx("SET app.user_id = '8'").call), None);
    assert!(replayer.divergence().is_some());
}

/// The name of the setting is in a parameter here, as in the setup of Prisma, and it is a tenant.
#[test]
fn a_tenant_in_the_parameters_of_set_config_diverges_when_it_changes() {
    let set = |tenant: &str| {
        let params = ["app.tenant", tenant].map(|text| Some(Body::Text(text.to_owned())));
        let sql = "SELECT set_config($1, $2, false)".to_owned();
        let step = PgStep { sql, params: params.into(), execute: true, ..PgStep::default() };
        let reply = Reply::Postgres { wire: Body::Text("Z".to_owned()) };
        Effect::new(Call::Postgres { steps: vec![step] }, reply)
    };
    let recorded = set("shop");
    let effects = vec![recorded.clone()];
    let replayer = Replayer::new(capture(effects, vec![], vec![]), BTreeMap::new());
    drop(replayer.start(op("op1"), request(), TraceLink::default()));
    let same = replayer.replay(&recorded.call);
    assert_eq!(same, Some(Replayed::Recorded(recorded.reply)));
    assert_eq!(replayer.replay(&set("other").call), None);
    assert!(replayer.divergence().is_some());
}

/// The recorded connection can be too fresh for its pool to check it. A replay process that
/// checks its own still gets a reply, and no other SQL does.
#[test]
fn a_jdbc_pool_ping_that_record_did_not_see_is_answered() {
    let batch = |sql: &str| Call::Mssql {
        kind: MssqlKind::Batch,
        sql: sql.to_owned(),
        params: vec![],
        declared: String::new(),
    };
    let replayer = Replayer::new(capture(vec![], vec![], vec![]), BTreeMap::new());
    drop(replayer.start(op("op1"), request(), TraceLink::default()));
    for _ in 0..2 {
        assert!(matches!(replayer.replay(&batch("SELECT 1")), Some(Replayed::Answer(_))));
    }
    assert!(replayer.divergence().is_none());
    assert_eq!(replayer.replay(&batch("SELECT 2")), None);

    // A `SELECT 1` that the request ran has its own recorded reply.
    let reply = Reply::Mssql { wire: Body::Text("recorded".to_owned()) };
    let effect = Effect::new(batch("SELECT 1"), reply.clone());
    let replayer = Replayer::new(capture(vec![effect], vec![], vec![]), BTreeMap::new());
    drop(replayer.start(op("op1"), request(), TraceLink::default()));
    assert_eq!(replayer.replay(&batch("SELECT 1")), Some(Replayed::Recorded(reply)));
}
