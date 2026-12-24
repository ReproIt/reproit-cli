//! The timezone of the app. Record mode keeps the one of the capture host, and replay gives it
//! back in `TZ`, so that a driver writes a timestamp parameter with the recorded offset.

use reproit_record::{Capture, is_timezone, offset_only_change};
use serde_json::Value;

/// The timezone that an app started by this process gets.
#[must_use]
pub fn host() -> Option<String> {
    let env = std::env::var("TZ").ok();
    resolve(env.as_deref(), iana_time_zone::get_timezone().ok(), || {
        std::fs::read("/etc/localtime").ok()
    })
}

/// `TZ`, else the IANA name from the OS, else the POSIX rule at the end of `/etc/localtime`,
/// which an image can hold as a plain copy with no name. Unix without that file runs in UTC.
#[must_use]
pub fn resolve(
    env: Option<&str>,
    os: Option<String>,
    localtime: impl FnOnce() -> Option<Vec<u8>>,
) -> Option<String> {
    let env = env.map(|tz| tz.trim_start_matches(':')).map(|tz| match tz.split_once("zoneinfo/") {
        Some((_, name)) => name,
        None if tz.is_empty() => "UTC",
        None => tz,
    });
    if let Some(tz) = env.filter(|tz| is_timezone(tz)) {
        return Some(tz.to_owned());
    }
    os.filter(|tz| is_timezone(tz)).or_else(|| {
        let Some(file) = localtime() else { return cfg!(unix).then(|| "UTC".to_owned()) };
        let rule = file.strip_suffix(b"\n")?.rsplit(|b| *b == b'\n').next()?;
        std::str::from_utf8(rule).ok().filter(|tz| is_timezone(tz)).map(str::to_owned)
    })
}

/// The `TZ` for a replay of a capture from `recorded`. The recorded timezone wins over a `TZ` in
/// the shell. Nothing is set when the app gets that timezone anyway, because some Windows
/// runtimes cannot read an IANA name in `TZ`.
#[must_use]
pub fn replay_env(recorded: Option<&str>) -> Option<(String, String)> {
    let recorded = recorded.filter(|tz| host().as_deref() != Some(*tz))?;
    Some(("TZ".to_owned(), recorded.to_owned()))
}

/// Adds a `hint` to the divergence of a capture that names no timezone, when the calls differ
/// only in the UTC offset of a timestamp. The code did not change then.
#[must_use]
pub fn with_hint(mut diverged: Value, capture: &Capture) -> Value {
    let offset = offset_only_change(&diverged["expected"]["call"], &diverged["actual"]["call"]);
    let Some(offset) = offset.filter(|_| capture.timezone.is_none()) else { return diverged };
    let tz = if offset.is_utc() { "UTC" } else { "<timezone of the capture host>" };
    let run = if cfg!(windows) {
        format!("$env:TZ='{tz}'; reproit {}", capture.id)
    } else {
        format!("TZ={tz} reproit {}", capture.id)
    };
    diverged["hint"] = format!(
        "the calls differ only in the UTC offset of a timestamp (recorded with {offset}), and \
         this capture does not name its timezone. Run: {run}"
    )
    .into();
    diverged
}
