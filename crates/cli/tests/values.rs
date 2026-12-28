//! `--value <name>=<json>`: parsing, and the reads that replay gives the app.

use reproit_cli::cli::{Command, Invocation, parse};
use reproit_cli::values::{self, Overrides};
use serde_json::{Value, json};

mod common;
use common::args;

#[test]
fn parses_name_and_json() {
    assert_eq!(values::parse("opt_enabled=false").unwrap(), ("opt_enabled".into(), json!(false)));
    let (name, value) = values::parse(r#"limits={"max": 3, "a=b": "c"}"#).unwrap();
    assert_eq!((name.as_str(), value), ("limits", json!({"max": 3, "a=b": "c"})));
    for bad in ["opt_enabled", "=1", "flag=on", "a\u{7}b=1", &format!("{}=1", "n".repeat(257))] {
        assert!(values::parse(bad).is_err(), "{bad:?}");
    }
    assert!(values::collect([("a".into(), json!(1)), ("a".into(), json!(2))]).is_err());
    assert!(values::collect([(String::new(), json!(1))]).is_err());
}

#[test]
fn replay_check_and_trace_take_values() {
    let want = vec![("opt_enabled".to_owned(), json!(false)), ("tier".to_owned(), json!("pro"))];
    let flags = ["--value", "opt_enabled=false", "--value", r#"tier="pro""#];
    let id = "f-1797166492921-18bb0d50";
    // `--debug` takes the other replay flags, and a command after `--` only with it.
    let debug = ["--answer", "pg:select:3fa2c4e1b0d9", "a.json", "--debug", "--", "node", "s.js"];
    match parse(&args(&[&[id][..], &flags, &debug].concat())).unwrap() {
        Invocation::Replay { values, answers, debug, .. } => {
            let argv = Some(vec!["node".to_owned(), "s.js".to_owned()]);
            assert_eq!((values, answers.pairs.len(), debug), (want.clone(), 1, argv));
        }
        other @ (Invocation::Command(_) | Invocation::File { .. }) => panic!("{other:?}"),
    }
    assert!(parse(&args(&[id, "--", "node", "s.js"])).is_err());
    for sub in [&["check"][..], &["trace", "t1"]] {
        let Invocation::Command(Command::Check { values, .. } | Command::Trace { values, .. }) =
            parse(&args(&[sub, &flags].concat())).unwrap()
        else {
            panic!("{sub:?}")
        };
        assert_eq!(values, want, "{sub:?}");
    }
    assert!(parse(&args(&["check", "--value", "opt_enabled"])).is_err());
}

#[test]
fn every_read_gets_the_override() {
    let mut capture = common::failed_capture(1, None);
    let ticks = &mut capture.ticks;
    ticks.values.insert("opt_enabled".into(), vec![json!(true); 300]);
    ticks.values.insert("other".into(), vec![json!(1)]);
    let overrides: Overrides =
        [("opt_enabled".into(), json!(false)), ("new_flag".into(), json!("on"))].into();
    values::apply(&mut capture, &overrides).unwrap();
    let ticks = &capture.ticks;
    // A recorded list keeps its length, a short or missing one gets a bounded run of reads.
    assert_eq!(ticks.values["opt_enabled"], vec![json!(false); 300]);
    assert_eq!(ticks.values["new_flag"], vec![json!("on"); 256]);
    assert_eq!(ticks.values["other"], vec![json!(1)]);
}

#[test]
fn refuses_overrides_over_the_control_line_budget() {
    let big: Overrides = [("blob".into(), Value::String("x".repeat(20_000)))].into();
    let err = values::apply(&mut common::failed_capture(1, None), &big).unwrap_err();
    assert!(err.to_string().contains("too large"), "{err}");
}
