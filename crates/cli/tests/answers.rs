//! The forms of `--answer` and `--answers`: parsing, sources, and their errors.

use std::path::Path;

use reproit_cli::answers::{AnswerArgs, MAX_ANSWER_BYTES, Source, read_answers};
use reproit_cli::cli::{Command, Invocation, parse};
use serde_json::{Value, json};

mod common;
use common::args;

const ID: &str = "f-1797166492921-18bb0d50";
const PG: &str = "pg:query:abc123abc123";
const REDIS: &str = "redis:get:0b1c2d3e4f5a";

fn replay_answers(list: &[&str]) -> Result<AnswerArgs, clap::Error> {
    match parse(&args(&[&[ID][..], list].concat()))? {
        Invocation::Replay { answers, .. } => Ok(answers),
        other @ (Invocation::Command(_) | Invocation::File { .. }) => panic!("{other:?}"),
    }
}

fn read(list: &[&str]) -> anyhow::Result<std::collections::BTreeMap<String, Value>> {
    let args = replay_answers(list).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(read_answers(&args)?.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn write(dir: &Path, name: &str, text: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path.display().to_string()
}

#[test]
fn inline_equals_form_splits_at_the_first_equals() {
    let got = read(&["--answer", &format!("{PG}={{\"columns\":[\"a=b\"],\"rows\":[[1]]}}")]);
    assert_eq!(got.unwrap()[PG], json!({"columns": ["a=b"], "rows": [[1]]}));
    // The key part must be a call key, so `=` inside a bare value is not a split.
    for bad in ["x=1", "pg:query:zz=1", PG, "=1"] {
        assert!(replay_answers(&["--answer", bad]).is_err(), "{bad}");
    }
}

#[test]
fn inline_second_argument_and_file_path_rule() {
    let tmp = tempfile::tempdir().unwrap();
    let file = write(tmp.path(), "a.json", r#"{"columns":["id"],"rows":[[7]]}"#);
    let args = replay_answers(&["--answer", PG, &file]).unwrap();
    assert!(matches!(args.pairs[0].1, Source::File(_)));
    let got = read(&["--answer", PG, &file]).unwrap();
    assert_eq!(got[PG]["rows"], json!([[7]]));
    // Inline starts: { [ " digit - true false null.
    for (text, want) in [
        (r#"{"columns":[],"rows":[]}"#, None),
        ("1", Some(json!(1))),
        ("-2", Some(json!(-2))),
        (r#""OK""#, Some(json!("OK"))),
        ("null", Some(Value::Null)),
        ("true", Some(json!(true))),
        ("[\"a\"]", Some(json!(["a"]))),
    ] {
        let key = if want.is_some() { REDIS } else { PG };
        let got = read(&["--answer", key, text]).unwrap();
        assert_eq!(got[key], want.unwrap_or_else(|| serde_json::from_str(text).unwrap()));
    }
    // An existing file wins over JSON-looking text, and other text is a file that is missing.
    let named = write(tmp.path(), "1", r#"{"status":200}"#);
    assert_eq!(read(&["--answer", "http:get:abc123abc123", &named]).unwrap().len(), 1);
    let err = read(&["--answer", PG, "nothere.json"]).unwrap_err();
    assert!(format!("{err:#}").contains("cannot read answer file"), "{err:#}");
}

#[test]
fn answers_map_combines_with_answer_and_repeats() {
    let tmp = tempfile::tempdir().unwrap();
    let one = write(tmp.path(), "m1.json", &format!("{{\"{PG}\":{{\"columns\":[\"id\"]}}}}"));
    let two = write(tmp.path(), "m2.json", &format!("{{\"{REDIS}\":5}}"));
    let got =
        read(&["--answers", &one, "--answers", &two, "--answer", "http:get:abc123abc123=null"]);
    // The HTTP answer is `null`, which is not an HTTP answer, so the shape error names the key.
    let err = format!("{:#}", got.unwrap_err());
    assert!(err.contains("http:get:abc123abc123"), "{err}");
    let got = read(&[
        "--answers",
        &one,
        "--answers",
        &two,
        "--answer",
        "nats:pub:abc123abc123={\"ack\":true}",
    ]);
    assert_eq!(got.unwrap().len(), 3);
}

#[test]
fn duplicate_keys_across_sources_are_an_error_naming_the_key() {
    let tmp = tempfile::tempdir().unwrap();
    let map = write(tmp.path(), "m.json", &format!("{{\"{REDIS}\":1}}"));
    let dup = [
        vec!["--answers", &map, "--answer", REDIS, "2"],
        vec!["--answer", "redis:get:0b1c2d3e4f5a=1", "--answer", REDIS, "2"],
        vec!["--answers", &map, "--answers", &map],
    ];
    for list in dup {
        let err = format!("{:#}", read(&list).unwrap_err());
        assert!(err.contains(REDIS) && err.contains("more than once"), "{err}");
    }
}

#[test]
fn bad_json_wrong_shape_and_bad_map_are_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let err = format!("{:#}", read(&["--answer", &format!("{PG}={{nope")]).unwrap_err());
    assert!(err.contains("is not JSON") && err.contains(PG), "{err}");
    let err = format!("{:#}", read(&["--answer", &format!("{PG}={{\"rows\":[]}}")]).unwrap_err());
    assert!(err.contains(PG), "{err}");
    let list = write(tmp.path(), "list.json", "[1]");
    let err = format!("{:#}", read(&["--answers", &list]).unwrap_err());
    assert!(err.contains("JSON object"), "{err}");
    let badkey = write(tmp.path(), "k.json", r#"{"nope": 1}"#);
    let err = format!("{:#}", read(&["--answers", &badkey]).unwrap_err());
    assert!(err.contains("not a call key"), "{err}");
}

#[test]
fn oversize_sources_are_refused_at_the_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let pad = |n: usize| format!("\"{}\"", "a".repeat(n - 2));
    let ok = pad(MAX_ANSWER_BYTES);
    let file = write(tmp.path(), "ok.json", &ok);
    assert!(read(&["--answer", REDIS, &file]).is_ok());
    assert!(read(&["--answer", &format!("{REDIS}={ok}")]).is_ok());
    let big = pad(MAX_ANSWER_BYTES + 1);
    let file = write(tmp.path(), "big.json", &big);
    for list in [vec!["--answer", REDIS, &file], vec!["--answers", &file]] {
        let err = format!("{:#}", read(&list).unwrap_err());
        assert!(err.contains("bytes"), "{err}");
    }
    let err = read(&["--answer", &format!("{REDIS}={big}")]).unwrap_err();
    assert!(format!("{err:#}").contains("is over"), "{err:#}");
}

#[test]
fn every_command_with_answer_takes_the_new_forms() {
    for sub in [&["check"][..], &["trace", "t1"], &["keep", ID], &["keep", "--update", ID]] {
        let inline = format!("{REDIS}=1");
        let list = [sub, &["--answer", &inline, "--answers", "m.json"]].concat();
        let Invocation::Command(
            Command::Check { answer, .. }
            | Command::Trace { answer, .. }
            | Command::Keep { answer, .. },
        ) = parse(&args(&list)).unwrap()
        else {
            panic!("{sub:?}")
        };
        let resolved = answer.resolve().unwrap();
        assert_eq!((resolved.pairs.len(), resolved.maps.len()), (1, 1), "{sub:?}");
        let lone = [sub, &["--answer", REDIS]].concat();
        assert!(parse(&args(&lone)).is_err(), "{sub:?}");
    }
}
