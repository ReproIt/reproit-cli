# Demo: a redelivered Stripe webhook bills twice

Stripe delivers webhooks at least once. This small Node.js service (Hono and Postgres) gets
`customer.subscription.updated` when a customer moves from a $29 plan to a $99 plan. It bills
the proration for the rest of the period with `POST /v1/invoiceitems`.

The bug: the handler marks the event as processed only after the Stripe call. When Stripe
sends the same event again, the handler creates a second invoice item, and the customer pays
twice. The handler answers 200 both times, so Stripe and your error tracker see nothing.

One line finds it:

```js
assert(rows.length === 1, `event ${event.id} billed twice: ${invoiceItem.id} is a second charge`);
```

`assert` from `@reproit/node` never throws. Production keeps its 200, and Repro It writes a
redacted, encrypted capture of the request with every Postgres and Stripe call in it.

## Run it

```sh
examples/demo-stripe-webhook/demo.sh
```

It needs Rust, Node.js 24 or later, `jq`, `patch`, and the Postgres and Redis server binaries
(`scripts/e2e-services.sh` starts them in a temporary folder). It uses no real Stripe account and
no network: `stripe-mock.mjs` stands in for the Stripe API, and the key is the placeholder
`sk_test_placeholder`. Proxy ports are 7610 to 7615. With a warm build, a run takes a few
seconds. It stops at the first unexpected result with a non-zero exit code.

## What it shows

1. **Record.** `reproit proxy -- node server.mjs` runs the service. The script sends the event,
   then sends it again. Both deliveries get HTTP 200. The second one makes `ii_demo0002` and
   fails the assert, so `reproit list` shows one capture.
2. **Replay offline.** Postgres and the Stripe mock stop. `reproit <id>` replays the redelivery
   from the capture: `still_fails` with `upstream_sockets 0`.
3. **Success check.** `reproit create success-spec.json --success --name webhook-happy-path`
   replays one normal delivery from the spec, with the Stripe and Postgres replies in `calls`.
   It is published only because the app answers 2xx and no assert fails.
4. **Fix.** `fix.patch` claims the event in Postgres before the Stripe call, and releases the
   claim if Stripe fails. `reproit <id>` gives `fixed`. `reproit keep` keeps both captures as
   checks, and `reproit check` gives:

   ```text
   PASS [bug] f-...
   PASS [success] webhook-happy-path (f-...)
   PASS (2 checks)
   ```

5. **Regressions.** With the fix reverted, `reproit check` gives `REGRESSION [bug]` (exit 1).
   With a change that reads the deprecated `subscription.plan` field, the handler fails on every
   delivery, and `REGRESSION [success] webhook-happy-path` catches it.

The script restores `server.mjs` and removes the kept checks at the end, so each run starts
clean. In a real project you commit `.reproit/checks/` and run `reproit check` in CI.

## Files

| File | Contents |
|---|---|
| `server.mjs` | The webhook handler, with the bug |
| `fix.patch` | The fix |
| `stripe-mock.mjs` | A local stand-in for `POST /v1/invoiceitems` |
| `event.json` | The `customer.subscription.updated` event that the script sends twice |
| `success-spec.json` | The happy path for `reproit create --success` |
| `demo.sh` | The end-to-end run |
