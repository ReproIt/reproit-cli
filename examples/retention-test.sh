#!/usr/bin/env bash
# Retention: the lifecycle rule that `reproit init` prints is applied to
# MinIO with the AWS CLI. fake-gcs-server and Azurite have no lifecycle
# rules, so the GCS rule is compared with the official client library and
# the Azure rule with the Azure SDK model.
#
#   examples/retention-test.sh
set -euo pipefail
EXAMPLES="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$EXAMPLES/.." && pwd)"
REPROIT="$ROOT/target/debug/reproit"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/reproit-retention.XXXXXX")"
trap 'rm -rf "${WORK:?}"' EXIT
GCS=http://gcs.reproit.localhost

pass() { echo "PASS $*"; }
fail() { echo "FAIL $*" >&2; exit 1; }

(cd "$ROOT" && cargo build -q -p reproit-cli)
# shellcheck source=/dev/null
source "$EXAMPLES/test-key.sh"
new_key
"$EXAMPLES/sinks-test.sh" buckets
eval "$("$EXAMPLES/services/dev" env)"

# --- Lifecycle rules ----------------------------------------------------------
LC="$WORK/lifecycle"
mkdir -p "$LC"
# A package.json project: init then only prints the rule. A Cargo.toml would
# start the Rust edit pass (clippy), which needs a real crate.
printf '{"name":"lc","private":true}\n' > "$LC/package.json"
rule() { # NAME URL [ENDPOINT]: the rule that init prints
  printf '[app]\nstart = "x"\n\n[sink]\nurl = "%s"\n' "$2" > "$LC/reproit.toml"
  [ -n "${3:-}" ] && printf 'endpoint = "%s"\n' "$3" >> "$LC/reproit.toml"
  "$REPROIT" init --json --redact '$.email' --dir "$LC" | jq '.lifecycle.rule'
}

rule s3 "s3://captures/lifecycle-$RANDOM" "$S3_ENDPOINT" > "$WORK/s3.json"
PREFIX_S3="$(jq -r '.Rules[0].Filter.Prefix' "$WORK/s3.json")"
aws() { uvx --quiet --from awscli aws --endpoint-url "$S3_ENDPOINT" --region "$AWS_REGION" "$@"; }
aws s3api put-bucket-lifecycle-configuration --bucket captures \
  --lifecycle-configuration "file://$WORK/s3.json"
applied="$(aws s3api get-bucket-lifecycle-configuration --bucket captures)"
jq -e --arg p "$PREFIX_S3" '.Rules[] | select(.Filter.Prefix == $p and .Expiration.Days == 30)' \
  <<<"$applied" >/dev/null || fail "MinIO did not keep the S3 rule: $applied"
aws s3api delete-bucket-lifecycle --bucket captures
pass "s3: the AWS CLI applied the init rule to MinIO, which expires $PREFIX_S3 after 30 days"

# Decision 242: a bucket with the rules of an older init, which kept
# subjects/ for 365 days, gets the new rules from init.
jq '.Rules[1].Expiration.Days = 365' "$WORK/s3.json" > "$WORK/old.json"
aws s3api put-bucket-lifecycle-configuration --bucket captures \
  --lifecycle-configuration "file://$WORK/old.json"
rule s3 "s3://captures/${PREFIX_S3%/captures/}" "$S3_ENDPOINT" > /dev/null
applied="$(aws s3api get-bucket-lifecycle-configuration --bucket captures)"
jq -e '[.Rules[].Expiration.Days] == [30, 30]' <<<"$applied" >/dev/null \
  || fail "init did not replace the rules of an older init: $applied"
aws s3api delete-bucket-lifecycle --bucket captures
pass "s3: init replaced the rules of an older init, so subjects/ expires after 30 days"

# fake-gcs-server answers a bucket PATCH but keeps no lifecycle, so the rule
# is compared with the one the official client library sends.
rule gcs "gs://captures/lifecycle" "$GCS" > "$WORK/gcs.json"
uv run --quiet --no-project --with google-cloud-storage python - "$WORK/gcs.json" <<'PY'
import json
import sys

from google.cloud.storage.bucket import LifecycleRuleDelete

given = json.load(open(sys.argv[1]))
held = ["lifecycle/subjects/"]
expected = {"rule": [dict(LifecycleRuleDelete(age=30, matches_prefix=["lifecycle/captures/"])),
                     dict(LifecycleRuleDelete(age=30, matches_prefix=held))]}
if given != expected:
    sys.exit(f"the GCS rule {given} is not the client's {expected}")
PY
pass "gcs: the init rules are the rules google-cloud-storage sends (captures/ and subjects/ 30 days)"

rule azure "azure://devstoreaccount1/captures/lifecycle" "" > "$WORK/azure.json"
uv run --quiet --no-project --with azure-mgmt-storage python - "$WORK/azure.json" <<'PY'
import json
import sys

from azure.mgmt.storage import models as m

given = json.load(open(sys.argv[1]))
def rule(name, days, prefixes):
    delete = m.DateAfterModification(days_after_modification_greater_than=days)
    actions = m.ManagementPolicyAction(base_blob=m.ManagementPolicyBaseBlob(delete=delete))
    filters = m.ManagementPolicyFilter(blob_types=["blockBlob"], prefix_match=prefixes)
    return m.ManagementPolicyRule(
        enabled=True,
        name=name,
        type="Lifecycle",
        definition=m.ManagementPolicyDefinition(actions=actions, filters=filters),
    )


held = ["captures/lifecycle/subjects/"]
rules = [rule("reproit-captures", 30, ["captures/lifecycle/captures/"]),
         rule("reproit-subjects", 30, held)]
expected = m.ManagementPolicySchema(rules=rules).as_dict()
if given != expected:
    sys.exit(f"the Azure rule {given} is not the model's {expected}")
PY
pass "azure: the init rule is the ManagementPolicySchema that azure-mgmt-storage builds"
echo "retention: all checks passed"
