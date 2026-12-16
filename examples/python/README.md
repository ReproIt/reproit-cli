# Python example

A FastAPI service with `GET /orders/{id}`. Order 2 has a negative total, so `assert_invariant` records a capture while the response stays 200. Needs Python 3.12+, `uv`, and Docker.

```sh
uv sync
docker run -d --name orders-db -e POSTGRES_PASSWORD=secret -e POSTGRES_DB=shop -p 5433:5432 postgres:17
until docker exec orders-db pg_isready -q -h 127.0.0.1; do sleep 1; done
docker exec orders-db psql -U postgres shop -c "CREATE TABLE orders (id int PRIMARY KEY, total_cents int NOT NULL); INSERT INTO orders VALUES (1, 4900), (2, -500)"
export DATABASE_URL=postgres://postgres:secret@127.0.0.1:5433/shop PORT=3001
reproit init -- uv run app.py
reproit proxy -- uv run app.py & sleep 5   # record
curl localhost:3001/orders/2   # 200, and a capture is written
kill %1; docker rm -f orders-db   # stop the app and every dependency
reproit list   # copy the capture <id>
reproit <id>   # replays offline: still_fails
```

Fix it: add these lines above the `assert_invariant` call in `app.py`, then replay and keep it.

```python
    if row["total_cents"] < 0:
        raise HTTPException(status_code=422)
```

```sh
reproit <id>   # fixed
reproit keep <id> --name negative-total
reproit check   # PASS, or REGRESSION if you undo the fix
```

SDK setup and hooks: [docs/sdks.md](../../docs/sdks.md).
