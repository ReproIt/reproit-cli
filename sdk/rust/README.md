# reproit

Repro It SDK for Rust. It tags each request and database call so a failed request can be replayed offline.

## Install

```sh
cargo add reproit
```

## Quickstart (Axum)

```rust
use reproit::ReproitLayer;

let app = axum::Router::new()
    .route("/orders/{id}", axum::routing::get(order))
    .layer(ReproitLayer::from_env()); // no-op if REPROIT_CONTROL is unset
// In a handler: let sql = reproit::tag_sql("SELECT ...");
```

Start the app with the proxy, with your real servers in the environment:

```sh
DATABASE_URL=postgres://... reproit proxy -- ./target/release/app
```

## Jobs

Register each queue or cron handler, then call `replay` before the consumer starts. In a job
replay, `replay` runs the recorded job and exits. In all other cases it does nothing.

```rust
let charge = reproit::job("charge", |order: Order, meta: reproit::JobMeta| async move {
    charge_order(order, meta).await
});
charge.replay().await;
// In the consumer loop:
charge.run(order, [("id", message_id)]).await?;
```

A queue connection needs its own variable, for example `QUEUE_URL`, which `reproit proxy` does
not rewrite.

For Cloudflare Workers, enable the `edge` feature to record in process.

## Needs the CLI

This crate needs the `reproit` CLI:

```sh
curl -fsSL https://reproit.com/install.sh | sh
```

## More

Docs, examples, and source: https://github.com/ReproIt/reproit-cli

MIT license.
