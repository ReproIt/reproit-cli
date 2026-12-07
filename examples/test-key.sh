# Sourced by the example scripts, not run. The SDK seals each capture to
# [sink] public_key, and the CLI opens it with REPROIT_PRIVATE_KEY. So each
# run makes a new key pair with `reproit init`, as a user does, and no private
# key is committed. Needs ROOT and WORK, and REPROIT when the CLI is not
# target/debug/reproit.
#
# new_key            exports REPROIT_PRIVATE_KEY (from the key file that init
#                    writes) and PUBLIC_KEY. It also exports
#                    REPROIT_REDACT_KEY from the mask key file that the init
#                    report names, as a user sets it on the server: without it
#                    the SDK does not record. A valid key (32 or more bytes)
#                    that the caller set stays.
# seal_config FILE   adds the public key under [sink] in FILE and moves an s3
#                    sink or a local folder sink to a prefix of this run:
#                    captures of an earlier run are sealed to another key,
#                    and the CLI cannot open them.
#                    It also empties the spool next to FILE.
# restore_configs    puts each changed FILE back. Call it at exit.

RUN_PREFIX="run-$(date +%s)-$RANDOM"
SEALED_CONFIGS=()

new_key() {
  local project="$WORK/keygen" report
  mkdir -p "$project"
  # A package.json project with no entry file: init writes only reproit.toml
  # and .gitignore there. In a Cargo project it also runs the clippy edit pass.
  printf '{"name":"keygen","private":true}\n' > "$project/package.json"
  report="$("${REPROIT:-$ROOT/target/debug/reproit}" init --json --redact '$.email' --dir "$project")"
  # Init writes the private key to a key file, never to its output. A run
  # key goes in the environment, as in CI, and its file is removed, so the
  # user config folder keeps no key of a test run.
  local key_file mask_file
  key_file="$(jq -r '.key_file // empty' <<<"$report")"
  mask_file="$(jq -r '.redact_key_file // empty' <<<"$report")"
  if [ -n "$key_file" ] && [ -f "$key_file" ]; then
    REPROIT_PRIVATE_KEY="$(cat "$key_file")"
    rm -f -- "${key_file:?}"
  else
    REPROIT_PRIVATE_KEY=""
  fi
  PUBLIC_KEY="$(sed -n 's/^public_key = "\(age1pq1[0-9a-z]*\)"$/\1/p' "$project/reproit.toml")"
  REPROIT_REDACT_KEY="${REPROIT_REDACT_KEY:-}"
  if [ "${#REPROIT_REDACT_KEY}" -lt 32 ] && [ -n "$mask_file" ] && [ -f "$mask_file" ]; then
    REPROIT_REDACT_KEY="$(cat "$mask_file")"
  fi
  if [ -n "$mask_file" ]; then rm -f -- "${mask_file:?}"; fi
  if [ -z "$REPROIT_PRIVATE_KEY" ] || [ -z "$PUBLIC_KEY" ] || [ "${#REPROIT_REDACT_KEY}" -lt 32 ]
  then
    echo "FAIL reproit init made no key pair or redact key: $report" >&2
    exit 1
  fi
  export REPROIT_PRIVATE_KEY PUBLIC_KEY REPROIT_REDACT_KEY
}

seal_config() {
  [ -n "${PUBLIC_KEY:-}" ] || new_key
  cp "$1" "$WORK/committed-${#SEALED_CONFIGS[@]}.toml"
  SEALED_CONFIGS+=("$1")
  # The spool holds captures sealed to the key of an earlier run.
  rm -rf "$(dirname "$1")/.reproit/journal/spool"
  grep -q '^\[sink\]' "$1" || printf '\n[sink]\n' >> "$1"
  KEY="$PUBLIC_KEY" RUN="$RUN_PREFIX" perl -pi -e \
    's/^\[sink\]\s*$/[sink]\npublic_key = "$ENV{KEY}"\n/; s{^(url = "(s3://|\.)[^"]*)"}{$1/$ENV{RUN}"}' \
    "$1"
}

restore_configs() {
  local i
  for i in ${SEALED_CONFIGS[@]+"${!SEALED_CONFIGS[@]}"}; do
    cp "$WORK/committed-$i.toml" "${SEALED_CONFIGS[$i]}"
  done
}
