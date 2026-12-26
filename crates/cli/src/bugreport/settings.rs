//! The structure of `.reproit/config.toml` without its texts.

use std::path::Path;

use serde_json::{Map, Value, json};
use toml::Table;

use crate::config::{Config, DIR, FILE};

pub const REDACTED: &str = "<redacted>";
/// The texts that are one of a few fixed words. A value that is not one of them does not parse.
const ENUMS: [&[&str]; 2] = [&["sink", "kind"], &["proxy", "postgres_tls"]];

/// The settings that the file sets, or `None` when it is not TOML.
pub fn read(root: &Path, errors: &mut Vec<String>) -> Option<Value> {
    let text = std::fs::read_to_string(root.join(DIR).join(FILE)).ok()?;
    match toml::from_str::<Table>(&text) {
        Ok(table) => Some(section(&table, &mut Vec::new())),
        Err(err) => {
            let before = err.span().and_then(|span| text.get(..span.start));
            let line = before.map_or(0, |before| before.matches('\n').count() + 1);
            errors.push(format!("config: TOML syntax error at line {line}"));
            None
        }
    }
}

fn section(table: &Table, path: &mut Vec<String>) -> Value {
    let (mut out, mut unknown) = (Map::new(), 0);
    for (name, value) in table {
        path.push(name.clone());
        let check = check(path, value);
        if check == Check::Unknown {
            unknown += 1;
        } else {
            let shown = match value {
                toml::Value::Table(table) => section(table, path),
                value => leaf(value, path, check == Check::Valid),
            };
            out.insert(name.clone(), shown);
        }
        path.pop();
    }
    if unknown > 0 {
        // A name that is no setting can be anything, such as a key pasted on the wrong line.
        out.insert("<unknown settings>".to_owned(), unknown.into());
    }
    Value::Object(out)
}

fn leaf(value: &toml::Value, path: &[String], valid: bool) -> Value {
    match value {
        toml::Value::Boolean(flag) if valid => json!(flag),
        toml::Value::Integer(number) if valid => json!(number),
        toml::Value::String(text) if valid && ENUMS.iter().any(|name| path == *name) => json!(text),
        toml::Value::Array(items) => vec![REDACTED; items.len()].into(),
        _ => REDACTED.into(),
    }
}

#[derive(PartialEq)]
enum Check {
    Valid,
    /// The name is a setting, but this value alone does not load.
    Invalid,
    Unknown,
}

/// Loads a config with only this setting, so that the list of settings has one home.
fn check(path: &[String], value: &toml::Value) -> Check {
    let value = match value {
        toml::Value::Table(_) => Table::new().into(),
        value => value.clone(),
    };
    let nested = path
        .iter()
        .rev()
        .fold(value, |inner, name| toml::Value::Table(Table::from_iter([(name.clone(), inner)])));
    match nested.try_into::<Config>() {
        Ok(_) => Check::Valid,
        Err(err) if err.message().starts_with("unknown field") => Check::Unknown,
        Err(_) => Check::Invalid,
    }
}
