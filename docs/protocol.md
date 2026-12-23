# Repro It protocol

The contract between the `reproit` binary, its wire proxies, and the four shims. The Rust types in `crates/record` are the source of truth for every JSON shape.

## Processes

```text
app (with shim) --NDJSON--> control server  \
app --HTTP_PROXY--------->  HTTP proxy       |  one `reproit` process
app --DATABASE_URL------->  Postgres proxy   |  (engine + proxies)
app --REDIS_URL---------->  Redis proxy      |
app --NATS_URL, AMQP_URL,->  broker proxies  /
       KAFKA_BROKERS
```

- `reproit proxy [-- <argv>...]` records. It forwards every call upstream and writes a capture per failed inbound request. It starts the app with the environment below: the `-- <argv>` when given, else `[app] command` from the project root. With neither, it prints that environment.
- `reproit <id>` replays. Proxies listen on ephemeral ports with no upstream. It starts `[app] command`, sends the recorded request, and reports.

## Environment given to the app

| Variable | Value |
|---|---|
| `REPROIT_MODE` | `record` or `replay`. A shim without `REPROIT_CONTROL` does nothing |
| `REPROIT_CONTROL` | `127.0.0.1:<port>` of the control server. It has no authentication, so `[proxy] control` must be a loopback address |
| `HTTP_PROXY`, `HTTPS_PROXY` (and lowercase) | `http://127.0.0.1:<port>` |
| `NO_PROXY`, `no_proxy` | Replay: empty. Record: `[proxy] no_proxy` (default empty) |
| `NODE_USE_ENV_PROXY` | `1` |
| `[env] database` (`DATABASE_URL`) | Upstream URL pointed at the Postgres proxy. `sslmode` and `channel_binding` become `disable`, `ssl` and `sslnegotiation=direct` go |
| `PGCHANNELBINDING`, `PGSSLMODE` | `disable`, and `prefer` (`disable` with no local CA) when `PGSSLMODE` was set to another mode than `disable`. Only with a Postgres URL |
| `[env] redis` (`REDIS_URL`) | Pointed at the Redis proxy. `rediss://` becomes `redis://` |
| `[env] mysql` (`MYSQL_URL`) | Pointed at the MySQL proxy. `ssl-mode` becomes `DISABLED`, `sslmode=disable`, `ssl=false`, and `sslaccept` goes |
| `[env] mssql` (`MSSQL_URL`) | A URL or an ADO.NET string, pointed at the SQL Server proxy. Only the server host and port change. `Encrypt` becomes `False` (see docs/config.md) |
| `[env] mongodb` (`MONGODB_URL`) | Pointed at the MongoDB proxy, no `tls*`/`ssl`/`replicaSet`, `directConnection=true`. `mongodb+srv://` and a host list become one host, the primary at start. Replay also drops user and `auth*` |
| `[env] nats` (`NATS_URL`) | Pointed at the NATS proxy |
| `[env] amqp` (`AMQP_URL`) | Pointed at the AMQP proxy. `amqps://` becomes `amqp://` |
| `[env] kafka` (`KAFKA_BROKERS`) | One bootstrap `host:port`, replaced by the Kafka proxy address. A list is refused |
| Backend URLs in replay | Set when the recorded app got the variable or when the capture or an answer calls that backend. An older capture does not say which variables the app got, so there `[env]` renaming a variable also sets it. An authored capture gets all of them. Otherwise replay removes the variable, also one in the shell of `reproit`, as in record |
| Backend URL scheme and database in replay | The recorded ones: the capture keeps the scheme and path of each backend URL, never the user, password, host, or query. With none recorded, Postgres uses `postgresql://` and MongoDB the database of its recorded calls. The fallback login is `reproit:reproit` on port 1 |
| `NODE_EXTRA_CA_CERTS`, `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE` | `.reproit/ca-bundle.pem` when HTTPS interception is on |
| `PORT` (`[app] port_env`) | Replay only: a free port for the app. Replay also puts it in the app command: `$PORT`, `${PORT}`, and the number in `--port N`, `-p N`, `--bind host:N`, `-b host:N`, and `--urls http://host:N` |
| `REPROIT_INTERNAL_HOSTS` | Comma-separated `[trace] internal_hosts`. Empty means none |
| `REPROIT_REPLAY_JOB`, `REPROIT_REPLAY_OP` | Job replay only: the job name and recorded op ID |

Record mode takes upstream URLs from its own environment and relays startup and auth bytes unchanged.

## Control frames

One JSON object per line (UTF-8, max 8 MiB). A shim uses one loopback TCP connection per process, and the Python ASGI middleware uses one more for each running event loop. An op's `start` and `end` always go on the same connection. Each shim frame has an `id` unique on the connection, echoed in the reply.

| Shim sends | Record reply | Replay reply |
|---|---|---|
| `{"id":1,"t":"hello","sdk":"node","version":"0.1.0"}` | `{"id":1,"t":"hello","mode":"record"}` | same, `"replay"` |
| `{"id":2,"t":"start","op":"<op>","req":{"method":"GET","target":"/x?a=1","headers":[["host","a"]],"body":{"text":""}}}` | `{"id":2,"t":"ok"}` | `{"id":2,"t":"ticks","ticks":{...}}` |
| `{"id":3,"t":"end","op":"<op>","outcome":{"status":500,"error":{"kind":"TypeError","message":"...","frame":"server.js:22"}},"ticks":{...}}` | `{"id":3,"t":"ok"}` | same |
| anything invalid | `{"id":n,"t":"error","message":"..."}` | same |

- **`start` extras:** optional `"trace"` and `"parent"`. A trace ID is 1 to 64 chars of `[A-Za-z0-9_-]`. Shims make it as 32 lowercase hex from the OS random source. In job replay the `ticks` reply also holds `"payload":{"text":"..."}` and, when recorded, `"metadata":[["id","7"]]`.
- **`capture_response`:** a record `start` reply may add `"capture_response":true`. Only then does the shim buffer that op's response (replay always does) and send it in `outcome.response`: `{"status":200,"headers":[[...]],"body":{"text":"..."}}`. Over 4 MiB, no `response` is sent.
- **`capture_reason`:** an outcome may add `"capture_reason"` (max 1,000 chars, cut by the shim). It makes the op a failure like a 5xx.
- **Bodies:** `{"text":"..."}` for UTF-8, else `{"b64":"..."}`, max 4 MiB. Over the limit the shim sends no `start` and the request runs unrecorded.
- **Waiting:** the shim waits for the `start` reply before the handler runs. Record waits at most 2 s, then runs without Repro It (fail open). Replay fails the request with 500 if ticks do not come (fail closed).
- **`end`** is fire-and-forget. Record sends the ticks read. Replay sends `"ticks":{}`. The shim sends it before the last byte of the response, or before the job function returns, because a signal can end the process as soon as the client or the queue has the result. Only a streamed response in Node.js can end before its `end`. When the app drops an op (a timeout, a cancelled task), the shim still sends `end`: status 500 for a job, and 499 in Rust for a request whose client went away.
- **Exit:** the engine reads a closed connection to its end, also when its replies no longer reach the app. So no `end` that the app sent before it exited is lost.
- **Connection close** (EOF, reset, error) means the app ended. Each open op becomes a capture with `"status":"process_crashed"` and error kind `process_crashed`, holding the calls recorded before the close, `boot`, and `support`, but no ticks. Counted in `crashed`. After `reproit proxy` passes a stop signal (SIGINT, SIGTERM) to the app, open ops are dropped instead and counted in `dropped_at_stop`, because the app ended on that signal. Replay ignores a close. A capture without `status` is `"failed"`.

### Ticks

`{"clock":[1765800000000.5],"rand":[0.25],"uuid":["..."],"env":{"NAME":"v"},"auth":[...],"values":{"flags":[{"beta":true}]}}`. Every field is optional.

| Field | Content |
|---|---|
| `clock` | Unix ms as float |
| `rand` | Values in `[0, 1)` |
| `env` | `null` means unset |
| `auth` | Claims of each verify-auth call, `null` for a failed check |
| `values` | Name to list of record-value reads in order |

Limits: at most 100,000 entries in total. A `values` name is 1 to 256 bytes with no control char, and its list is not empty. Each value is at most 4 MiB as compact JSON. Captures over a limit are dropped (`dropped_too_large`). Values are redacted like HTTP bodies.

### Record filters

- `[record] ignore_paths`: exact path match, query ignored. `start` gets `ok` but no op opens (`ignored_requests`). Entries start with `/`, have no `?`, `#`, or space, max 256 bytes, max 64 entries. Empty tracks all.
- `[record] cooldown_secs` (default 60, 0 off): one capture per shape per window. Shape: method, route (path without query, with ID segments as `:id`), status, error kind, and assert reason. The trace ID and the error message are not part of it. Held back captures count in `suppressed_duplicates` with a warning at exit. Notices use the same shape.

## What a shim does

1. **Inbound:** make the op ID, send `start`, run the handler with the op ID in async context, send `end` with status and error identity. Record op ID: 16 lowercase hex from the OS random source. Replay op ID: the `x-reproit-op` header. Error identity: `kind` (exception type), `message`, and `frame` (first app frame as `path:line`, or `null`). The request body is captured and passed through unchanged.
2. **Trace:** record takes `x-reproit-trace` when valid, else makes one (edge service), and `x-reproit-parent` when valid. Replay uses the trace header or a new one. The engine ignores trace and parent in replay.
3. **Ticks** (only inside an op): clock, random, UUID v4, and `env(name)`. Record appends. Replay serves in order. When a list runs out, clock repeats its last value, random and UUID come from a PRNG seeded with the op ID, and env reads the real variable.
4. **Verify-auth:** record runs the check and appends its claims (never the token), or `null`. Replay returns the next claims without calling the check. `null` or an empty list throws the shim's auth replay error.
5. **Record-value:** record calls `f` and appends its JSON result (`null` if not serializable) to `values[name]`. Replay returns the next value without calling `f`. A spent list or unknown name calls `f`. .NET checks the value against `T` and falls back to `f`. Outside an op it only calls `f`. No extra frame: values travel in `start` and `end`.
6. **Outbound:** inside an op, HTTP calls get `x-reproit-op: <op>`. Calls to an internal host also get `x-reproit-trace` and `x-reproit-parent`. Host match ignores case. An entry without a port matches every port. A URL without a port uses 80 or 443. IPv6 uses brackets (`[::1]:8001`). `tagSql(sql)` returns `/*reproit:<op>*/ <sql>` inside an op, else `sql`.
7. **Jobs:** record makes a new op (trace and parent from the current op, if any) and sends `start` with `"req":{"method":"JOB","target":"/<name>","headers":[["id","7"]],"body":{"text":"<payload JSON>"}}`. `headers` is the metadata. The engine moves both into the capture field `job` (`{"name","payload","metadata"}`), and HTTP captures have no such field. `end` has status 200, or 500 with the error identity. A passing job sends its result as `response` with status 200, no headers, and the JSON as body, under the rules of `capture_response`. Replay: when `REPROIT_REPLAY_JOB` equals `name`, the first call uses `REPROIT_REPLAY_OP` and the payload and metadata from the ticks reply. The replay function (`replayJobs`) makes that call itself, waits for the reply to `end`, and exits 0. Replay sends no HTTP request and waits for the job's `end`. A job that never sends `start` is an error with no verdict. Cloud gets the route `job:<name>`.
8. **`captureNow(reason)`:** marks the op (first reason wins) and sends it as `capture_reason`, even on 2xx. No effect outside an op.

Shims never patch drivers unless an opt-in tagger is on ([sdks.md](sdks.md#attribution)). Node skips named statements and `pg.Query` objects, Python skips t-strings, `copy()`, and `stream()`. Any shim or socket error in record mode runs the handler as if Repro It were absent.

## Wire proxies

| Proxy | One call is | Notes |
|---|---|---|
| Postgres v3 | Client messages up to `Sync`, one `Query`, or a prepare-only trip ending in `Flush` | `SSLRequest` gets `N`. Strips the first `/*reproit:<op>*/ ` from `Query` and `Parse`. A `Bind` takes its statement's `Parse` tag |
| Redis RESP2/3 | One command and its reply | `REPROIT.OP <op>` tags the next command. Answered `+OK` in reply order, never forwarded. Malformed tag gets `-ERR` |
| MySQL 4.1 | `COM_QUERY`, `COM_STMT_PREPARE`, `COM_STMT_EXECUTE` and full reply | Greeting offers no TLS, compression, optional metadata, or query attributes. Auth relayed. Execute takes its prepare's tag. Ping, init DB, reset, close relayed unrecorded. Replay accepts any credentials |
| MongoDB `OP_MSG` | One command and reply (`requestID`/`responseTo`) | Tag is `comment` (`reproit:<op>` or starting with `/*reproit:<op>*/`), removed before forwarding. `hello` replies lose `hosts`, `passives`, `arbiters`, `primary`, `me`, `compression`, `topologyVersion`. `OP_COMPRESSED` and exhaust streams fail open. Checksums not verified |
| HTTP/1.1 | One request | Forward proxy, and `CONNECT` interception when `.reproit/ca.pem` exists. Removes `x-reproit-op` |
| NATS | One `PUB` or `HPUB`. With a reply subject (JetStream publish, request) also the `MSG`/`HMSG` reply | `CONNECT` credentials are relayed, never recorded. `SUB` to `_INBOX.*` pairs replies. Any other `SUB` (a consumer), `tls_required`, and oversized or bad lines fail open. Header `reproit-op` or `x-reproit-op` tags the publish. Replay sends its own `INFO`, answers `PING`, and sends the recorded reply to the new inbox |
| AMQP 0-9-1 | One `Basic.Publish` with its content, and its `Basic.Ack`/`Nack` in confirm mode | Handshake, channel, declare, and bind methods are relayed, never recorded (`Connection.StartOk` credentials stay out). Header `reproit-op` or `x-reproit-op` tags the publish. `Basic.Consume`, `Basic.Get`, `Basic.Deliver`, `Basic.Return`, `Tx.Select`, and oversized or bad frames fail open. Replay answers the handshake, declares, and confirms itself |
| Kafka | One `Produce` request (v3 to v8, uncompressed record batches) and its response. `acks=0` has none | `ApiVersions` replies are capped to the versions the proxy reads. `Metadata` replies point every broker at the proxy, so the client never bypasses it. Record header `reproit-op` or `x-reproit-op` tags the produce. Consumer and SASL APIs (`Fetch`, `JoinGroup`, `SyncGroup`, `Heartbeat`, offsets, `SaslHandshake`), compressed batches, and other versions fail open. Replay answers `ApiVersions`, `Metadata` (one partition per topic), and `InitProducerId` itself |
| HTTP/2 | One stream and its trailers | h2c with prior knowledge on the proxy port or inside `CONNECT`, or TLS ALPN `h2` (record offers it only when the origin does). Same call key as HTTP/1.1. gRPC binary messages and `grpc-status` trailers replay exactly. Streams share one upstream connection |

- **Upstream TLS (record):** a TLS URL option makes the proxy open TLS upstream while the app talks plaintext on loopback. Certificates are checked with host name match: databases, caches, and brokers against the Mozilla and system roots and `[proxy] upstream_ca`, HTTPS upstreams against the Mozilla roots and `upstream_ca` only. Postgres follows libpq modes (see [config.md](config.md#postgres-tls)): `require` does not check the certificate, and fails with `08001` if the server answers `N`. An app that sends `SSLRequest` gets `S` and a certificate of the local CA, or `N` when TLS is only preferred and the server has none. Replay never opens upstream sockets.
- **Idle:** `[proxy] idle_timeout_secs` (default 300) closes a connection with no bytes either way.
- **Fail open:** a frame the proxy cannot parse stops recording that connection and relays its bytes.
- **Broker call keys** cover the subject (NATS), exchange and routing key (AMQP), or topic and record keys (Kafka), and the payload. They leave out headers, partitions, reply inboxes, timestamps, and producer IDs. A changed payload diverges. A publish that replay never makes is a missing write.
- **MongoDB call keys** leave out `lsid`, `$clusterTime`, `txnNumber`, `$readPreference`, `recoveryToken`, `readConcern.afterClusterTime`, and the tag, and zero every `ObjectId`. Same-key calls replay in recorded order.
- **`support` list** (reusable in replay): Postgres prepare-only trips, Redis setup (`HELLO`, `AUTH`, `SELECT`, `CLIENT`, `PING`, `READONLY`), MySQL prepares and greeting, MongoDB `hello`, `isMaster`, `ping`, `buildInfo`, `endSessions`, and driver session SQL (`SELECT @@max_allowed_packet`, `SELECT version()`, `SHOW`, `pg_type` lookups, `DISCARD`, `DEALLOCATE`, `RESET`, `UNLISTEN`, `CLOSE ALL`, and untagged `SET`/`set_config`). MongoDB logins are not recorded.

## Attribution in record mode

| Call | Goes to |
|---|---|
| Tagged with an in-flight op | That op |
| Untagged, one op in flight | That op |
| Untagged, none in flight | `boot` before the first op, else dropped (`dropped_unattributed`) |
| Untagged, two or more in flight | All in-flight ops become ambiguous: no capture, `dropped_ambiguous`, and `ambiguous_by_protocol` |

When `dropped_ambiguous > 0`, `reproit proxy` prints (on first occurrence per protocol and after the exit stats):

```text
WARNING: 3 failed requests were dropped: untagged concurrent redis traffic made them
ambiguous. Use instrumentPg(pg) or instrumentRedis(Redis) in Node, PgConnection or
instrument_redis() in Python. See docs/sdks.md#attribution.
```

Stats go to the sink as `stats-<record ID>.json.sealed` at start, at most every 5 s while ambiguity changes, and at exit. The record ID is random and stays in `.reproit/record-source`, so a restart clears its warning. Delete the object of a retired copy. With the Cloud sink, stats stay in the local cache and never reach Cloud. `reproit list` sums all stats objects that it can see and shows the same warning.

## Replay and matching

1. Before the request, calls match `boot`. During it, the op's `effects`. After it ends, unmatched calls get an error but no divergence.
2. A call with key `k` takes, in order: an `--answer k` file, the capture's own answer (authored captures), the first unused effect `k`, or a `support` effect `k`. Connection setup calls get a neutral reply. Anything else diverges.
3. On divergence the app gets a protocol error (Postgres `XX000`, Redis `-ERR reproit replay diverged`, MySQL ERR 1105, MongoDB `{ok: 0, errmsg: "reproit replay diverged", code: 1}`, HTTP 599, NATS `-ERR` or a 503 no-responders reply, AMQP `Basic.Nack` in confirm mode, Kafka error 2 per partition) and the result is:

```json
{"result":"diverged","id":"f-...","upstream_sockets":0,
 "diverged":{"actual":{"key":"pg:select:...","call":{...}},
             "expected":{"key":"pg:select:...","call":{...}},
             "answer":"reproit f-... --answer pg:select:... answer.json"}}
```

`expected` is the first unused effect of the same protocol, or `null`. Secrets in shown calls become `[REDACTED]` in every output.

## Results and exit codes

| Result | Meaning | Exit |
|---|---|---|
| `fixed` | Status under 500, no unhandled exception (`process_crashed` capture: 2xx) | 0 |
| `still_fails` | Status 500+, or an unhandled exception (`process_crashed` capture: also `app_exited` or `no_response` within `[app] request_timeout_ms`) | 1 |
| `pass` | Success check: 2xx, no exception, no failed assert, no diff | 0 |
| `regression` | Success check: anything else | 1 |
| `diverged` | The code made a call that has no recorded reply. Also when that divergence then made the app exit, before or after it listened: the output keeps the call key and the `--answer` command | 3 |
| error | Config, key, capture, or app start problem. The message has the exit status and last stderr lines | 2 |
| error (no verdict) | A job that the app never started, or a failure capture that replay cannot judge: a 401/403 to a request with masked inbound data, or a 2xx/3xx before the app made any of the recorded calls (a login redirect for a masked cookie, or missing in-memory state). A capture with no recorded calls gets a verdict as usual | 2 |

A success check with a recorded response is diffed. `--diff` reports the diff for bug captures without failing them:

```json
{"behavior": {"status": {"recorded": 200, "replayed": 500},
  "fields": [{"path": "$.total_cents", "recorded": 2900, "replayed": 290}],
  "body": {"recorded": "...", "replayed": "..."},
  "missing_writes": [{"key": "pg:insert:abc123def456", "call": "INSERT INTO orders ..."}]}}
```

`status` is `null` when equal. `fields` holds at most 50 entries. `body` is used when the bodies are not both JSON. Redacted values are not compared. `behavior` is left out when nothing differs.

## Commands

| Command | Contract |
|---|---|
| `check` | Replays `.reproit/checks/` with stored answers. `PASS [bug\|success] <id>` (exit 0) or `REGRESSION ...` (exit 1), divergence exit 3. With no checks it says `no checks found` (exit 0). When Cloud refuses the report (401, 402, 403), passing checks exit 2. `--markdown` prints a GitHub step summary |
| `keep <id>` | Writes `.reproit/checks/<id>.cap` only on `fixed` or `pass`. `--answer <key> <file>` (repeatable) is stored. `--update` starts from the kept check and adds or replaces answers. A warning on stderr names each `--answer` key that no replayed call used |
| `remove <id>` | Deletes from sink and checks. `--kept-only` deletes only the check (`"removed_from_sink": false`) |
| `list` | Newest first. `--kept`, `--all`, `--success`. JSON: `{"bugs", "traces", "unreadable", "warnings", "dropped_ambiguous", "ambiguous_by_protocol"}`, rows with `kept` |
| `--json` | `result`, `id`, `capture_status`, `status`, `error`, `upstream_sockets`, `kind` (`failure`/`success`), `diverged` |

Notices: Slack gets `{"text": ...}`, Linear an `issueCreate` mutation, Jira `POST {url}/rest/api/2/issue` (type `Bug`, basic auth `email:token`). Posts run in the background, 10 s timeout, at most 8 in flight. Failures count in `notify_errors`.

## Trace replay

`.reproit/system.toml` or `--service name=path:cmd` lists the services ([traces.md](traces.md)). The MCP `trace` tool takes only service names of `system.toml`. Each service's captures for the trace load from its own sink and key. A capture whose parent op belongs to another capture in the trace is a hop. Every HTTP proxy sends calls for a hop's recorded `host` live to that service's local app, with `x-reproit-op` set to the hop's op. Everything else replays. The report has one line per service and the sum of `upstream_sockets`.

## Tail capture

`[trace] tail_capture_secs` (0 to 300) and `tail_buffer_mb` (1 to 1024) turn on a record-mode ring buffer.

- Completed 2xx traced ops outside `ignore_paths` enter it with no redaction, encryption, disk, or network. Entries expire after `tail_capture_secs`, oldest first past the size cap. An entry over the cap is not kept.
- With it on, every traced `start` gets `capture_response: true`.
- A flush writes the trace's buffered ops as `kind: "success"` captures through the normal path (`sampled_success`). In trace replay a success member whose response changed but stays 2xx counts as `fixed`.

| Sink | Signal |
|---|---|
| local | A traced failure writes `.flush-<trace_id>` in the sink folder. Proxies poll every 250 ms, ignore markers older than 60 s, and prune old ones |
| cloud | `GET /v1/traces/flushes?since_ms=<u64>&wait_ms=25000`, a long-poll: Cloud answers the moment a failure arrives, else empty after at most 25 s (self-hosted) or 6 s (hosted). At most one poll starts per second, `Authorization: Bearer <org API key>`. Reply `{"now_ms": <u64>, "trace_ids": [...]}`. First call uses now minus `tail_capture_secs`. Max 1,000 IDs, invalid IDs dropped, missing `now_ms` is an error |
| s3 | None |

Each trace is flushed once per 120 s. Signal errors print a throttled warning and never affect the app.
