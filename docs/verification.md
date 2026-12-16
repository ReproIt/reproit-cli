# Verification, Debugging, CI, and Coding Agents

## Step through a replay in a debugger

`reproit <id> --debug` turns off the ready, request, and proxy idle timeouts.
It attaches your terminal (`stdin`/`stdout`/`stderr`), so breakpoints in VS Code, Rider, `pdb`, `gdb`, or `lldb` never time out.
Pass `-- <cmd...>` to override `[app] command` for one run. `--answer` and `--value` work as usual.

```sh
reproit <id> --debug
reproit <id> --debug -- node --inspect-brk=9229 server.js
reproit <id> --debug -- uv run python -m debugpy --listen 5678 --wait-for-client -m uvicorn app:app
reproit <id> --debug -- lldb -- ./target/debug/app
```

## Authored captures (`reproit create`)

`reproit create` makes a verified capsule from a JSON spec: a bug report, a test case, or a fuzzed input never recorded in production.
It replays the spec offline first and seals it **only** if it reproduces (`upstream_sockets: 0`).

```json
{
  "request": {"method": "POST", "path": "/checkout",
              "headers": {"content-type": "application/json"}, "body": {"amount": 1000}},
  "calls": {"pg:select:3fa2c4e1b0d9": {"columns": ["id", "coupon"], "rows": [[7, null]]}},
  "clock": 1765800000000,
  "env": {"REGION": "eu"},
  "auth_claims": {"sub": "42"},
  "service": "shop",
  "expect_failure": {"status": 500, "error_kind": "KeyError"}
}
```

Only `request` is required.
`calls` uses the `--answer` shapes in [answers.md](answers.md), including typed Postgres columns and `"timeout"` / `"connection_refused"` / protocol error faults.

| Outcome | Result |
|---|---|
| `diverged` (exit 3) | Prints the missing call key and a reply template to paste into `calls` |
| Does not fail | Refuses with exit 2 and writes nothing |
| `still_fails` with `upstream_sockets: 0` | Seals with `origin = "authored"` and prints `reproit <id>` |

## Success checks and behavioral diffing

### Authored success checks

`reproit create spec.json --success --name checkout-happy-path` (or `"success": true` in the spec) seals a `kind = "success"` check.
It seals only when offline replay returns `2xx` with no failed `reproit.assert`.

- Later runs of `reproit <id>` return `pass` (exit 0) or `regression` (exit 1).
- `reproit keep <id>` keeps it at once.
- Cloud notifies only when a kept success check regresses.

### Sampled `2xx` capture

Set `[record] sample_success_cooldown_secs` to capture 1 deduplicated `2xx` request per normalized `(method, route, status)` per window.
The capture holds the redacted response and all calls.
Default `0` is off. Typical values: `3600` or `86400`.

Keep critical flows with `reproit keep <id>`.
Each `reproit check` compares the replay with the recorded baseline and fails as `regression` on:

- A status change.
- A changed JSON field (`$.total_cents: recorded 2900, replayed 290`) or a changed text body.
- A missing outbound write: SQL `INSERT`/`UPDATE`/`DELETE`, mutating Redis commands, HTTP `POST`/`PUT`/`PATCH`/`DELETE`, MongoDB writes.

Skip volatile response fields with `[check] ignore_response_fields = ["$.created_at"]`.
On bug captures, `--diff` shows the redacted diff without failing the fix.

### Feature-flag flips (`--value`)

Replay kept checks with an in-memory value or feature flag overridden, before you flip it in production.

```sh
reproit check --value opt_enabled=false
reproit <id> --value 'plan="pro"'
```

Every `recordValue` read of that name returns the override, even if the value was never recorded.
`check --value` never reports what-if runs to Repro It Cloud.

### Fault injection (`--answer`)

Inject upstream timeouts, refused connections, or protocol errors offline to test retry and fallback paths. Shapes are in [answers.md](answers.md#faults).

```sh
reproit <id> --answer <call_key> fault.json   # {"error": "timeout", "after_ms": 50}
```

## CI

Commit `.reproit/checks/` and set the repository secret `REPROIT_KEY`.

- [ci-github-actions.yml](ci-github-actions.yml): per-service PR check that runs `reproit check --report --markdown >> "$GITHUB_STEP_SUMMARY"`.
- [ci-fusion-github-actions.yml](ci-fusion-github-actions.yml): cross-repo system check, triggered by `repository_dispatch`. It uses `.reproit/system.toml` and no database services.

## Coding agents (MCP and skill)

`reproit mcp` exposes `list`, `replay`, `keep`, `check`, `trace`, and `create`.
`replay`, `check`, and `trace` also take a `values` map for `--value` overrides.

**Claude Code:**

```sh
claude mcp add reproit -- reproit mcp
```

Or add `.mcp.json`:

```json
{"mcpServers": {"reproit": {"command": "reproit", "args": ["mcp"]}}}
```

Install the skill: copy [skill/reproit](../skill/reproit/SKILL.md) to `.claude/skills/reproit` or `~/.claude/skills/reproit`.

**Codex:** add to `~/.codex/config.toml`:

```toml
[mcp_servers.reproit]
command = "reproit"
args = ["mcp"]
```

Copy [skill/reproit](../skill/reproit/SKILL.md) to `~/.codex/skills/reproit`, or point to it from `AGENTS.md`.
