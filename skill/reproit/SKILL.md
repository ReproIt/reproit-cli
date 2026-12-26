---
name: reproit
description: Use with the reproit MCP server to reproduce and fix production bugs that reproit captured, to write verified bug capsules for pull requests, and to write success checks for happy-path requests.
---

# reproit

reproit replays a captured request offline (no upstream socket). Use the MCP tools `list`, `show`,
`replay`, `keep`, `check`, `trace`, and `create`. A bug replay returns `still_fails`, `fixed`,
or `diverged`. A success check replay returns `pass`, `regression`, or `diverged`. `diverged` means the app made a call that has no recorded answer. The output
names the call key and gives a snippet. Add that answer, then run the same tool again.

Rules:
- Never weaken a check to make it pass. Fix the code, not the capture, the spec, or the
  assertion.
- Do not call `keep` before `replay` says `fixed` (or a success check says pass).
- End with `check`. Every line must be PASS.
- A `pass` of a success check means `UNCHANGED`, not correct. Verify the expected behavior.
- If `diverged` has a `hint` about startup, move migrations and warmup queries out of app boot, or
  skip them when `REPROIT_MODE=replay`. Do not add answers for them.

## A. Reproduce and fix a bug

1. `list` with `{}`. Pick a failed id (`f-...`). Lines show `[bug]` or `[success]` before the name.
2. `replay` with `{"id": "f-..."}`. Expect `still_fails`. If it says `fixed`, the bug is
   already gone or depended on uncaptured in-process state. Stop and say so.
3. `show` with `{"id": "f-..."}`. Read the request body and the recorded rows: a null, an empty
   result, or an unexpected value is often the cause. `[REDACTED]` and `tok_...` are masked.
4. Read the error, the frames, and the status. Find the cause in the code and fix it for every
   recorded value, not only for the first row.
5. `replay` again. On `diverged`, call `replay` with `answers: [{"key": "<call key>",
   "file": "answer.json"}]`, using the answer the output names. Repeat until `fixed`.
6. `keep` with `{"id": "f-..."}`. Commit `.reproit/checks`.
7. `check` with `{}`. For a request across services, use `trace` with `{"trace_id": "..."}`.

## B. Write a verified bug capsule for a PR

Use this when the bug was never recorded (a bug report or a test case).

1. Call `create` with `{"spec": {"request": {"method": "POST", "path": "/checkout",
   "headers": {"content-type": "application/json"}, "body": {"amount": 1000}},
   "calls": {}, "expect_failure": {"status": 500}}}`.
2. On `diverged`, copy the snippet into `calls` and call `create` again. Repeat.
3. It is sealed only if the request fails offline (`still_fails`, upstream_sockets 0). If
   `create` refuses with "did not reproduce a failure", your spec is wrong. Change the
   request or the calls. Do not change `expect_failure` to match a pass.
4. Fix the code. `replay` the new id until `fixed`, then `keep`, then `check`.

## C. Write a success check

A success check is a passing request that must keep passing.

1. Call `create` with `{"success": true, "spec": {"request": {"method": "GET",
   "path": "/orders/7"}, "calls": {}, "name": "orders-happy-path"}}`. You can put
   `"success": true` in the spec instead.
2. On `diverged`, add the named snippet to `calls` and call `create` again. Repeat.
3. It is published only if offline replay gives a 2xx status and no `reproit.assert`
   violation. Otherwise `create` refuses (exit 2). Fix the spec so the path is valid. Do not
   drop assertions.
4. `keep` the id at once (a passing success check is kept without a fix). Then `check`.
5. `list` with `{"success": true}` shows only success checks. Replay says pass or regression.
   On regression, fix the code and never edit the success check.
6. A success check kept from a sampled capture also compares the response and the writes. The
   `behavior` field of `replay` and `check` lists the status, the JSON `fields` (`$.path`,
   recorded, replayed), the `body`, and the `missing_writes`. Fix the code so it answers and
   writes as recorded. If a field changes by design (a timestamp), put its path in
   `[check] ignore_response_fields` in `.reproit/config.toml`. Pass `{"diff": true}` to see the
   diff of a bug capture too.

## D. Test a flag or config flip before production

1. The app must read the flag through the record hook (`recordValue`, `record_value`,
   `RecordValue`) under a name, for example `opt_enabled`.
2. Call `check` with `{"values": {"opt_enabled": false}}`. Every read of the name gets the
   value, on every kept check. `replay` and `trace` take the same `values` object.
3. A `regression` with a `behavior` diff, or a crash, shows what the flip breaks. Report it.
   Do not keep or edit checks for a flip: `values` is never stored.
