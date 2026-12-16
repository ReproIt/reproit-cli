# Multi-service example: a billing outage across two services

A Stripe webhook hits `checkout-api` (Node.js, Hono). It calls `billing-svc` (Python, FastAPI). A customer with no coupon makes billing fail with a `TypeError`, so checkout fails too. `stripe-mock.py` stands in for the Stripe API.

```sh
./demo.sh   # about 3 minutes, exits non-zero on the first surprise
```

It needs Rust, Node.js 24+, `uv`, `jq`, and the Postgres and Redis binaries (`initdb`, `pg_ctl`, `psql`, `redis-server`). It starts its own Postgres and Redis in a temporary folder and uses ports 8101, 8102, and 8103. The script is also the end-to-end test of `reproit trace`.

Each service runs behind its own `reproit proxy` with its own key and capture folder. `checkout-api` lists billing in `[trace] internal_hosts`, so its call carries the trace headers. Read `demo.sh` for the exact commands of each step.

What the script does:

1. Sends two webhooks. Order 41 returns 200. Order 42 (no coupon) returns 500.
2. Stops Postgres, Redis, and the Stripe mock. `reproit list` in each folder shows the same trace ID.
3. Replays both services offline from `checkout-api/`:

```sh
reproit trace <trace_id>   # checkout-api -> billing-svc: 500 -> still_fails, upstream_sockets 0
```

4. Fixes only billing (a missing discount means 0 percent). The same command now prints `fixed`.
5. Keeps and checks the trace, then reverts the fix to show the regression:

```sh
reproit keep <trace_id> --name "billing cascade"
reproit check   # PASS, then REGRESSION trace ... after the revert
```

A second case, order 43 with a 150 percent coupon, shows tail capture. Billing answers 200 with a negative amount and only checkout fails. `[trace] tail_capture_secs` makes billing save its 200 as well, so the trace replays both. See [traces](../../docs/traces.md).
