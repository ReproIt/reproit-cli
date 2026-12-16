# Cloud, Notifications, Dedup, and Store Quotas

## Repro It Cloud

Use the cloud sink to share captures across teammates and CI, group failures by fingerprint, open Slack/Linear/Jira tickets, and auto-close tickets when a kept check passes on `main`:

```sh
reproit init --cloud              # sets [sink] kind = "cloud" (default https://cloud.reproit.com)
export REPROIT_API_KEY="reproit_live_..."
```

```toml
[sink]
kind = "cloud"
cloud_url = "https://cloud.reproit.com"
api_key_env = "REPROIT_API_KEY"
```

- **Zero-trust upload:** `reproit proxy` encrypts captures locally with `REPROIT_KEY`, caches them in `.reproit/cache/`, uploads sealed blobs directly to the org bucket via presigned URL (`POST /v1/captures/upload-url`), and posts only redacted metadata (`POST /v1/captures`). Headers, bodies, calls, and capture keys never go to Cloud.
- **Offline replay anywhere:** `reproit list`, `reproit <id>`, `reproit trace <id>`, and `reproit keep <id>` fetch sealed blobs into `.reproit/cache/` and decrypt locally using `REPROIT_KEY`.
- **CI reporting:** `reproit check` (with cloud sink) or `reproit check --report` posts commit/branch results to `POST /v1/checks/report` (fail-open on network errors).
- **Authored & deletes:** `reproit create` marks `origin = "authored"`. `reproit remove <id>` deletes the capture in Cloud (`DELETE /v1/captures/{id}`) and local cache (`--kept-only` removes only the kept check).

If a sink write fails during recording, `reproit proxy` prints a throttled stderr warning (at most once per 10 seconds) and counts it in `sink_errors` at exit.

## Direct notifications (`[notify]`)

Without Cloud, `reproit proxy` can post new captures directly to Slack, Linear, or Jira. Secrets live in environment variables; `.reproit/config.toml` holds only their names:

```toml
[notify]
cooldown_secs = 300
slack_webhook_env = "SLACK_WEBHOOK_URL"

[notify.linear]
api_key_env = "LINEAR_API_KEY"
team_id = "your-team-id"

[notify.jira]
url = "https://your-site.atlassian.net"
project = "OPS"
email = "bot@example.com"
token_env = "JIRA_TOKEN"
```

Notices contain only the method, path, status, redacted error, and `reproit <id>` — never request bodies or headers. Duplicate notices for the same failure shape are suppressed for `[notify] cooldown_secs` (default 300, max 1 week) and counted in `notify_suppressed`.

## Record dedup, ignored paths, and timeouts

```toml
[record]
cooldown_secs = 60                  # 1 capture per failure shape per window (0 = all)
sample_success_cooldown_secs = 0    # 1 sampled 2xx per route per window (0 = off)
upstream_timeout_secs = 30          # HTTP proxy upstream response timeout
ignore_paths = ["/health", "/healthz", "/ready", "/readyz", "/livez", "/metrics"]
```

Failure shapes normalize numeric, UUID, and long hex path segments to `:id` so a failure storm across `/orders/1..1000` writes 1 capture and counts the rest in `record.suppressed_duplicates`. Health probes open no op and increment `record.ignored_requests`.

## Local store quota

```toml
[store]
max_bytes = 536870912   # default 512 MiB, minimum 1 MiB
```

Caps `[sink] path` and `.reproit/cache/` by evicting oldest unkept captures (`record.evicted`). Kept checks in `.reproit/checks/` are never evicted.
