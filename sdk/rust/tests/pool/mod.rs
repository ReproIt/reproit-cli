//! Overlapping requests on a small pool. Each connection has one prepared statement that every op
//! reuses, and the app sends the hold in one write with the first statement of the op.

use std::{fs, thread};

use reproit_record::{Body, Call};
use serde_json::Value;

use super::{Flow, get_status, json_of, open_capture, sh};

/// With the handlers that do not wait, no call goes to another request and none is lost.
#[test]
fn a_shared_prepared_statement_keeps_each_call_with_its_request() {
    const WORKERS: i32 = 12;
    const ROUNDS: i32 = 10;
    let Some(mut flow) = Flow::new("pool") else { return };
    let config = flow.proj.join(".reproit/config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{text}\n[record]\ncooldown_secs = 0\n")).unwrap();
    let port = flow.record("-");
    thread::scope(|scope| {
        for worker in 0..WORKERS {
            scope.spawn(move || {
                for id in (0..ROUNDS).map(|round| ROUNDS * worker + round) {
                    let want = if id % 2 == 0 { 200 } else { 500 };
                    assert_eq!(get_status(port, &format!("/pool/{id}")), Some(want), "{id}");
                }
            });
        }
    });
    sh("kill", &["-TERM", &flow.rig.proxy.as_ref().unwrap().id().to_string()]);
    flow.end_record();
    let log = fs::read_to_string(flow.tmp.join("proxy.log")).unwrap();
    let stats = log.lines().find(|l| l.starts_with('{') && l.contains("\"record\"")).unwrap();
    let stats: Value = serde_json::from_str(stats).unwrap();
    let failed = WORKERS * ROUNDS / 2;
    assert_eq!(stats["record"]["captures"], failed, "{stats}");
    let dropped = stats["record"].as_object().unwrap().iter();
    for (name, count) in dropped.filter(|(name, _)| name.starts_with("dropped_")) {
        assert_eq!(*count, 0, "{name}: {stats}");
    }

    let bugs = json_of(&flow.run("-", &["bugs", "--json"]));
    let bugs = bugs["bugs"].as_array().unwrap();
    assert_eq!(bugs.len(), usize::try_from(failed).unwrap());
    for bug in bugs {
        let capture = open_capture(&flow.proj, bug["id"].as_str().unwrap());
        let id: i32 = capture.request.target.strip_prefix("/pool/").unwrap().parse().unwrap();
        let mut ran = Vec::new();
        for effect in &capture.effects {
            let Call::Postgres { steps } = &effect.call else { panic!("{capture:?}") };
            for step in steps.iter().filter(|step| step.execute) {
                let params = step.params.iter().flatten().map(|p: &Body| p.to_bytes().unwrap());
                ran.push(params.collect::<Vec<_>>());
            }
        }
        assert_eq!(ran, vec![vec![id.to_be_bytes().to_vec()]; 2], "{capture:?}");
    }
    // A replay is a fresh process, so it prepares the statement that the capture did not.
    for bug in bugs.iter().take(4) {
        let replay = json_of(&flow.run("-", &[bug["id"].as_str().unwrap(), "--json"]));
        let want = (&"still_fails".into(), &0.into());
        assert_eq!((&replay["result"], &replay["upstream_sockets"]), want, "{bug} {replay}");
    }
    fs::remove_dir_all(&flow.tmp).unwrap();
}
