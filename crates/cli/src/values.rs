//! `--value <name>=<json>`: replay gives each `record_value(name, f)` read this JSON value in
//! place of the recorded one, so real captures can run offline with a feature flag or a config
//! value flipped before it is flipped in production.

use std::collections::BTreeMap;

use anyhow::{Result, bail, ensure};
use reproit_record::{Capture, is_value_name};
use serde_json::Value;

use crate::proof;

/// Override values by name.
pub type Overrides = BTreeMap<String, Value>;

/// The reads of a name that get the override. The shims serve the recorded list in order and
/// call the real `f` past its end, so the list must be longer than any read count of one op.
const READS: usize = 256;
/// The bytes of all override copies in one op. Replay sends the ticks on one control line of at
/// most 8 MiB, so half of it is left for the recorded ticks.
const MAX_OVERRIDE_BYTES: usize = 4 * 1024 * 1024;

/// Parses one `name=json` argument.
///
/// # Errors
/// There is no `=`, the name is not a value name, or the rest is not JSON.
pub fn parse(arg: &str) -> Result<(String, Value), String> {
    let (name, json) =
        arg.split_once('=').ok_or("expected <name>=<json>, e.g. opt_enabled=false")?;
    check_name(name)?;
    let value = serde_json::from_str(json)
        .map_err(|err| format!("{json:?} is not JSON ({err}); quote a string as '\"text\"'"))?;
    Ok((name.to_owned(), value))
}

/// The same rule as the engine has for recorded names, so an override can name any read.
fn check_name(name: &str) -> Result<(), String> {
    if !is_value_name(name) || [proof::PROOF, proof::BASIS].contains(&name) {
        return Err(format!(
            "{name:?} is not a value name (1 to 256 bytes, no control characters)"
        ));
    }
    Ok(())
}

/// The parsed arguments (or the MCP `values` object) as one map.
///
/// # Errors
/// A name is not a value name or is given twice.
pub fn collect(pairs: impl IntoIterator<Item = (String, Value)>) -> Result<Overrides> {
    let mut overrides = Overrides::new();
    for (name, value) in pairs {
        check_name(&name).map_err(anyhow::Error::msg)?;
        ensure!(overrides.insert(name.clone(), value).is_none(), "--value {name} is given twice");
    }
    Ok(overrides)
}

/// Replaces the recorded reads of each overridden name, and adds the names that were never read.
///
/// # Errors
/// The copies would not fit in the control line.
pub fn apply(capture: &mut Capture, overrides: &Overrides) -> Result<()> {
    proof::note_override(capture, overrides.keys());
    let ticks = &mut capture.ticks;
    let mut total = 0;
    for (name, value) in overrides {
        let reads = ticks.values.get(name).map_or(0, Vec::len).max(READS);
        total += reads * serde_json::to_vec(value)?.len();
        if total > MAX_OVERRIDE_BYTES {
            bail!("the --value overrides are too large ({READS} copies each, at most 4 MiB)");
        }
        ticks.values.insert(name.clone(), vec![value.clone(); reads]);
    }
    Ok(())
}
