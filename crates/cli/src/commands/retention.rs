//! The bucket lifecycle rule that expires captures after
//! `[sink] retention_days`. `init` sets it with the credentials of the
//! machine where it runs, and `init --check` prints it.

use std::path::Path;

use reproit_engine::sink::Store;
use reproit_record::config::{FILE_NAME, Sink, SinkLocation};
use reproit_record::limits::RETENTION_DAYS_MAX;
use serde_json::{Value, json};

use crate::commands::init::sink_of;

/// Sets the bucket lifecycle rule of the sink with the credentials of this
/// machine. When that fails, it prints the rule and the error.
pub fn set(dir: &Path, json: bool) -> Option<Value> {
    let sink = sink_of(&dir.join(FILE_NAME)).ok().flatten()?;
    let (rule, apply) = lifecycle(&sink)?;
    let set = Store::open(Some(&sink), dir).and_then(|store| store.set_lifecycle(&rule));
    let error = set.as_ref().err().map(ToString::to_string);
    if !json {
        match &set {
            Ok(true) => println!(
                "Set the bucket lifecycle rule: captures expire after {} days.",
                sink.retention_days()
            ),
            Ok(false) => print_lifecycle(&rule, &apply),
            Err(error) => {
                print_lifecycle(&rule, &apply);
                println!("init could not set this rule: {error}");
            }
        }
    }
    let set = set.unwrap_or(false);
    Some(json!({ "rule": rule, "apply": apply, "set": set, "error": error }))
}

/// Prints the bucket rules of `lifecycle` and how to apply them.
pub fn print_lifecycle(rule: &Value, apply: &str) {
    let rule = serde_json::to_string_pretty(rule).unwrap_or_default();
    println!(
        "Lifecycle rule for the sink bucket. Save it as reproit-lifecycle.json:\n{rule}\n\
         Apply it with: {apply}\nThis replaces the rules the bucket has. Merge them \
         first. triaged/ holds the failures of open triage groups. When a group is fixed \
         or ignored, they move back to captures/ and expire."
    );
}

/// The bucket rules, and the command that applies them: `captures/`
/// expires after the retention days, and `triaged/` (open triage groups) and
/// the `subjects/` index after the most days. `None` for `dir`, which uses
/// `reproit prune`.
pub fn lifecycle(sink: &Sink) -> Option<(Value, String)> {
    let (days, most) = (sink.retention_days(), RETENTION_DAYS_MAX);
    let under = |p: &str, dir: &str| format!("{p}/{dir}").trim_start_matches('/').to_owned();
    let held = ["triaged/", "subjects/"];
    let file = "reproit-lifecycle.json";
    match sink.location().ok()? {
        SinkLocation::S3 { bucket, prefix } => {
            let rule = |dir: &str, days| {
                json!({ "ID": format!("reproit-{}", dir.trim_end_matches('/')), "Status": "Enabled",
                    "Filter": { "Prefix": under(&prefix, dir) }, "Expiration": { "Days": days } })
            };
            let rules = [
                rule("captures/", days),
                rule(held[0], most),
                rule(held[1], most),
            ];
            let apply = format!(
                "aws s3api put-bucket-lifecycle-configuration --bucket {bucket} \
                 --lifecycle-configuration file://{file}"
            );
            Some((json!({ "Rules": rules }), apply))
        }
        SinkLocation::Gcs { bucket, prefix } => {
            let rule = |dirs: &[&str], days| {
                let dirs: Vec<String> = dirs.iter().map(|dir| under(&prefix, dir)).collect();
                json!({ "action": { "type": "Delete" },
                    "condition": { "age": days, "matchesPrefix": dirs } })
            };
            let rules = json!({ "rule": [rule(&["captures/"], days), rule(&held, most)] });
            let apply =
                format!("gcloud storage buckets update gs://{bucket} --lifecycle-file={file}");
            Some((rules, apply))
        }
        SinkLocation::Azure {
            account,
            container,
            prefix,
        } => {
            let rule = |name: &str, dirs: &[&str], days| {
                let dirs: Vec<String> = dirs
                    .iter()
                    .map(|dir| format!("{container}/{}", under(&prefix, dir)))
                    .collect();
                json!({ "enabled": true, "name": name, "type": "Lifecycle", "definition": {
                    "actions": { "baseBlob": { "delete": { "daysAfterModificationGreaterThan": days } } },
                    "filters": { "blobTypes": ["blockBlob"], "prefixMatch": dirs } } })
            };
            let rules = [
                rule("reproit-captures", &["captures/"], days),
                rule("reproit-held", &held, most),
            ];
            let apply = format!(
                "az storage account management-policy create --account-name {account} \
                 --resource-group <group> --policy @{file}"
            );
            Some((json!({ "rules": rules }), apply))
        }
        SinkLocation::Dir(_) | SinkLocation::Cloud => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reproit_record::config::Config;

    #[test]
    fn lifecycle_rules_expire_only_captures_after_the_retention_days() {
        let sink = |text: &str| -> Sink {
            let config = Config::parse(&format!("[app]\nstart = \"x\"\n[sink]\n{text}"), "t");
            config.unwrap().sink.unwrap()
        };
        let (s3, apply) = lifecycle(&sink("kind = \"s3\"\nurl = \"s3://caps/todo\"")).unwrap();
        assert_eq!(s3["Rules"][0]["Filter"]["Prefix"], "todo/captures/");
        assert_eq!(s3["Rules"][0]["Expiration"]["Days"], 30);
        assert!(apply.contains("--bucket caps"));
        let gcs = sink("kind = \"gcs\"\nurl = \"gs://caps\"\nretention_days = 7");
        let (gcs, _) = lifecycle(&gcs).unwrap();
        assert_eq!(
            gcs["rule"][0]["condition"],
            json!({"age": 7, "matchesPrefix": ["captures/"]})
        );
        let (azure, _) =
            lifecycle(&sink("kind = \"azure\"\nurl = \"azure://acct/caps/p\"")).unwrap();
        let filters = &azure["rules"][0]["definition"]["filters"];
        assert_eq!(filters["prefixMatch"], json!(["caps/p/captures/"]));
        assert!(lifecycle(&sink("kind = \"dir\"\nurl = \"caps\"")).is_none());
        // Open triage groups and the subject index expire after the most days.
        assert_eq!(s3["Rules"][1]["Filter"]["Prefix"], "todo/triaged/");
        assert_eq!(s3["Rules"][2]["Expiration"]["Days"], RETENTION_DAYS_MAX);
        let held = json!({"age": RETENTION_DAYS_MAX, "matchesPrefix": ["triaged/", "subjects/"]});
        assert_eq!(gcs["rule"][1]["condition"], held);
        let filters = &azure["rules"][1]["definition"]["filters"];
        assert_eq!(
            filters["prefixMatch"],
            json!(["caps/p/triaged/", "caps/p/subjects/"])
        );
    }
}
