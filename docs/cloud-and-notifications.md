# Cloud, notifications, dedup, and storage

## Repro It Cloud

Share captures with teammates and CI, group failures by fingerprint, and open Slack, Linear, and Jira tickets that close when a kept check passes on `main`.

```sh
reproit init --cloud     # [sink] kind = "cloud", cloud_url = "https://cloud.reproit.com", api_key_env = "REPROIT_API_KEY"
export REPROIT_API_KEY="reproit_live_..."
```

| Action | What happens |
|---|---|
| Record | Encrypts locally with `REPROIT_KEY`, caches in `.reproit/cache/`, uploads the sealed blob by presigned URL, posts only redacted metadata. A capture that Cloud already has is not sent again. Keys, headers, bodies, and calls never reach Cloud |
| `list`, `<id>`, `trace`, `keep` | Fetch sealed blobs and decrypt locally. A blob enters `.reproit/cache/` only when it opens |
| `check` (or `check --report`) | Posts results per commit and branch. Network errors and 5xx fail open with a warning. When Cloud refuses the key or the org (401, 402, 403), passing checks exit 2 |
| `remove <id>` | Deletes in Cloud and the local cache. `--kept-only` removes only the kept check |

A failed sink write prints a warning (at most once per 10 s) and counts in `sink_errors`.

## Notifications without Cloud (`[notify]`)

```toml
[notify]
cooldown_secs = 300                 # default 300, max 1 week. Duplicates count in notify_suppressed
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

Config holds only env var names. A notice holds the method, path, status, redacted error, and `reproit <id>`. Never bodies or headers.

## Dedup and storage

```toml
[record]
cooldown_secs = 60                  # 1 capture per failure shape per window (0 = all)
sample_success_cooldown_secs = 0    # 1 sampled 2xx per route per window (0 = off)
upstream_timeout_secs = 30          # HTTP upstream response timeout
ignore_paths = ["/health", "/healthz", "/ready", "/readyz", "/livez", "/metrics"]
[store]
max_bytes = 536870912               # default 512 MiB, min 1 MiB. Caps [sink] path and .reproit/cache/
```

Numeric, UUID, and long hex path segments become `:id`, so a storm on `/orders/1..1000` writes 1 capture (`suppressed_duplicates`). Ignored paths count in `ignored_requests`. Over quota, the oldest unkept captures go first (`evicted`). Kept checks are never evicted. The quota also holds while Cloud uploads fail. At most 64 uploads run at once. When they are full (for example, Cloud hangs), up to 192 more captures go to `.reproit/cache/` only, with a warning, and count in `sink_errors`. Past that, captures are dropped. The next `reproit proxy` uploads the cached captures that Cloud did not get.
