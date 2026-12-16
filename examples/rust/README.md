# Rust example

An axum service with `GET /orders/{id}`. Order 2 has a negative total, so `reproit::assert` records a capture while the response stays 200. Needs Rust and Docker (and Node.js for the fake tax service).

```sh
cargo build
docker run -d --name orders-db -e POSTGRES_PASSWORD=secret -e POSTGRES_DB=shop -p 5433:5432 postgres:17
until docker exec orders-db pg_isready -q -h 127.0.0.1; do sleep 1; done
docker exec orders-db psql -U postgres shop -c "CREATE TABLE orders (id int PRIMARY KEY, total_cents int NOT NULL); INSERT INTO orders VALUES (1, 4900), (2, -500)"
node -e "require('http').createServer((q,s)=>s.end('{\"rate\":0.19}')).listen(9100,'127.0.0.1')" &   # fake tax service
export DATABASE_URL=postgres://postgres:secret@127.0.0.1:5433/shop TAX_URL=http://127.0.0.1:9100 PORT=3002
reproit init -- ./target/debug/reproit-rust-starter
reproit proxy -- ./target/debug/reproit-rust-starter & sleep 5   # record
curl localhost:3002/orders/2   # 200, and a capture is written
kill %1 %2; docker rm -f orders-db   # stop the app and every dependency
reproit list   # copy the capture <id>
reproit <id>   # replays offline: still_fails
```

Fix it: add this above the `reproit::assert` call in `src/main.rs`, run `cargo build`, then replay and keep it.

```rust
    if total < 0 {
        return Json(json!({ "error": "negative total" }));
    }
```

```sh
reproit <id>   # fixed
reproit keep <id> --name negative-total
reproit check   # PASS, or REGRESSION if you undo the fix
```

SDK setup and hooks: [docs/sdks.md](../../docs/sdks.md).
