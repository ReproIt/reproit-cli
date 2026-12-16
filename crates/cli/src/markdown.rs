//! `reproit check --markdown`: a GitHub step summary of the check results. It reads the same
//! JSON that `--json` prints, which holds only masked values.

use std::fmt::Write;

use serde_json::Value;

use crate::behavior::Behavior;

/// The summary. `results` are the JSON of each check, as in `reproit check --json`.
#[must_use]
pub fn summary(results: &[Value]) -> String {
    let count = |names: &[&str]| {
        let is = |r: &&Value| names.contains(&r["result"].as_str().unwrap_or_default());
        results.iter().filter(is).count()
    };
    let flows_of =
        |success: bool| results.iter().filter(|r| (r["kind"] == "success") == success).count();
    let sockets: u64 = results.iter().filter_map(|r| r["upstream_sockets"].as_u64()).sum();
    let (pass, fail) =
        (count(&["pass", "fixed", "not_called"]), count(&["still_fails", "regression"]));
    let (diverged, errors) = (count(&["diverged"]), count(&["error"]));
    let mut out = format!(
        "## Repro It: {}\n\nVerified {} bug checks, {} success flows. upstream_sockets: {sockets}\n\n\
         | pass | regression | diverged | error |\n|---:|---:|---:|---:|\n| {pass} | {fail} | \
         {diverged} | {errors} |\n",
        if pass == results.len() { "all checks pass" } else { "checks failed" },
        flows_of(false),
        flows_of(true),
    );
    for result in results.iter().filter(|r| r["result"] != "pass" && r["result"] != "fixed") {
        if result["result"] == "not_called" {
            continue;
        }
        let id = result["name"].as_str().or(result["id"].as_str()).unwrap_or("?");
        let body = details(result).join("\n").replace("```", "'''");
        let verdict = result["result"].as_str().unwrap_or("?");
        let _ = write!(out, "\n### {verdict}: `{id}`\n\n```text\n{body}\n```\n");
    }
    out
}

fn details(result: &Value) -> Vec<String> {
    let behavior = result.get("behavior").cloned();
    if let Some(b) = behavior.and_then(|b| serde_json::from_value::<Behavior>(b).ok()) {
        return b.items();
    }
    if let Some(div) = result.get("diverged").filter(|d| !d.is_null()) {
        let key = div["actual"]["key"].as_str().unwrap_or("?");
        return vec![format!("a call had no recorded reply: {key}")];
    }
    let status =
        result["status"].as_u64().map_or("no status".to_owned(), |s| format!("status {s}"));
    match (result["error"]["kind"].as_str(), result["error"]["message"].as_str()) {
        (Some(kind), Some(message)) => vec![format!("{status}: {kind}: {message}")],
        _ => vec![result["message"].as_str().map_or(status, str::to_owned)],
    }
}
