#!/usr/bin/env bash
# Retention: `reproit prune` deletes expired captures and keeps the ones a
# triage item references, on the s3 sink (MinIO) and the dir sink. Then the
# lifecycle rule that `reproit init` prints is applied to MinIO with the AWS
# CLI. fake-gcs-server and Azurite have no lifecycle rules, so the GCS rule
# is compared with the official client library and the Azure rule with the
# Azure SDK model.
#
# Stored captures are sealed. An expired capture needs a capture time 31
# days ago, which no recording gives, so the test seals the capture JSON with
# the age tool (1.3 or later reads age1pq1 keys, built here with Go) to the
# key pair that `reproit init` made.
#
#   examples/retention-test.sh
set -euo pipefail
EXAMPLES="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$EXAMPLES/.." && pwd)"
REPROIT="$ROOT/target/debug/reproit"
KEPT="$EXAMPLES/todo-axum/reproit/kept"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/reproit-retention.XXXXXX")"
trap 'rm -rf "${WORK:?}"' EXIT
GCS=http://gcs.reproit.localhost
DAY_MS=$((24 * 60 * 60 * 1000))

pass() { echo "PASS $*"; }
fail() { echo "FAIL $*" >&2; exit 1; }

(cd "$ROOT" && cargo build -q -p reproit-cli)
# shellcheck source=/dev/null
source "$EXAMPLES/test-key.sh"
new_key
GOBIN="$WORK/bin" go install filippo.io/age/cmd/age@v1.3.1
"$EXAMPLES/sinks-test.sh" buckets
eval "$("$EXAMPLES/services/dev" env)"
s3() { curl -sf --aws-sigv4 "aws:amz:$AWS_REGION:s3" --user "$AWS_ACCESS_KEY_ID:$AWS_SECRET_ACCESS_KEY" "$@"; }

# template LABEL: a kept check of todo-axum with that label.
template() {
  for file in "$KEPT"/*.json; do
    [ "$(jq -r .label "$file")" = "$1" ] && { echo "$file"; return; }
  done
}
SUCCESS="$(template success)"
FAILURE="$(template failure)"

# make TEMPLATE ID AT_MS: the template with a new ID and capture time.
make() { jq -c --arg id "$2" --argjson at "$3" '.id = $id | .captured_at_ms = $at' "$1"; }

prune_on() { # KIND URL
  local project="$WORK/$1" now old
  mkdir -p "$project"
  printf '[app]\nstart = "x"\n\n[sink]\nkind = "%s"\nurl = "%s"\n' "$1" "$2" > "$project/reproit.toml"
  [ "$1" = s3 ] && printf 'endpoint = "%s"\nregion = "%s"\n' "$S3_ENDPOINT" "$AWS_REGION" >> "$project/reproit.toml"
  put() { # KIND KEY JSON: stores the JSON sealed
    printf '%s' "$3" | "$WORK/bin/age" -r "$PUBLIC_KEY" > "$WORK/sealed"
    if [ "$1" = s3 ]; then
      s3 -X PUT --data-binary "@$WORK/sealed" "$S3_ENDPOINT/captures/${PREFIX}/$2" >/dev/null
    else
      mkdir -p "$project/sink/$(dirname "$2")" && cp "$WORK/sealed" "$project/sink/$2"
    fi
  }
  now=$(($(date +%s) * 1000))
  old=$((now - 31 * DAY_MS))
  local tag="$RANDOM$RANDOM"
  put "$1" "captures/s-old-$tag.json" "$(make "$SUCCESS" "s-old-$tag" "$old")"
  put "$1" "captures/s-new-$tag.json" "$(make "$SUCCESS" "s-new-$tag" "$now")"
  put "$1" "captures/f-old-$tag.json" "$(make "$FAILURE" "f-old-$tag" "$old")"
  local identity
  identity="$(cd "$project" && "$REPROIT" list --json | jq -r --arg id "f-old-$tag" '.[] | select(.id == $id) | .identity')"
  (cd "$project" && "$REPROIT" triage "$identity" --priority high >/dev/null)
  # A failure of the triaged identity that arrives after the triage item.
  put "$1" "captures/f-late-$tag.json" "$(make "$FAILURE" "f-late-$tag" "$old")"
  local swept ids
  swept="$(cd "$project" && "$REPROIT" prune --json)"
  [ "$(jq -c .deleted <<<"$swept")" = "[\"captures/s-old-$tag.json\"]" ] || fail "$1 prune deleted: $swept"
  [ "$(jq -c .moved <<<"$swept")" = "[\"f-late-$tag\"]" ] || fail "$1 prune moved: $swept"
  ids="$(cd "$project" && "$REPROIT" list --json | jq -r '[.[].id] | sort | join(" ")')"
  [ "$ids" = "f-late-$tag f-old-$tag s-new-$tag" ] || fail "$1 kept $ids"
  pass "$1: prune deleted the success older than 30 days, kept the new one, and kept both triaged failures ($ids)"
}
PREFIX="prune-$RANDOM"
prune_on s3 "s3://captures/$PREFIX"
prune_on dir "sink"

# --- Lifecycle rules ----------------------------------------------------------
LC="$WORK/lifecycle"
mkdir -p "$LC"
# A package.json project: init then only prints the rule. A Cargo.toml would
# start the Rust edit pass (clippy), which needs a real crate.
printf '{"name":"lc","private":true}\n' > "$LC/package.json"
rule() { # KIND URL [ENDPOINT]: the rule that init prints
  printf '[app]\nstart = "x"\n\n[sink]\nkind = "%s"\nurl = "%s"\n' "$1" "$2" > "$LC/reproit.toml"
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

# fake-gcs-server answers a bucket PATCH but keeps no lifecycle, so the rule
# is compared with the one the official client library sends.
rule gcs "gs://captures/lifecycle" "$GCS" > "$WORK/gcs.json"
uv run --quiet --no-project --with google-cloud-storage python - "$WORK/gcs.json" <<'PY'
import json
import sys

from google.cloud.storage.bucket import LifecycleRuleDelete

given = json.load(open(sys.argv[1]))
held = ["lifecycle/triaged/", "lifecycle/subjects/"]
expected = {"rule": [dict(LifecycleRuleDelete(age=30, matches_prefix=["lifecycle/captures/"])),
                     dict(LifecycleRuleDelete(age=365, matches_prefix=held))]}
if given != expected:
    sys.exit(f"the GCS rule {given} is not the client's {expected}")
PY
pass "gcs: the init rules are the rules google-cloud-storage sends (captures/ 30 days, triaged/ and subjects/ 365)"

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


held = ["captures/lifecycle/triaged/", "captures/lifecycle/subjects/"]
rules = [rule("reproit-captures", 30, ["captures/lifecycle/captures/"]),
         rule("reproit-held", 365, held)]
expected = m.ManagementPolicySchema(rules=rules).as_dict()
if given != expected:
    sys.exit(f"the Azure rule {given} is not the model's {expected}")
PY
pass "azure: the init rule is the ManagementPolicySchema that azure-mgmt-storage builds"
echo "retention: all checks passed"
