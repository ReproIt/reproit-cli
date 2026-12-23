//! The `--answer` and `--answers` flags: where an answer comes from, and how the sources
//! become parsed answers. Every source is bounded, and `Answer::parse` stays the only judge of
//! the shape, so errors name the protocol.
//!
//! - `--answer <call_key> <file.json>`: the file holds the answer.
//! - `--answer <call_key> '<json>'`: the second argument is the answer when it is not an
//!   existing path and it starts with `{`, `[`, `"`, a digit, `-`, `true`, `false`, or `null`.
//! - `--answer <call_key>=<json>`: one argument, split at the first `=` (a call key has none).
//! - `--answers <map.json>`: a JSON object of call key to answer. May repeat.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Arg, ArgAction, ArgMatches, Args, Command, FromArgMatches};
use reproit_record::{Answer, CallKey};
use serde_json::Value;

/// The most bytes of one answer file, inline answer, or answer map (the body limit of a capture).
pub const MAX_ANSWER_BYTES: usize = 4 * 1024 * 1024;

const KEY_SHAPE: &str = "<pg|redis|http|mysql|mssql|mongo|nats|amqp|kafka>:<verb>:<12 hex>";

/// The answer flags as clap parses them. [`AnswerFlags::resolve`] checks and groups them. The
/// clap derive cannot group the values of each `--answer`, so the `Args` impl is by hand.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnswerFlags {
    /// The values of each `--answer`: one (`<call_key>=<json>`) or two (`<call_key> <file|json>`).
    pub answer: Vec<Vec<String>>,
    /// The `--answers` map files.
    pub answer_maps: Vec<PathBuf>,
}

impl FromArgMatches for AnswerFlags {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        let groups = matches.get_occurrences::<String>("answer").into_iter().flatten();
        let answer = groups.map(|group| group.cloned().collect()).collect();
        let maps = matches.get_many::<PathBuf>("answers").into_iter().flatten();
        Ok(Self { answer, answer_maps: maps.cloned().collect() })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

impl Args for AnswerFlags {
    fn augment_args(cmd: Command) -> Command {
        cmd.arg(
            Arg::new("answer")
                .long("answer")
                .num_args(1..=2)
                .allow_negative_numbers(true)
                .action(ArgAction::Append)
                .value_names(["CALL_KEY", "FILE_OR_JSON"])
                .help(
                    "Give the call with this key a reply: --answer <CALL_KEY> <FILE|JSON> or \
                     --answer '<CALL_KEY>=<JSON>'. Put it after the ID",
                ),
        )
        .arg(
            Arg::new("answers")
                .long("answers")
                .action(ArgAction::Append)
                .value_name("MAP.json")
                .value_parser(clap::value_parser!(PathBuf))
                .help("A JSON file {\"<call_key>\": <answer>, ...} that gives many calls a reply"),
        )
    }

    fn augment_args_for_update(cmd: Command) -> Command {
        Self::augment_args(cmd)
    }
}

/// Where the JSON of one answer is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Inline(String),
    File(PathBuf),
}

/// Validated answer sources, in the order given.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnswerArgs {
    pub pairs: Vec<(String, Source)>,
    pub maps: Vec<PathBuf>,
}

impl AnswerFlags {
    /// # Errors
    /// An `--answer` has one argument that is not `<call_key>=<json>`.
    pub fn resolve(&self) -> Result<AnswerArgs> {
        let mut pairs = Vec::new();
        for group in &self.answer {
            pairs.push(match group.as_slice() {
                [one] => split_inline(one)?,
                [key, second] => (key.clone(), classify(second)),
                _ => bail!("--answer takes <call_key> <file|json> or <call_key>=<json>"),
            });
        }
        Ok(AnswerArgs { pairs, maps: self.answer_maps.clone() })
    }
}

fn split_inline(arg: &str) -> Result<(String, Source)> {
    let split = arg.split_once('=').filter(|(key, _)| CallKey::try_from((*key).to_owned()).is_ok());
    let Some((key, json)) = split else {
        bail!(
            "--answer {arg:?} needs a call key and a reply: <call_key>=<json> or <call_key> <file>"
        )
    };
    Ok((key.to_owned(), Source::Inline(json.to_owned())))
}

/// An existing path is a file. Otherwise JSON-looking text is inline, and anything else is a
/// file, which then fails with "cannot read".
fn classify(second: &str) -> Source {
    if !Path::new(second).exists() && looks_like_json(second) {
        Source::Inline(second.to_owned())
    } else {
        Source::File(PathBuf::from(second))
    }
}

fn looks_like_json(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with(['{', '[', '"', '-'])
        || text.starts_with(|c: char| c.is_ascii_digit())
        || ["true", "false", "null"].iter().any(|word| text.starts_with(word))
}

fn ensure_size(len: usize, what: &str) -> Result<()> {
    if len > MAX_ANSWER_BYTES {
        bail!("{what} is over {MAX_ANSWER_BYTES} bytes");
    }
    Ok(())
}

fn read_bounded(path: &Path) -> Result<String> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("cannot read answer file {}", path.display()))?;
    let mut text = String::new();
    file.take(MAX_ANSWER_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("cannot read answer file {}", path.display()))?;
    ensure_size(text.len(), &format!("answer file {}", path.display()))?;
    Ok(text)
}

fn call_key(key: &str) -> Result<CallKey> {
    CallKey::try_from(key.to_owned())
        .map_err(|_| anyhow!("{key:?} is not a call key ({KEY_SHAPE})"))
}

fn insert(
    out: &mut BTreeMap<CallKey, Value>,
    key: &CallKey,
    value: Value,
    from: &str,
) -> Result<()> {
    Answer::parse(key.protocol(), &value)
        .with_context(|| format!("{from} is not an answer for {key}"))?;
    if out.insert(key.clone(), value).is_some() {
        bail!("call key {key} is given more than once (in {from} and an earlier source)");
    }
    Ok(())
}

/// Reads every source as the JSON that a capture stores in `answers`. Each value is checked to
/// parse as an answer for its key.
///
/// # Errors
/// A key is not valid or is given twice, a source is unreadable, over [`MAX_ANSWER_BYTES`], or
/// not JSON, or a value is not an answer for its key.
pub fn read_answers(args: &AnswerArgs) -> Result<BTreeMap<CallKey, Value>> {
    let mut out = BTreeMap::new();
    for (key, source) in &args.pairs {
        let key = call_key(key)?;
        let (text, from) = match source {
            Source::Inline(text) => {
                ensure_size(text.len(), &format!("the inline answer for {key}"))?;
                (text.clone(), "the inline answer".to_owned())
            }
            Source::File(path) => (read_bounded(path)?, path.display().to_string()),
        };
        let value: Value =
            serde_json::from_str(&text).with_context(|| format!("{from} for {key} is not JSON"))?;
        insert(&mut out, &key, value, &from)?;
    }
    for path in &args.maps {
        let from = path.display().to_string();
        let value: Value = serde_json::from_str(&read_bounded(path)?)
            .with_context(|| format!("{from} is not JSON"))?;
        let Value::Object(map) = value else {
            bail!("{from} must be a JSON object of call key to answer")
        };
        for (key, value) in map {
            insert(&mut out, &call_key(&key)?, value, &from)?;
        }
    }
    Ok(out)
}

/// As [`read_answers`], with each value parsed.
///
/// # Errors
/// As for [`read_answers`].
pub fn load_answers(args: &AnswerArgs) -> Result<BTreeMap<CallKey, Answer>> {
    let mut out = BTreeMap::new();
    for (key, value) in read_answers(args)? {
        let answer = Answer::parse(key.protocol(), &value)
            .with_context(|| format!("not an answer for {key}"))?;
        out.insert(key, answer);
    }
    Ok(out)
}
