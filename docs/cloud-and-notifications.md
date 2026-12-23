# Cloud and notifications

```bash
reproit init --cloud
export REPROIT_API_KEY="reproit_live_..."
```

Repro It Cloud shares captures with your team and CI. It groups failures, opens tickets in Slack, Linear, and Jira, and closes them when a reported check passes on `main`.

`init --cloud` writes this to `.reproit/config.toml`:

```toml
[sink]
kind = "cloud"
cloud_url = "https://cloud.reproit.com"
api_key_env = "REPROIT_API_KEY"
```

For a self-hosted server, run `reproit init --cloud https://reproit.example.com`.

## API key scopes

Create a key for each use in Settings (`https://cloud.reproit.com/app/settings`).

| Scope | Use it for | It can | It cannot |
|---|---|---|---|
| `ingest` | Production apps | Upload captures, read tail-capture signals | List or download captures, report checks |
| `ci` | CI jobs and coding agents | List and download captures, read the baseline, report checks | Upload, rename, or delete captures |
| `admin` | Developer machines | Make every call | |

Give each place the smallest scope. Cloud answers 403 to a call outside the scope of the key and changes nothing.

| Command | Smallest scope |
|---|---|
| `reproit proxy`, `reproit create` | `ingest` |
| `reproit list`, `reproit <id>`, `reproit trace`, `reproit keep`, `reproit check` | `ci` |
| `reproit rename`, `reproit remove` | `admin` |

`reproit keep --name` with a `ci` key keeps the check and prints a warning, because only an `admin` key can set the name in Cloud.

## What Cloud receives

| Data | How Cloud gets it |
|---|---|
| Request, response, headers, bodies, database and API calls | Encrypted with `REPROIT_KEY`, in the capture |
| Capture ID, status, HTTP status, error kind, error message, route | Not encrypted, redacted |
| Error fingerprint, service name, trace ID, origin, kind, display name | Not encrypted. [Security](security.md#what-cloud-can-read) lists each field |
| Size of the encrypted capture | Not encrypted |
| Check results, commit, branch | Not encrypted |
| `REPROIT_KEY` | Never sent |

## What each command does

| Command | With the Cloud sink |
|---|---|
| `reproit proxy` | Encrypts each capture, writes it to `.reproit/cache/`, uploads it to a presigned URL, then posts the metadata |
| `list`, `<id>`, `trace`, `keep` | Download the encrypted captures and decrypt them on your machine |
| `check` | Replays the kept checks, then reports the results with the commit and branch |
| `remove <id>` | Deletes the capture in Cloud, in the cache, and in the kept checks. `--kept-only` deletes only the kept check |

- **Report fails:** a network error or a 5xx prints a warning and does not change the exit code. If Cloud refuses the key or the org (401, 402, 403), passing checks exit 2.
- **Upload fails:** the proxy prints a warning at most once every 10 seconds and counts the failure in `sink_errors`. The next `reproit proxy` sends the capture from the cache.
- **Other sinks:** `reproit check --report` sends the results to Cloud with any `[sink] kind`.

## Notifications without Cloud

```toml
[notify]
slack_webhook_env = "SLACK_WEBHOOK_URL"
cooldown_secs = 300

[notify.linear]
api_key_env = "LINEAR_API_KEY"
team_id = "your-team-id"

[notify.jira]
url = "https://your-site.atlassian.net"
project = "OPS"
email = "bot@example.com"
token_env = "JIRA_TOKEN"
```

`reproit proxy` posts a notice for each new failure. Use only the tables that you need. The file holds the names of environment variables, never the secrets.

- A notice holds the method, path, status, redacted error, and `reproit <id>`. It never holds a body or a header. The error text can name data of your app.
- A failure of the same kind sends no second notice for `cooldown_secs`. These count in `notify_suppressed`.

## Dedup and storage

```toml
[record]
cooldown_secs = 60                 # one capture for each failure shape in this window (0 = all)
sample_success_cooldown_secs = 0   # one sampled 2xx for each route in this window (0 = off)
ignore_paths = ["/health", "/healthz", "/ready", "/readyz", "/livez", "/metrics"]

[store]
max_bytes = 536870912              # 512 MiB, for the local sink and .reproit/cache/
```

A failure shape is the method, route, status, error kind, and assert reason. Numeric, UUID, and long hex path segments become `:id`, so 1,000 failures on `/orders/1` to `/orders/1000` write one capture.

| Event | Result | Counter |
|---|---|---|
| Same failure shape in the window | No capture | `suppressed_duplicates` |
| Path in `ignore_paths` | Not recorded | `ignored_requests` |
| Folder over `max_bytes` | Deletes its oldest captures | `evicted` |
| 64 writes to the sink in progress | Drops the capture, with a warning | `sink_errors` |
| The same, with the Cloud sink | Up to 192 more captures go only to the cache, then it drops them | `sink_errors` |

Kept checks are in `.reproit/checks/`, so the quota never deletes them. `reproit proxy` prints all counters as one JSON line on stderr when it exits.
