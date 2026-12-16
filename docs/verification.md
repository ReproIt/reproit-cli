# Verification, Debugging, CI, and Coding Agents

## Step through a replay in a debugger

`reproit <id> --debug` disables ready, request, and proxy idle timeouts and attaches your terminal (`stdin`/`stdout`/`stderr`) so breakpoints in VS Code, Rider, `pdb`, `gdb`, or `lldb` never time out. Pass `-- <cmd...>` to override `[app] command` for one run (`--answer` and `--value` work as usual):

```sh
reproit <id> --debug
reproit <id> --debug -- node --inspect-brk=9229 server.js
reproit <id> --debug -- uv run python -m debugpy --listen 5678 --wait-for-client -m uvicorn app:app
reproit <id> --debug -- lldb -- ./target/debug/app
```

## Authored captures (`reproit create`)

Create a verified capsule from a JSON spec for a bug report, test case, or fuzzed input that was never recorded in production. `reproit create` replays the spec offline first and seals it **only** if it reproduces (`upstream_sockets: 0`):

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

Only `request` is required; `calls` uses the `--answer` shapes documented in [answers.md](answers.md) (including typed Postgres columns and `"timeout"` / `"connection_refused"` / protocol error faults).

- `diverged` (exit 3): prints the missing call key and a reply template to paste into `calls`.
- Does not fail: refuses with exit 2 and writes nothing.
- `still_fails` with `upstream_sockets: 0`: seals with `origin = "authored"` and prints `reproit <id>`.

## Success checks, sampled `2xx` capture, and behavioral diffing

### Authored success checks
`reproit create spec.json --success --name checkout-happy-path` (or `"success": true`) seals a `kind = "success"` check only when offline replay returns `2xx` with no failed `reproit.assert`. On later runs, `reproit <id>` returns `pass` (exit 0) or `regression` (exit 1). `reproit keep <id>` keeps it immediately; Cloud notifies only when a kept success check regresses.

### Sampled `2xx` capture & behavioral diffing
Set `[record] sample_success_cooldown_secs` (default `0` = off; e.g. `3600` or `86400`) to capture 1 deduplicated `2xx` request per normalized `(method, route, status)` per window with its redacted response and all calls.

Keep critical flows with `reproit keep <id>`. On every `reproit check`, Repro It compares the replayed run against the recorded baseline and fails as `regression` on:
- Status change
- Changed JSON field (`$.total_cents: recorded 2900, replayed 290`) or changed text body
- Missing outbound write (SQL `INSERT`/`UPDATE`/`DELETE`, mutating Redis commands, HTTP `POST`/`PUT`/`PATCH`/`DELETE`, MongoDB writes)

Skip volatile response fields with `[check] ignore_response_fields = ["$.created_at"]`. Pass `--diff` on bug captures to inspect the redacted diff without failing the fix.

### Feature-flag flip testing (`--value`)
Replay kept checks with an in-memory value or feature flag overridden before flipping it in production:

```sh
reproit check --value opt_enabled=false
reproit <id> --value 'plan="pro"'
```

Every `recordValue` read of that name returns the overridden JSON value (even if not recorded originally). `check --value` never reports what-if runs to Repro It Cloud.

### Fault injection (`--answer`)
Inject upstream timeouts, connection refusals, or protocol errors offline to verify retry and fallback paths (see [answers.md](answers.md)):

```sh
reproit <id> --answer <call_key> fault.json   # {"error": "timeout", "after_ms": 50}
```

## CI integration

Commit `.reproit/checks/` and set the repository secret `REPROIT_KEY`.

- [ci-github-actions.yml](ci-github-actions.yml): per-service PR check running `reproit check --report --markdown >> "$GITHUB_STEP_SUMMARY"`.
- [ci-fusion-github-actions.yml](ci-fusion-github-actions.yml): cross-repo system check triggered via `repository_dispatch` using `.reproit/system.toml` with zero database services.

## Coding agents (MCP & skill)

`reproit mcp` exposes `list`, `replay`, `keep`, `check`, `trace`, and `create` (`replay`, `check`, and `trace` also accept a `values` map for `--value` overrides).

**Claude Code:**
```sh
claude mcp add reproit -- reproit mcp
```
Or add `.mcp.json`:
```json
{"mcpServers": {"reproit": {"command": "reproit", "args": ["mcp"]}}}
```
Install the agent skill by copying [skill/reproit](../skill/reproit/SKILL.md) to `.claude/skills/reproit` or `~/.claude/skills/reproit`.

**Codex:**
Add to `~/.codex/config.toml`:
```toml
[mcp_servers.reproit]
command = "reproit"
args = ["mcp"]
```
Copy [skill/reproit](../skill/reproit/SKILL.md) to `~/.codex/skills/reproit` or point to it from `AGENTS.md`.
