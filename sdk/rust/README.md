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

For Cloudflare Workers, enable the `edge` feature to record in process.

## Needs the CLI

This crate needs the `reproit` CLI:

```sh
curl -fsSL https://reproit.com/install.sh | sh
```

## More

Docs, examples, and source: https://github.com/ReproIt/reproit-cli

MIT license.
