# Repro It SDK for Go

Records each request and job of a Go service, so that `reproit` can replay a failure offline. Without `reproit` the SDK does nothing. It needs Go 1.24 or later.

## Install

```sh
go get github.com/ReproIt/reproit-cli/sdk/go
```

The core module uses only the standard library. Each driver integration is a module of its own, so you get only the drivers that you use.

| Module under `github.com/ReproIt/reproit-cli/sdk/go` | For | Needs Go |
|---|---|---|
| (the core) | `net/http`, `database/sql`, jobs, hooks, message headers | 1.24 |
| `/reproitpgx` | pgx v5 | 1.25 |
| `/reproitredis` | go-redis v9 | 1.26 |
| `/reproitgrpc` | gRPC | 1.26 |

## HTTP servers

```go
http.ListenAndServe(addr, reproit.Middleware(mux))
```

Put `Middleware` outside your router, and outside your recovery middleware if the recovery is not part of the router.

With chi, add it after `middleware.Recoverer`, so that a panic passes through Repro It first.

```go
r.Use(middleware.Recoverer)
r.Use(reproit.Middleware)
```

With gin, wrap the engine. `gin.Recovery` stops a panic inside the engine, so add `ObservePanic` after it.

```go
router := gin.New()
router.Use(gin.Recovery(), func(c *gin.Context) {
	defer reproit.ObservePanic(c.Request.Context())
	c.Next()
})
http.ListenAndServe(addr, reproit.Middleware(router))
```

Pass `r.Context()` (gin: `c.Request.Context()`) to each call. It carries the operation.

A response with status 500 or more makes a capture. Call `reproit.SetError(ctx, err)` to give the capture the type and message of the error.

## Outbound HTTP

```go
client := &http.Client{Transport: reproit.Transport(nil)}
req, err := http.NewRequestWithContext(ctx, "GET", url, nil)
```

`Transport` adds the operation headers. It also sends loopback calls through the proxy, which Go does not do by itself.

## Databases

Use the context form of each call, such as `QueryContext`.

```go
db, err := reproit.Open("mysql", dsn)          // any database/sql driver
db := reproit.OpenDB(connector)                // or a driver.Connector
```

The wrapper adds the operation to each statement as a comment. The proxy removes it before the server sees it. This works for Postgres, MySQL, and SQL Server drivers.

For pgx:

```go
reproitpgx.ConfigurePool(config)                 // before pgxpool.NewWithConfig
db := reproitpgx.Wrap(pool)                      // Query, QueryRow, Exec, batches, Begin, COPY
db := reproit.OpenDB(stdlib.GetConnector(*cc, reproitpgx.OpenOptions()...)) // database/sql on pgx
```

`Configure`, `ConfigurePool`, and `OpenOptions` change nothing without `reproit`. With it, no pool pings idle connections.

A pool from `ConfigurePool` that connects to the Postgres proxy keeps its exec mode and statement cache: each connection holds the operation that it is lent to, and the SQL text stays the same. A warm statement takes one round trip. Call `ConfigurePool` after you set `PrepareConn`, `BeforeAcquire`, `BeforeConnect`, or `ConnConfig.Tracer`. Its tracer moves the hold to the operation of each statement, so a connection that you keep across operations stays correct. This does not cover the raw `PgConn()` methods: do not use them on a connection that you keep across operations. With `stdlib.OpenDBFromPool`, pass `reproitpgx.OpenOptions()`, and put your own options after them. With `Configure`, and with a pool that does not connect to the proxy, each statement gets a tag in its text, and pgx describes it at each use.

If `database/sql` uses the `ConnConfig` of such a pool, give it a copy that has `Configure`, so that the tagged texts stay out of the statement cache:

```go
cc := config.ConnConfig.Copy()
reproitpgx.Configure(cc)
```

For a driver that has no wrapper, tag the SQL text: `reproit.TagSQL(ctx, sql)`.

## Redis

```go
reproitredis.Instrument(client) // once, for a *redis.Client
```

## gRPC

```go
server := grpc.NewServer(grpc.UnaryInterceptor(reproitgrpc.UnaryServerInterceptor()))
pb.RegisterOrdersServer(server, service)
reproitgrpc.Replay(ctx, server) // after registration, before Serve
server.Serve(listener)

grpc.NewClient(target,
	grpc.WithUnaryInterceptor(reproitgrpc.UnaryClientInterceptor()),
	grpc.WithStreamInterceptor(reproitgrpc.StreamClientInterceptor()))
```

A unary call is recorded as a job with the name of the method, because `reproit` replays HTTP/1.1 only. Streaming calls make no capture. Add `StreamServerInterceptor` so that their database calls do not count for another operation.

## Jobs

```go
charge := reproit.NewJob("charge", func(ctx context.Context, p Order, meta reproit.JobMeta) (int, error) {
	return bill(ctx, p)
})
charge.Replay(ctx) // once, before the consumer starts

result, err := charge.Run(ctx, order, reproit.JobMeta{"attempt": "1"}) // for each message
```

`reproit.RunOp(ctx, name, payload, fn)` records one call with no registration.

For a message that you publish, tag its headers: `TagHeader` (NATS), `TagTable` (AMQP), `KafkaHeaders` (kafka-go, franz-go, confluent), and `SaramaHeaders`.

## Hooks

| Call | Use |
|---|---|
| `Now(ctx)`, `Float64(ctx)`, `NewUUID(ctx)` | Time and random values that replay gives again |
| `Env(ctx, name)` | An environment variable. Do not read secrets with it |
| `RecordValue(ctx, name, func() T)` | Any other input, such as a feature flag or a file |
| `VerifyAuth(ctx, token, verify)` | Records the claims, never the token |
| `Assert(ctx, ok, reason)`, `Unreachable(ctx, reason)`, `CaptureNow(ctx, reason)` | A capture without a failed response. Never panics |

## Limits

- **Time and random values:** only `reproit.Now`, `Float64`, and `NewUUID` replay. `time.Now`, `math/rand`, `crypto/rand`, and ID libraries do not. `Now` has microsecond precision and no monotonic reading.
- **Recorded values:** a value goes through `encoding/json`. A value with a channel, a function, a cycle, NaN, more than 100 levels, more than 4 MiB, or a non-zero unexported or `json:"-"` field is not recorded. Replay then gets a marker in place of a value. Invalid UTF-8 becomes U+FFFD. A value of type `any` replays as `map[string]any` and `float64`.
- **Concurrent writes:** do not write to a map or slice while the SDK records it. Go stops the process on a concurrent map read and write, and no SDK can recover from that. Record a copy that you made under your lock.
- **Bodies:** a request or response body over 4 MiB makes no capture. The request itself is not changed.
- **Panics:** a panic in a goroutine that your handler started ends the process, and the SDK cannot record it.
- **SQL:** `BEGIN`, `COMMIT`, and `COPY` are not tagged. A statement with no context is not tagged.
- **go-redis:** `MULTI` transactions, blocking commands, and pub/sub are not tagged. `ClusterClient` and `Ring` are not supported.
- **Kafka:** the proxy cannot attribute compressed batches.
- **HTTPS on macOS and Windows:** Go reads the CA of `reproit` from `SSL_CERT_FILE` only when the `go.mod` of your app says `go 1.27` or later. With an older version, add `godebug x509sslcertoverrideplatform=1` to `go.mod`, or set that in `GODEBUG`. Without it, outbound HTTPS calls fail while `reproit` runs.
- **Source line:** a capture names a line of your code only when that file is under the working directory.

## Develop

```sh
go test -race ./...                              # in this folder and in each reproit* module
cargo build -p reproit-cli                       # at the repository root
cd e2e && go test -count=1 ./...                 # needs Postgres and redis-server on PATH
```

The `e2e` module drives a real `reproit` binary. It fails when the binary or a tool is missing. `REPROIT_BIN` names another binary.

## Release

Each module has its own tag: `sdk/go/vX.Y.Z`, `sdk/go/reproitpgx/vX.Y.Z`, `sdk/go/reproitredis/vX.Y.Z`, and `sdk/go/reproitgrpc/vX.Y.Z`. Before the tags, set `Version` in `version.go` and the `require` line of the core in each nested `go.mod` to `X.Y.Z`. Push the core tag first.

The `replace` lines in the nested modules make a checkout build against itself. Go ignores them in your app.
