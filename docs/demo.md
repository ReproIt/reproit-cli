# Demo: a billing outage across two services

This is a 3-minute stage run of `reproit trace`. One command runs it:

```sh
examples/multi-service/demo.sh
```

The script needs Rust, Node.js 24 or later, `uv`, `jq`, and the Postgres and Redis server
binaries (`initdb`, `pg_ctl`, `psql`, `redis-server`). It starts its own Postgres and Redis in a
temporary folder and uses ports 8101, 8102, and 8103. It stops at the first unexpected result and
exits with a non-zero code, so it is also the golden end-to-end test of trace replay.

## The system

Two services in separate folders with no shared code:

| Service | Stack | Work for one webhook |
|---|---|---|
| `checkout-api` | Node.js, Hono, `withReproit(app.fetch)` | reads the order from Postgres, marks the Stripe event in Redis (`SET NX`), calls billing-svc |
| `billing-svc` | Python, FastAPI, `ReproItMiddleware` | reads the tax rate from Postgres, takes the next invoice number from Redis (`INCR`), reads the customer from the Stripe API |

`stripe-mock.py` stands in for the Stripe customers API. Each service runs behind its own
`reproit proxy`, with its own key and its own capture folder. `checkout-api` lists billing-svc in
`[trace] internal_hosts`, so its call to billing-svc carries `x-reproit-trace` and
`x-reproit-parent`.

## What to say at each step

1. **Production.** Two Stripe webhooks come in. The first order's customer has a coupon and gets
   HTTP 200. The second customer has no coupon. Stripe sends `"discount": null` for that
   customer, billing-svc fails with a `TypeError`, and checkout-api answers 500. The outage
   cascades.
2. **The captures.** Each service wrote its own redacted, encrypted capture. `reproit list` in
   each folder shows the same trace ID, which the edge service made and the header carried.
3. **Stop everything.** Postgres, Redis, and the Stripe API stop.
4. **Replay the trace.** `reproit trace <trace_id>` in `checkout-api` starts both services behind
   replay proxies, in about a second:

   ```text
   trace d5e5...06fc: still_fails (2 services, upstream_sockets 0)
   client -> checkout-api: 500 -> still_fails
   checkout-api -> billing-svc: 500 -> still_fails
     f-... still_fails: status 500: TypeError: 'NoneType' object is not subscriptable at app.py:42
   ```

   The call from checkout-api to billing-svc goes live to the local billing-svc. Every
   Postgres, Redis, and Stripe call comes from the captures. No socket goes to a real service.
5. **Fix only billing-svc.** Treat a missing discount as 0 percent. Replay again:
   `checkout-api -> billing-svc: 200 -> fixed`, and checkout-api is fixed with it.
6. **Keep it.** `reproit keep <trace_id>` replays once more and writes both captures to
   `checkout-api/.reproit/checks/trace-<trace_id>/`, each sealed with its own service's key.
   `reproit check` gives `PASS`.
7. **Regression.** Revert the fix. `reproit check` gives `REGRESSION trace <trace_id>` and
   names billing-svc.

The script removes the kept check at the end, so each run starts clean.

## Second act: tail capture

The script then runs a second case. Order 43 has a customer whose coupon is 150 percent off.
billing-svc answers 200 with a negative amount, and checkout-api fails on it. billing-svc has
no failure, but `[trace] tail_capture_secs` keeps its request in memory. Both services use one
sink folder, so the failure capture of checkout-api leaves a `.flush-<trace_id>` marker there.
billing-svc sees it and writes its 200 as a `success` capture. `reproit trace` replays both
offline (`still_fails`). Clamping the coupon in billing-svc gives `fixed`.
