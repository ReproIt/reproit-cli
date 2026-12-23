# reproit

Repro It SDK for Rust: record a failed request and replay it offline.

## Install

```bash
cargo add reproit
curl -fsSL https://reproit.com/install.sh | sh   # the reproit CLI
```

## Quickstart

```rust
use reproit::ReproitLayer;

let app = axum::Router::new()
    .route("/orders/{id}", axum::routing::get(order))
    .layer(ReproitLayer::from_env()); // no-op if REPROIT_CONTROL is unset
// In a handler: let sql = reproit::tag_sql("SELECT ...");
```

```bash
export DATABASE_URL=postgres://...             # your real server
reproit init -- ./target/release/app           # once per project
reproit proxy -- ./target/release/app          # record
reproit list                                   # find the capture id
reproit <id>                                   # replay offline
```

The proxy sets `REPROIT_CONTROL` for the app. See [setup](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#setup) for a full Axum app and outbound headers.

## Background jobs

```rust
let charge = reproit::job("charge", |order: Order, meta: reproit::JobMeta| async move {
    charge_order(order, meta).await
});
charge.replay().await; // before the consumer loop
charge.run(order, [("id", message_id)]).await?; // in the consumer loop
```

Give the queue its own URL variable, such as `QUEUE_URL`, which the proxy does not rewrite. See [background jobs](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#background-jobs).

## Links

- [SDK documentation](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md)
- [Cloudflare Workers](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#cloudflare-workers-and-vercel-edge) (`edge` feature)
- [Examples](https://github.com/ReproIt/reproit-cli/tree/main/examples)
- [Source](https://github.com/ReproIt/reproit-cli)

MIT license.
