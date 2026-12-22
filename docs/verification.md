# Verification, CI, and coding agents

## Debugger (`--debug`)

Turns off the ready, request, and idle timeouts and attaches your terminal, so breakpoints never time out. `-- <cmd...>` replaces `[app] command` for one run. As with `[app] command`, replay changes a port in `--port`, `-p`, `--bind`, `-b`, or `--urls` to its free port.

```sh
reproit <id> --debug -- node --inspect-brk=9229 server.js
reproit <id> --debug -- uv run python -m debugpy --listen 5678 --wait-for-client -m uvicorn app:app --port 8000
reproit <id> --debug -- lldb -- ./target/debug/app
```

## Write a capture by hand (`reproit create`)

Turns a JSON spec (bug report, test case, fuzzed input) into a capture. Only `request` is required. `calls` uses the shapes in [answers.md](answers.md).

```json
{"request": {"method": "POST", "path": "/checkout", "headers": {"content-type": "application/json"}, "body": {"amount": 1000}},
 "calls": {"pg:select:3fa2c4e1b0d9": {"columns": ["id", "coupon"], "rows": [[7, null]]}},
 "clock": 1765800000000, "env": {"REGION": "eu"}, "auth_claims": {"sub": "42"}, "service": "shop",
 "expect_failure": {"status": 500, "error_kind": "KeyError"}}
```

| Offline replay result | `create` does |
|---|---|
| `still_fails`, `upstream_sockets: 0` | Seals it (`origin = "authored"`) and prints `reproit <id>` |
| `diverged` | Exit 3. Prints the missing call key, the call, and the `--answer` command |
| Does not fail | Exit 2. Writes nothing |

## Success checks and diffs

- `reproit create spec.json --success --name checkout-happy-path` (or `"success": true`) seals a `kind = "success"` check, only if replay gives `2xx` and no failed assert. It then gives `pass` (exit 0) or `regression` (exit 1).
- `[record] sample_success_cooldown_secs` (default `0`, off. Try `3600` or `86400`) captures 1 `2xx` per `(method, route, status)` per window, with its response and calls.
- Keep it with `reproit keep <id>`. Each `reproit check` fails as `regression` on a status change, a changed JSON field (`$.total_cents: recorded 2900, replayed 290`) or text body, or a missing write (SQL `INSERT`/`UPDATE`/`DELETE`, mutating Redis, HTTP `POST`/`PUT`/`PATCH`/`DELETE`, MongoDB writes, NATS, AMQP, and Kafka publishes).
- Skip volatile fields: `[check] ignore_response_fields = ["$.created_at"]`. On bug captures, `--diff` shows the diff without failing.
- Cloud notifies only when a kept success check regresses.

## Feature flags (`--value`)

Every `recordValue` read of that name returns the override, recorded or not. `check --value` never reports to Cloud.

```sh
reproit check --value opt_enabled=false
reproit <id> --value 'plan="pro"'
reproit <id> --answer <call_key> fault.json   # fault injection, shapes in answers.md#faults
```

## CI

Commit `.reproit/checks/` and set the secret `REPROIT_KEY`. Templates: [ci-github-actions.yml](ci-github-actions.yml) (per service, `reproit check --report --markdown >> "$GITHUB_STEP_SUMMARY"`) and [ci-fusion-github-actions.yml](ci-fusion-github-actions.yml) (cross-repo, `repository_dispatch`, uses `.reproit/system.toml`, no database services).

## Rolling production baseline in CI

With the cloud sink and sampled success captures, Cloud keeps the newest `success` captures of each service (200 by default, older ones are deleted). `reproit check --from-cloud` replays a route-diverse set of them against the PR: the newest of each route first, at most `--limit` (default 50, max 200). The blobs download into `.reproit/cache` and open only with the project key (`REPROIT_KEY` in CI). `--jobs` (1 to 16) replays that many at once, and the output keeps the baseline order. It composes with `--value`, `--answer`, `--diff`, `--json`, and `--markdown`. The report to Cloud does not mark the baseline captures kept.

The job needs `permissions: pull-requests: write`:

```yaml
- name: Replay the production baseline
  env: { REPROIT_KEY: "${{ secrets.REPROIT_KEY }}", REPROIT_API_KEY: "${{ secrets.REPROIT_API_KEY }}", GH_TOKEN: "${{ github.token }}" }
  run: |
    code=0; reproit check --from-cloud --limit 50 --jobs 4 --markdown > baseline.md || code=$?
    gh pr comment "${{ github.event.pull_request.number }}" --body-file baseline.md
    exit $code
```

## Coding agents (MCP)

`reproit mcp` exposes `list`, `replay`, `keep`, `check`, `trace`, and `create`. `replay`, `check`, and `trace` take a `values` map. Over MCP, `trace` takes only service names of `.reproit/system.toml`, and an answer `file` must be inside the project.

| Agent | MCP setup | Skill ([skill/reproit](../skill/reproit/SKILL.md)) |
|---|---|---|
| Claude Code | `claude mcp add reproit -- reproit mcp`, or `.mcp.json`: `{"mcpServers": {"reproit": {"command": "reproit", "args": ["mcp"]}}}` | Copy to `.claude/skills/reproit` or `~/.claude/skills/reproit` |
| Codex | `~/.codex/config.toml`: `[mcp_servers.reproit]` with `command = "reproit"`, `args = ["mcp"]` | Copy to `~/.codex/skills/reproit`, or link it from `AGENTS.md` |
