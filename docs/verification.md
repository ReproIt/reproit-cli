# Verification, CI, and coding agents

## Debugger (`--debug`)

```sh
reproit <id> --debug -- node --inspect-brk=9229 server.js
reproit <id> --debug -- uv run python -m debugpy --listen 5678 --wait-for-client -m uvicorn app:app --port 8000
reproit <id> --debug -- lldb -- ./target/debug/app
```

`--debug` turns off the ready, request, and idle timeouts and attaches your terminal, so breakpoints never time out.

`-- <cmd...>` replaces `[app] command` for one run. As with `[app] command`, replay changes a port in `--port`, `-p`, `--bind`, `-b`, or `--urls` to its free port.

## Write a capture by hand (`reproit create`)

```sh
reproit create spec.json
```

```json
{"request": {"method": "POST", "path": "/checkout", "headers": {"content-type": "application/json"}, "body": {"amount": 1000}},
 "calls": {"pg:select:3fa2c4e1b0d9": {"columns": ["id", "coupon"], "rows": [[7, null]]}},
 "clock": 1765800000000, "env": {"REGION": "eu"}, "auth_claims": {"sub": "42"}, "service": "shop",
 "expect_failure": {"status": 500, "error_kind": "KeyError"}}
```

`create` turns a JSON spec (bug report, test case, fuzzed input) into a capture. Only `request` is required. Use `-` to read the spec from stdin. `calls` uses the shapes in [answers.md](answers.md).

| Offline replay result | `create` does |
|---|---|
| `still_fails`, `upstream_sockets: 0` | Seals it (`origin = "authored"`) and prints `reproit <id>` |
| `diverged` | Exit 3. Prints the missing call and a snippet to add to `calls` |
| Does not fail, or `expect_failure` does not match | Exit 2. Writes nothing |

## Success checks and diffs

```sh
reproit create spec.json --success --name checkout-happy-path
reproit keep <id>
reproit check
```

A success check keeps a working request working. `--success` (or `"success": true` in the spec) seals a `kind = "success"` check, only if replay gives `2xx` and no failed assert. It then gives `pass` (exit 0) or `regression` (exit 1).

A `pass` says `UNCHANGED, matches the recorded baseline`. It shows that the response and the writes did not change. It does not show that they are correct, because a sampled request can hold a bug that nobody saw. Verify the expected behavior yourself. Only a bug check says `bug fixed`.

To sample success captures from production, set:

```toml
[record]
sample_success_cooldown_secs = 3600   # default 0 (off). Try 3600 or 86400
```

Sampling captures one `2xx` per route (method and path) in each window, with its response and calls.

Each `reproit check` fails a kept success check as `regression` on:

- A status change.
- A changed JSON field (`$.total_cents: recorded 2900, replayed 290`) or text body.
- A missing write: SQL `INSERT`/`UPDATE`/`DELETE`, mutating Redis, HTTP `POST`/`PUT`/`PATCH`/`DELETE`, MongoDB writes, and NATS, AMQP, and Kafka publishes.

Skip volatile fields:

```toml
[check]
ignore_response_fields = ["$.created_at"]
```

On bug captures, `--diff` shows the diff without failing. Cloud posts a notice when a success capture reports a regression after a pass, or as its first result.

## Masked values and the verdict

Record replaces secrets with placeholders. A placeholder can change what your app does, so a replay of a fix can look different from production. To get a verdict that you can trust:

1. Replay the capture on the code without the fix. It gives `still_fails`. This proves that the masked values do not stop the failure.
2. Apply the fix and replay again.
3. Run `reproit keep <id>`. The check carries the proof, so CI gives the same verdict.

The proof covers the old failure, not new code. If your fix adds a branch that reads a masked value, replay can take that branch and give `fixed` with no warning. Test such a branch with a real value, or set `[redact] inbound = false` and record again.

Without step 1, a `fixed` result has a warning, and a fix that answers a new 3xx or 4xx gets no verdict. A check from an earlier version has no proof. To add it, run `reproit keep <id>` again, after one replay on the code without the fix. See [the rules](protocol.md#proof-of-a-masked-capture).

## Feature flags (`--value`)

```sh
reproit check --value opt_enabled=false
reproit <id> --value 'plan="pro"'
reproit <id> --answer <call_key> fault.json   # fault injection
```

Every `recordValue` read of that name returns the override, recorded or not. Fault shapes are in [answers.md](answers.md#faults).

- The value is JSON. Quote a string as `'"text"'`.
- The override covers 256 reads of a name, or the recorded count when that is higher.
- All override copies together are at most 4 MiB.
- `check --value` never reports to Cloud.
- `keep --value` stores the values in the check, as it stores answers. `check` then needs no flags.

## CI

```yaml
name: reproit check
on:
  pull_request:
  push:
    branches: [main]
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - name: Install reproit
        run: |
          curl -fsSL https://reproit.com/install.sh | sh
          echo "$HOME/.local/bin" >> "$GITHUB_PATH"
      # Install the runtime and dependencies of your app here.
      - name: Replay the kept checks
        env:
          REPROIT_KEY: ${{ secrets.REPROIT_KEY }}
          REPROIT_API_KEY: ${{ secrets.REPROIT_API_KEY }}
        run: reproit check --report --markdown >> "$GITHUB_STEP_SUMMARY"
```

Commit `.reproit/checks/` and set the secret `REPROIT_KEY`. `REPROIT_API_KEY` is only for Cloud. Without Cloud, remove it and `--report`.

| Exit code | `reproit check` result |
|---|---|
| 0 | All checks pass, or there are no checks |
| 1 | Regression |
| 3 | Diverged, with no regression |
| 2 | Error. Also when all checks passed, or there are none, and Cloud refuses the report or the API key |

Cloud API keys have a scope. Use a `ci` key in CI:

| Scope | Allows |
|---|---|
| `ingest` | Uploads |
| `ci` | Reads and check reports |
| `admin` | Everything |

**Treat checks as reviewed code.** A check runs the app command from `.reproit/config.toml` in your repository. Require an owner review for it with `CODEOWNERS`:

```text
.reproit/checks/       @your-org/your-team
.reproit/config.toml   @your-org/your-team
.reproit/system.toml   @your-org/your-team
```

More templates: [ci-github-actions.yml](ci-github-actions.yml) (per service) and [ci-fusion-github-actions.yml](ci-fusion-github-actions.yml) (cross-repo, `repository_dispatch`, uses `.reproit/system.toml`, no database services).

## Many checks in CI

| Flag | Effect |
|---|---|
| `--jobs N` | 1 to 16 replays at once (default 1) |
| `--warm` | Each job starts the app once and replays many captures in it |
| `--shard I/N` | Runs part `I` of `N`. Each check is in one part, and the parts need no shared state |
| `--route '[METHOD ]/path'` | Runs only the captures of this route. Repeat it for more routes. `*` is one path segment, and `**` at the end is any rest |

```yaml
strategy:
  matrix:
    shard: [1, 2, 3, 4]
steps:
  - run: reproit check --warm --jobs 4 --shard ${{ matrix.shard }}/4
```

- `--route` applies before `--shard`. Kept traces always stay selected.
- A `--route` that matches no check exits with 2. A shard with no checks exits with 0.
- `--shard` does not work with `--from-cloud`, because the baseline can change between two jobs.

### How `--warm` keeps the results right

A process that served other requests can hide a defect. So a warm replay counts only when all of these are true:

- The check passes, and the app opens no upstream socket.
- The app makes every recorded call and uses every answer. The check of a pooled Postgres connection (`BEGIN`, `SELECT 1`, or an empty statement, with no error in the reply) can be missing, because a new process does not send it.
- The process still runs at the next capture.
- The app got the same replies to its startup calls as it gets from this capture.

Each other check gets its result from a new process, as without `--warm`. Jobs and kept traces always do.

When a check fails in a new process and passes in the used one, the process hides a defect. Then all checks that shared a process run again, each in a new one.

With the Python SDK on Linux and macOS, each request runs in a forked child of the app, which has served no request. So caches and globals of one request do not reach the next one. This needs the WSGI middleware, or the ASGI middleware with the event loop of `asyncio`. With `uvloop`, and in other languages, the process itself serves the requests.

**Limits:**

- Without a fork, one defect can stay hidden: a request fails only in a new process, an earlier request of another route always repairs that state, and every recorded call is still made. Also run `reproit check` without `--warm`, for example each night.
- A check that fails only at times gets a second try in a new process, so it passes more often.
- `--warm` does not print the output of the app, except from a new process.

## Rolling production baseline in CI

```yaml
permissions:
  contents: read
  pull-requests: write
```

```yaml
- name: Replay the production baseline
  if: github.event_name == 'pull_request'
  env:
    REPROIT_KEY: ${{ secrets.REPROIT_KEY }}
    REPROIT_API_KEY: ${{ secrets.REPROIT_API_KEY }}
    GH_TOKEN: ${{ github.token }}
  run: |
    code=0
    reproit check --from-cloud --limit 50 --jobs 4 --markdown > baseline.md || code=$?
    gh pr comment "${{ github.event.pull_request.number }}" --body-file baseline.md
    exit $code
```

`reproit check --from-cloud` replays success captures from production against the pull request. It needs the cloud sink (`reproit init --cloud`) and sampled success captures.

| Item | Behavior |
|---|---|
| Retention | Cloud keeps the newest `success` captures of each service (200 by default) and deletes older ones |
| Selection | A route-diverse set, the newest of each route first |
| `--limit` | Default 50, maximum 200 |
| `--jobs` | 1 to 16 at once. The output keeps the baseline order |
| Blobs | Download into `.reproit/cache` and open only with the project key (`REPROIT_KEY` in CI) |
| Other flags | Works with `--value`, `--answer`, `--diff`, `--json`, and `--markdown` |
| Cloud report | Does not mark the baseline captures as kept |

## Coding agents (MCP)

`reproit mcp` exposes the tools `list`, `show`, `replay`, `keep`, `check`, `trace`, and `create`.

Claude Code:

```bash
claude mcp add reproit -- reproit mcp
```

Or use `.mcp.json`:

```json
{"mcpServers": {"reproit": {"command": "reproit", "args": ["mcp"]}}}
```

Codex, in `~/.codex/config.toml`:

```toml
[mcp_servers.reproit]
command = "reproit"
args = ["mcp"]
```

Install the [skill/reproit](../skill/reproit/SKILL.md) skill:

| Agent | Where |
|---|---|
| Claude Code | Copy to `.claude/skills/reproit` or `~/.claude/skills/reproit` |
| Codex | Copy to `~/.codex/skills/reproit`, or link it from `AGENTS.md` |

- `show` gives the recorded request body, database rows, and replies of a capture, with known secrets masked. An agent can read the real data before it writes a fix.
- `replay`, `check`, and `trace` take a `values` map.
- Over MCP, `trace` takes only service names of `.reproit/system.toml`.
- An answer `file` must be inside the project.
