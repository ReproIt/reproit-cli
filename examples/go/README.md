# Go example

A `net/http` service with `GET /orders/{id}`. Order 2 has a negative total, so `reproit.Assert` records a capture while the response stays 200. Needs Go 1.27 and Docker.

```sh
go build -o app .
docker run -d --name orders-db -e POSTGRES_PASSWORD=secret -e POSTGRES_DB=shop -p 5433:5432 postgres:17
until docker exec orders-db pg_isready -q -h 127.0.0.1; do sleep 1; done
docker exec orders-db psql -U postgres shop -c "CREATE TABLE orders (id int PRIMARY KEY, total_cents int NOT NULL); INSERT INTO orders VALUES (1, 4900), (2, -500)"
export DATABASE_URL=postgres://postgres:secret@127.0.0.1:5433/shop PORT=3004
reproit init -- ./app
reproit proxy -- ./app & sleep 2   # record
curl localhost:3004/orders/2   # 200, and a capture is written
kill %1; docker rm -f orders-db   # stop the app and every dependency
reproit list   # copy the capture <id>
reproit <id>   # replays offline: still_fails
```

Fix it: add these lines above the `reproit.Assert` call in `main.go`, run `go build -o app .`, then replay and keep it.

```go
		total = max(total, 0)
```

```sh
reproit <id>   # fixed
reproit keep <id> --name negative-total
reproit check   # PASS, or REGRESSION if you undo the fix
```

SDK setup and hooks: [sdk/go](../../sdk/go/README.md).
