//! Replay of a capture whose request lost a secret that its database replies still hold.

use std::collections::BTreeMap;
use std::sync::Arc;

use reproit_engine::{Control, Redactor, Replayer};
use reproit_proxy::Hub;
use reproit_record::{Answer, Body, CallKey, Capture, TraceLink};

use crate::common::{capture, pg, redis, redis_call};

const SECRET: &str = "session-value-1";

fn started(cap: &Capture, answers: BTreeMap<CallKey, Answer>) -> Arc<Replayer> {
    let replayer = Replayer::new(cap.clone(), answers);
    replayer.start(cap.op_id.clone(), cap.request.clone(), TraceLink::default());
    replayer
}

/// The request held `SECRET`, a cache reply has it, and the app sent it to Postgres.
fn redacted() -> Capture {
    let reply = format!("${}\r\n{SECRET}\r\n", SECRET.len());
    let mut cap = capture(
        vec![redis(&["GET", "s"], &reply), pg("SELECT id FROM s WHERE v = $1", SECRET)],
        vec![],
        vec![],
    );
    cap.request.body = Body::Text(format!(r#"{{"token":"{SECRET}"}}"#));
    Redactor::new(&[], &[]).redact(&mut cap);
    cap
}

#[tokio::test]
async fn a_secret_from_a_reply_and_its_placeholder_find_the_same_call() {
    let cap = redacted();
    let body = cap.request.body.as_text().unwrap();
    let token = body[body.find("tok_").unwrap()..][..20].to_owned();
    for sent in [SECRET, &token] {
        let replayer = started(&cap, BTreeMap::new());
        assert!(replayer.replay(&redis_call(&["GET", "s"])).is_some());
        assert!(replayer.replay(&pg("SELECT id FROM s WHERE v = $1", sent).call).is_some());
        assert!(replayer.divergence().is_none(), "{:?}", replayer.divergence());
    }
    let replayer = started(&cap, BTreeMap::new());
    assert!(replayer.replay(&pg("SELECT 1", SECRET).call).is_none());
    let shown = serde_json::to_string(&replayer.divergence().unwrap()).unwrap();
    assert!(shown.contains(&token) && !shown.contains(SECRET), "{shown}");
}

/// `show` prints the recorded keys, and a user copies one of them to `--answer`.
#[tokio::test]
async fn an_answer_takes_the_recorded_key_and_the_live_one() {
    // The comparison also changes the text of this call, and with it the key.
    let mut cap = redacted();
    cap.kept_secrets.insert("SELECT".to_owned(), "tok_0123456789abcdef".to_owned());
    let recorded = cap.effects[1].key.clone();
    let live = pg("SELECT id FROM s WHERE v = $1", SECRET).call;
    let replayer = started(&cap, BTreeMap::new());
    assert!(replayer.replay(&live).is_some());
    let unused: Vec<_> = replayer.unused_effects().into_iter().map(|call| call.key).collect();
    assert_eq!(unused, [cap.effects[0].key.clone()]);

    let answer = Answer::Rows {
        columns: vec![],
        types: vec![],
        rows: vec![],
        command: "SELECT 0".to_owned(),
    };
    let replayer = started(&cap, [(recorded, answer)].into());
    assert!(replayer.replay(&live).is_some());
    assert_eq!(replayer.unmatched_answers(), []);
}
