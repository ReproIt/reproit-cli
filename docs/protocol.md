# Repro It v2 protocol

This is the contract between the `reproit` binary, the wire proxies, and the four shims.
The Rust types in `crates/record` are the source of truth for every JSON shape below.

## Processes

```text
app (with shim) --NDJSON--> control server  \
app --HTTP_PROXY--------->  HTTP proxy       |  all in one `reproit` process
app --DATABASE_URL------->  Postgres proxy   |  (engine + proxies)
app --REDIS_URL---------->  Redis proxy     /
```

- `reproit proxy [-- <argv>...]` runs in record mode. It forwards every call upstream and
  writes a capture for each failed inbound request. With `-- <argv>` it starts the app as a
  child with the environment below. Without it, it prints the environment lines to set.
- `reproit <id>` runs in replay mode. It starts the proxies on ephemeral ports with no
  upstream, starts the app from `[app] command`, sends the recorded request, and reports.

## Environment that `reproit` gives the app

| Variable | Value |
|---|---|
| `REPROIT_MODE` | `record` or `replay`. A shim with no `REPROIT_CONTROL` does nothing. |
| `REPROIT_CONTROL` | `127.0.0.1:<port>` of the control server |
| `HTTP_PROXY`, `HTTPS_PROXY`, `http_proxy`, `https_proxy` | `http://127.0.0.1:<port>` |
| `NO_PROXY`, `no_proxy` | empty in replay. In record: `[proxy] no_proxy`, default empty |
| `NODE_USE_ENV_PROXY` | `1`, so Node.js `fetch` and `http` use `HTTP_PROXY` |
| `<[env] database>` (default `DATABASE_URL`) | the upstream URL with host and port of the Postgres proxy. `sslmode=require`, `verify-ca`, or `verify-full` becomes `sslmode=disable` |
| `<[env] redis>` (default `REDIS_URL`) | the upstream URL with host and port of the Redis proxy. `rediss://` becomes `redis://` |
| `<[env] mysql>` (default `MYSQL_URL`) | the upstream URL with host and port of the MySQL proxy. `ssl-mode=REQUIRED`, `VERIFY_CA`, or `VERIFY_IDENTITY` becomes `ssl-mode=DISABLED`, `sslmode=require` becomes `sslmode=disable`, and `ssl=true` becomes `ssl=false` |
| `<[env] mongodb>` (default `MONGODB_URL`) | the upstream URL with host and port of the MongoDB proxy, without `tls*` and `ssl` options, with `directConnection=true`. Replay also removes the user and the `auth*` options |
| `NODE_EXTRA_CA_CERTS`, `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE` | `.reproit/ca-bundle.pem`, when HTTPS interception is on |
| `PORT` (`[app] port_env`) | replay only: the free port the app must listen on |

In record mode, the upstream URLs are the values of `DATABASE_URL` and `REDIS_URL` in the
environment of `reproit proxy`. The proxy relays the startup and authentication bytes
unchanged, so user, password, and database name stay as they are.

## Control protocol (shim to engine)

One JSON object per line, UTF-8, over one loopback TCP connection per process. Each shim
frame has an integer `id` that is unique on the connection. The engine answers each frame
with a frame that has the same `id`. Lines are at most 8 MiB.

| Shim sends | Record reply | Replay reply |
|---|---|---|
| `{"id":1,"t":"hello","sdk":"node","version":"0.1.0"}` | `{"id":1,"t":"hello","mode":"record"}` | same with `"replay"` |
| `{"id":2,"t":"start","op":"<op>","req":{"method":"GET","target":"/x?a=1","headers":[["host","a"]],"body":{"text":""}}}` | `{"id":2,"t":"ok"}` | `{"id":2,"t":"ticks","ticks":{...}}` |
| `{"id":3,"t":"end","op":"<op>","outcome":{"status":500,"error":{"kind":"TypeError","message":"...","frame":"server.js:22"}},"ticks":{...}}` | `{"id":3,"t":"ok"}` | `{"id":3,"t":"ok"}` |
| anything invalid | `{"id":n,"t":"error","message":"..."}` | same |

- `capture_response`: in record mode the `start` reply may be `{"id":2,"t":"ok","capture_response":true}`
  (absent means false). Only then does the shim buffer the response body of that op. In replay
  mode the shim always captures it. The `end` frame's `outcome` then also has
  `"response":{"status":200,"headers":[["content-type","application/json"]],"body":{"text":"..."}}`
  (`{"b64":"..."}` for bytes that are not UTF-8). The body is at most 4 MiB. A longer body sends no
  `response` at all, never a cut one. Old engines never set the flag, and old shims ignore it.
- `ticks` is `{"clock":[1765800000000.5],"rand":[0.25],"uuid":["..."],"env":{"NAME":"v"}}`.
  `clock` is Unix milliseconds as a float. `rand` values are in `[0, 1)`. An `env` value of
  `null` means the variable was not set. `auth` (left out when empty) is a list of JSON values:
  the claims of each verify-auth call in order, `null` for a failed check. `values` (left out
  when empty) maps a name to the list of JSON values that the app read under that name with
  record-value, in read order: `"values":{"flags":[{"beta":true}],"cache:user:7":[null,"ada"]}`.
  Every field may be left out.
- Limits on `ticks`: all entries together (each `clock`, `rand`, `uuid`, `env`, and `auth`
  entry, and each value in every `values` list) are at most 100,000. A `values` name is 1 to
  256 bytes with no control character, and its list is not empty. Each value is at most 4 MiB
  as compact JSON. The record engine drops a capture whose ticks break a limit (counted in
  `dropped_too_large` for a count or size, else warned as a value no capture may hold).
  Redaction treats each value like an HTTP reply body: blocked JSON fields and secret patterns
  in strings become `tok_` placeholders, and the same placeholder goes into the calls.
- A body is `{"text":"..."}` for valid UTF-8, else `{"b64":"..."}`. Bodies are at most 4 MiB.
  A shim truncates nothing: over the limit it sends no `start` and the request runs unrecorded.
- The shim waits for the `start` reply before the handler runs. In record mode it waits at most
  2 s and then runs the handler without Repro It (fail open). In replay mode it waits for the
  ticks and fails the request with status 500 if they do not come (fail closed).
- `[record] ignore_paths` (default `/health`, `/healthz`, `/ready`, `/readyz`, `/livez`, and
  `/metrics`) lists request paths that the record engine does not track. The match is exact
  and ignores the query. The engine answers `start` with `ok` but opens no op, so the request
  is never in flight, never makes a call ambiguous, and writes no capture. It is counted in
  `ignored_requests`. Each entry starts with `/`, has no `?`, `#`, or space, and is at most 256
  bytes. The list has at most 64 entries. An empty list tracks every request.
- `[record] cooldown_secs` (default 60, 0 turns it off) writes one capture per failure shape in
  each cooldown. The shape is the method, the path without the query, the status, the error
  kind, the `reproit.assert` reason, and the trace ID. So each trace keeps the capture of every
  service, and only failures with no trace or the same trace are held back. The exit stats
  count them in `suppressed_duplicates`, and the exit prints a warning when the count is not 0.
  Notices ignore the trace ID, so a traced storm sends one notice per shape.
- `end` is fire-and-forget. Record mode sends the ticks the operation read. Replay mode sends
  `"ticks":{}`.
- A closed connection (EOF, reset, or read error) means that the app process ended. In record
  mode, each op that got `start` and no `end` on that connection becomes a capture with
  `"status":"process_crashed"` and the outcome `{"status":500,"error":{"kind":
  "process_crashed","message":"the app process ended with the request open","frame":null}}`.
  It holds the calls that the proxies recorded for the op before the close, and `boot` and
  `support`. It has no ticks, because the shim sends them only with `end`. A call whose reply
  did not come back before the close is not in it. Ambiguous and too large ops are dropped and
  counted as usual. `crashed` in the record stats counts the open ops. Replay ignores a close.
  Captures without `status` read as `"failed"`.

## What a shim does

1. Inbound middleware: make the op ID, send `start`, run the handler with the op ID in async
   context, then send `end` with the status and the error identity of an unhandled exception.
   - Record: op ID is 16 lowercase hex characters from the real OS random source.
   - Replay: op ID is the inbound `x-reproit-op` header. `reproit` sets it on the replayed
     request.
   - Error identity: `kind` is the exception type name, `message` its message, `frame` the
     first stack frame in app code (not in dependencies) as `relative/path:line`, or `null`.
   - The shim captures the request body and gives the same bytes to the app.
2. Ticks, only inside an operation (outside, the real source is used):
   - clock (Node `Date.now`/`new Date()`, Python `time.time`/`datetime.now`, .NET
     `TimeProvider`, Rust `reproit::time::now`), random (`Math.random`, `random.random`,
     helper), UUID v4 (`crypto.randomUUID`, `uuid.uuid4`, `Guid` helper, Rust helper), and
     `env(name)`.
   - Record appends each value. Replay serves the recorded values in order. When a replay list
     runs out: clock repeats its last value, random and UUID come from a PRNG seeded with the
     op ID, and env reads the real variable.
   - Verify-auth (`verifyAuth`, `verify_auth`, `VerifyAuth`, `reproit::verify_auth`): record
     runs the app's check and appends its claims (never the token), or `null` and the original
     error. Replay returns the next recorded claims and never calls the check. A `null` or an
     exhausted list throws the shim's auth replay error.
   - Record-value (`recordValue`, `record_value`, `RecordValue`, `reproit::record_value`) takes
     a name and a function `f` that reads in-memory state (a cache, a feature-flag map, local
     state). Record calls `f` and appends its result as JSON to `ticks.values[name]`, which goes
     to the engine with `end`. Replay shifts the next value from `values[name]` of the `ticks`
     that `start` returned and returns it without calling `f`. When the list is spent, the name
     was never recorded, replay calls `f`, so a fix that adds a read
     still runs. The .NET helper checks the recorded value against its type `T` and falls back to `f` when it does not fit. The other helpers have no expected type, so they return a recorded value as it is. Outside an op the helper only calls `f` and records nothing.
     A result that does not serialize records `null`. A shim never records a name that breaks
     the name limit above, so the read stays live in replay and the capture stays valid. There
     is no separate control frame: the values travel in `end` and `start` like the other ticks,
     so a read costs no round trip and a synchronous helper never waits on the socket.
3. Outbound: add header `x-reproit-op: <op>` to HTTP calls made inside an operation, and
   offer `tagSql(sql)` (name per language) that returns `/*reproit:<op>*/ <sql>` inside an
   operation and `sql` unchanged outside.

Shims never patch database or cache drivers on their own. The opt-in SQL auto-taggers (Node
`instrumentPg`, Python `PgConnection`, `PgAsyncConnection`, `AsyncpgConnection`) call `tagSql`
for every query of one driver. The opt-in Redis taggers (Node `instrumentRedis` for ioredis and
node-redis, Python `instrument_redis` for redis-py) send `REPROIT.OP <op>` before each command
and drop its reply. Node skips named statements and `pg.Query` objects. Python skips
t-strings, `copy()`, and `stream()`. A shim never changes app behavior in record
mode: any shim or socket error makes it run the handler as if Repro It were absent.

## Wire proxies

- Postgres v3: `SSLRequest` gets `N`. The proxy strips the first `/*reproit:<op>*/` comment
  (and one following space) from `Query` and `Parse` SQL before it forwards, and uses `<op>`
  for attribution. One call is one round trip: client messages up to `Sync`, or one `Query`.
- Redis RESP2 and RESP3: one call is one command and its reply frame. `REPROIT.OP <op>` tags
  the next command on the same connection with `<op>`, which has the same rules as
  `x-reproit-op`. The proxy answers it with `+OK` in reply order, just before the reply of the
  command after it, and never sends it upstream. A malformed tag gets `-ERR` and tags nothing.
  Replay answers `+OK` and records nothing. Send the tag and its command together: the `+OK`
  waits for the next reply from the server.
- MySQL (protocol 4.1): the greeting that the app gets does not offer TLS, compression,
  optional metadata, or query attributes. Authentication (auth switch, `caching_sha2_password`
  fast and full) is relayed unchanged. One call is one command and its full reply:
  `COM_QUERY`, `COM_STMT_PREPARE`, or `COM_STMT_EXECUTE` (with the prepared SQL and the
  parameters as binary protocol bytes). The tag is removed from query and prepare SQL as for
  Postgres, and an execute gets the tag of its prepare. Ping, init DB, statement reset and
  close, and connection reset are relayed but not recorded. Replay accepts any credentials.
- HTTP/1.1 forward proxy, and `CONNECT` with interception when `.reproit/ca.pem` exists. The
  proxy reads and removes the `x-reproit-op` header.
- Upstream TLS in record mode: a Postgres URL with `sslmode=require`, `verify-ca`, or
  `verify-full`, a `rediss://` Redis URL, or a MySQL URL with `ssl-mode` `REQUIRED` or stricter
  (also `sslmode=require` or `ssl=true`), makes the proxy open TLS to the real server. The
  app still talks plaintext to the proxy on loopback. For Postgres the proxy sends an
  `SSLRequest` and stops with an `ErrorResponse` (code `08001`) when the server answers `N`.
  The proxy checks the server certificate against the system roots and against
  `[proxy] upstream_ca`, a PEM file relative to the project root, when it is set. The host name
  in the URL must match the certificate. The proxy checks the certificate also for
  `sslmode=require`, which libpq does not check. Replay never opens TLS or TCP upstream.
- Idle timeout: `[proxy] idle_timeout_secs` (default 300) closes both sockets of a connection
  that moves no byte in either direction for that long.
- MongoDB `OP_MSG`: one call is one command and its reply, paired by `requestID` and
  `responseTo`. The op tag is the command's `comment` field: `reproit:<op>`, or a value that
  starts with `/*reproit:<op>*/`, so `tagSql("")` works as the comment. The proxy removes that
  `comment` before it forwards. The call key leaves out `lsid`, `$clusterTime`, `txnNumber`,
  `$readPreference`, `recoveryToken`, `readConcern.afterClusterTime`, and the tag, and it sets
  every `ObjectId` to zeros, because drivers make new `_id` values in each run. Calls that
  differ only in `ObjectId` values then share a key, and replay serves them in recorded order.
  `hello` replies lose `hosts`, `passives`, `arbiters`, `primary`, `me`, `compression`, and
  `topologyVersion`, so the driver stays on the proxy, never compresses, and polls instead of
  streaming. A `tls=true` or `ssl=true` URL makes the proxy open TLS upstream, as above.
  Replay answers `hello` with the recorded reply (or a standalone primary), setup commands
  with `{ok: 1}`, and logins with an error. `OP_COMPRESSED`, exhaust streams, and other legacy
  opcodes make a connection fail open. An `OP_MSG` checksum is not verified, and a message
  that the proxy changes is sent without one.

### Attribution in record mode

A call goes to an operation as follows:

1. It has an op tag of an operation in flight: that operation.
2. No tag, and exactly one operation in flight: that operation.
3. No tag and no operation in flight: the `boot` list if no operation has started yet, else
   it is dropped and counted as `unattributed`.
4. No tag and two or more operations in flight: every operation in flight is marked
   ambiguous. Ambiguous operations write no capture and are counted as `dropped_ambiguous`.
   The untagged call is counted in `ambiguous_by_protocol` under the protocol of its proxy.

When `dropped_ambiguous` is more than 0, `reproit proxy` prints this warning to stderr. It
prints it when a protocol first has untagged concurrent calls, and again after the exit stats:

```text
WARNING: 3 failed requests were dropped: untagged concurrent redis traffic made them
ambiguous. Tag calls with the op ID (see "Attribution" in the README).
```

The record process also writes its stats to the sink as `stats-<host name>.json.sealed`. It
is sealed with the capture key. It is the JSON of the record stats (`captures`,
`dropped_ambiguous`, `ambiguous_by_protocol`, and the other counters). The process writes it at
start (with zero counts), at most once every 5 seconds while an ambiguity count changes, and at
exit. The name does not end in `.cap`, so no capture list shows it. Each host has one object,
so a restart on the same host replaces the old object and clears its warning. To clear the
warning of a host that no longer runs, delete its `stats-<host name>.json.sealed` object.
`reproit list` reads all stats objects, adds the counts, and shows the same warning.

A proxy that cannot parse a frame stops recording that connection and relays its bytes
unchanged (fail open). Postgres prepare-only round trips and Redis connection setup
(`HELLO`, `AUTH`, `SELECT`, `CLIENT`, `PING`, `READONLY`) also go to the `support` list, and
so do MySQL prepares, the MySQL greeting (a call with empty SQL), and MongoDB `hello`,
`isMaster`, `ping`, `buildInfo`, `endSessions`, and similar commands. MongoDB logins
(`saslStart`, `saslContinue`) are not recorded. Postgres and MySQL session SQL also goes to
`support`: connection setup that drivers send on their own (`SELECT @@max_allowed_packet`,
`SELECT version()`, `SHOW` of settings, `pg_type` lookups), and pool resets (`DISCARD`,
`DEALLOCATE`, `RESET`, `UNLISTEN`, `CLOSE ALL`). A `SET` or `set_config` is support only
without an op tag, because a tagged one can hold request values. A warm pool sends setup SQL
during an earlier request, and a fresh replay process sends it again on new connections.

## Replay and matching

1. Before the replayed request starts, calls match `boot`. While it runs, they match the
   operation's `effects`. After it ends, unmatched calls get an error but no divergence.
2. A call with key `k` takes, in order: an `--answer k` file, else the capture's own answer for
   `k` (authored captures, see `reproit create`), else the first unused effect with
   key `k`, else a `support` effect with key `k` (reusable). Otherwise replay has diverged,
   except for a connection setup call (Postgres startup, the MySQL greeting, MongoDB `hello`,
   Redis `HELLO`, `AUTH`, `SELECT`, `CLIENT`, `PING`, `READONLY`): it gets a neutral reply.
3. On divergence the proxy sends a protocol error to the app (Postgres `ErrorResponse` with
   SQLSTATE `XX000`, Redis `-ERR reproit replay diverged`, MySQL ERR 1105, MongoDB
   `{ok: 0, errmsg: "reproit replay diverged", code: 1}`, HTTP status 599), and the result is
   `diverged` with this JSON:

```json
{"result":"diverged","id":"f-...","upstream_sockets":0,
 "diverged":{"actual":{"key":"pg:select:...","call":{...}},
             "expected":{"key":"pg:select:...","call":{...}},
             "answer":"reproit f-... --answer pg:select:... answer.json"}}
```

`expected` is the first unused effect of the same protocol, or `null`. Both calls are masked
before any output (text, `--json`, and MCP): blocked headers, blocked JSON, query, and form
fields, and secret patterns become `[REDACTED]`. The keys stay, so the output still names the
call.

## Results and exit codes

| Result | Meaning | `reproit <id>` exit |
|---|---|---|
| `fixed` | status under 500 and no unhandled exception. For a `process_crashed` capture: a 2xx status and no unhandled exception | 0 |
| `still_fails` | status 500 or more, or an unhandled exception. For a `process_crashed` capture also: the app exited before it answered (error kind `app_exited`), or no answer within `[app] request_timeout_ms` (error kind `no_response`) | 1 |
| `pass` | success check: a 2xx status, no unhandled exception, and no failed assert | 0 |
| `regression` | success check: anything else | 1 |
| `diverged` | a call had no recorded reply | 3 |
| error | config, key, capture, or app start problem, or the app exited before it answered and the capture is not `process_crashed`. The message carries the exit status and the app's last stderr lines | 2 |

A success check with a recorded `outcome.response` is also diffed against the replayed
response and writes, and a difference gives `regression` (exit 1). `reproit <id> --diff` and
`reproit check --diff` diff a bug capture too, and only report it. The JSON then has `behavior`
(left out when nothing differs):

```json
{"behavior": {"status": {"recorded": 200, "replayed": 500},
  "fields": [{"path": "$.total_cents", "recorded": 2900, "replayed": 290}],
  "body": {"recorded": "...", "replayed": "..."},
  "missing_writes": [{"key": "pg:insert:abc123def456", "call": "INSERT INTO orders ..."}]}}
```

`status` is `null` when the status is the same. `fields` is a structural diff of JSON bodies
(`$.items[2].sku`, at most 50 entries). `body` is set instead for bodies that are not both JSON,
and holds the exact text. `[check] ignore_response_fields = ["$.created_at"]` skips paths and
everything below them. A recorded value that redaction replaced is not compared. A
`missing_writes` entry is a recorded SQL INSERT, UPDATE, or DELETE, a mutating Redis command, an
HTTP POST, PUT, PATCH, or DELETE, or a MongoDB insert, update, or delete that replay never made.
All shown values are masked like a divergence. A new call that has no recorded reply is still a
`diverged`.

`reproit check --markdown` prints a GitHub step summary instead of lines (flows verified as
`X bug checks, Y success flows`, `upstream_sockets`, counts, and the diff of each failure).

`reproit check` replays every kept check in `.reproit/checks/`. It prints `PASS [bug] <id>` or
`PASS [success] <id>` for each check (`name (id)` when named) and exits 0 when all are `fixed`
or `pass`. It replays each check with the answers that the check stores, so it needs no
`--answer`. It prints `REGRESSION [bug] <id>` or `REGRESSION [success] <id>` and exits 1 when one
is `still_fails` or `regression`. A
divergence exits 3.

`reproit keep <id>` replays the sink capture and writes `.reproit/checks/<id>.cap` only when
the result is `fixed` or `pass`. `--answer <call_key> <file>` (repeatable) is read and checked
as for `reproit <id>`, and the kept check stores each answer in `answers`. `keep --update <id>
--answer ...` starts from the kept check instead of the sink capture. It fails when there is no
kept check. It replays with the stored answers plus the new ones (a new answer replaces a stored
one with the same key) and writes the check only when the result is `fixed` or `pass`. The sink
capture does not change. `reproit remove <id>` deletes the capture from the sink and the kept
check. `--kept-only` deletes only the kept check, and its JSON has `"removed_from_sink": false`.

`--json` makes `reproit <id>`, `list`, and `check` print one JSON object on stdout, with
fields `result`, `id`, `capture_status` (`failed` or `process_crashed`), `status`, `error`,
`upstream_sockets`, `kind` (`failure` or `success`), and `diverged` when present. Each `list`
row also has `capture_status` and `kind`.

`reproit list` shows the sink captures, newest first. `--kept` shows only the kept checks, and
`--all` shows both. `--success` shows only success checks. `bugs` is a hidden alias. Its JSON is
`{"bugs": [...], "traces": [...], "unreadable": [...], "warnings": [...],
"dropped_ambiguous": n, "ambiguous_by_protocol": {...}}`. Each row has `kept: true` when the
capture is a kept check. `--kept` and `--all` also list each kept trace, as a `[trace]` line and
as an entry of `traces` with `trace_id`, `name`, `kept`, and `services`.

After a capture is in the sink, `reproit proxy` sends a notice to each `[notify]` target. The
notice holds the method, the path without the query, the status, the redacted error, and
`reproit <id>`. It holds no body and no header. Posts run in the background with a 10 second
timeout and at most 8 in flight. A failed post is counted in `notify_errors` in the exit stats,
and only the first one is printed. Slack gets `{"text": ...}`. Linear gets an `issueCreate`
GraphQL mutation with the key in `Authorization`. Jira gets `POST {url}/rest/api/2/issue`
(REST v2, plain text description, issue type `Bug`) with basic auth `email:token`.

## Traces, jobs, and forced captures (v2.2)

### Control frames

- `start` may hold `"trace":"<trace id>"` and `"parent":"<op id>"`. Both are optional. A trace
  ID has the shape of an op ID (1 to 64 characters of `[A-Za-z0-9_-]`). A shim mints it as 32
  lowercase hex characters from the OS random source.
- An outcome may hold `"capture_reason":"<text>"`, at most 1,000 characters (the shim cuts a
  longer reason). An outcome with a reason is a failure, as a 5xx status is: record mode writes
  a capture for it, and replay gives `still_fails` when the replayed op sets a reason again.
  The field is left out when there is no reason.
- In replay mode, the `ticks` reply to the `start` of a job capture also holds
  `"payload":{"text":"..."}`: the recorded job payload JSON.

A capture holds the optional fields `trace_id`, `parent_op_id`, and `service`, and the outcome
holds the optional `capture_reason`. A capture without them loads as before.

### Environment

| Variable | Value |
|---|---|
| `REPROIT_INTERNAL_HOSTS` | record and replay: comma-separated `host` or `host:port` entries from `[trace] internal_hosts`. Empty or unset means none |
| `REPROIT_REPLAY_JOB`, `REPROIT_REPLAY_OP` | replay of a job capture only: the job name and the recorded op ID |

### Inbound requests

- Record mode: the trace is the `x-reproit-trace` request header when it is a valid trace ID,
  else a new trace ID (this service is the edge). The parent is the `x-reproit-parent` header
  when it is a valid op ID, else none. The shim sends both in `start` and keeps the trace in the
  async context of the op, next to the op ID.
- Replay mode: the op ID is `x-reproit-op` as before. The trace is `x-reproit-trace` when valid,
  else a new one. The engine ignores trace and parent in replay.

### Outbound HTTP

Inside an op, every outbound HTTP call gets `x-reproit-op` as before. A call to an internal host
also gets `x-reproit-trace: <trace>` and `x-reproit-parent: <op>`. A host is internal when its
`host:port` matches an entry of `REPROIT_INTERNAL_HOSTS`: the match ignores case, an entry
without a port matches every port, and a URL without a port has port 80 (`http`) or 443
(`https`). IPv6 entries use brackets: `[::1]:8001`. Calls to other hosts never get the trace
headers. The HTTP proxy still removes `x-reproit-op` from every call it forwards.

### Jobs: `runOp(name, payload, fn)`

A job is an op without an inbound HTTP request: a queue message, a cron run, or a webhook
consumer. The name is per language (`runOp`, `run_op`, `RunOp`). It returns what `fn` returns
and rethrows what `fn` throws.

- Record mode: make a new op ID. The trace and parent come from the current op when `runOp`
  runs inside one, else a new trace and no parent. Send `start` with
  `"req":{"method":"JOB","target":"/<name>","headers":[],"body":{"text":"<payload JSON>"}}`.
  Run `fn(payload)` in the op context. Send `end` with status 200 when `fn` returns, or status
  500 and the error identity when it throws. As for inbound requests, any shim or socket error,
  a payload that is not JSON, or a body over 4 MiB runs `fn(payload)` without Repro It.
- Replay mode: when `REPROIT_REPLAY_JOB` equals `name`, for the first such call only, use
  `REPROIT_REPLAY_OP` as the op ID, send `start` as above, and run `fn` with the payload from the
  `ticks` reply, decoded from JSON, in place of the given payload. Other calls run
  `fn(payload)` without Repro It.
- Replay of a job capture starts `[app] command` and waits for the job's `end`. It sends no
  HTTP request and does not wait for the app port. The app must reach `runOp` with that name
  (for example a cron script, or a worker started with a one-shot flag).

### Forced captures: `captureNow(reason)`

Inside an op, it marks the op with `reason` (the first reason wins), and `end` sends it as
`capture_reason`, also for a 2xx status. Outside an op it does nothing. Use it for a silent
logic error, for example a charge that does not match the order total. The name is per
language (`captureNow`, `capture_now`, `CaptureNow`).

### Trace replay: `reproit trace <trace_id>`

`.reproit/system.toml` in the current project, or one `--service name=path:cmd` per service,
names the services of the system. `path` is the project root of the service (relative to the
current folder), and `cmd` is its app command (empty: `[app] command` of that project):

```toml
[[service]]
name = "gateway"
path = "."
[[service]]
name = "billing"
path = "../billing"
command = ["uv", "run", "billing"]
```

Replay loads each service's captures with the trace ID from that service's own sink and key.
It starts each service with a capture behind its own replay proxies, with no upstream. A capture
whose parent op is the op of another capture in the trace is a hop. The HTTP proxy of every
service sends a call to the `host:port` of a hop's recorded `host` header live to the local app
of that service, with `x-reproit-op` set to the hop's recorded op. Every other call (Postgres,
MySQL, MongoDB, Redis, third-party HTTP) replays from the capture. The roots get their recorded
request. The report gives one line per service and the sum of `upstream_sockets`.

### Tail capture

`[trace] tail_capture_secs` (default 0, off, at most 300, a larger value is a config error) and
`[trace] tail_buffer_mb` (default 32, 1 to 1024) turn on a ring buffer in record mode.

- A completed op with a 2xx status, a trace ID, and a path that is not in `ignore_paths` goes
  into the buffer. Until a flush, it gets no redaction, no encryption, no disk write, and no
  network call. The buffer holds the request, outcome, effects, ticks, link, and op ID.
- Entries leave after `tail_capture_secs`, and the oldest leave first when the estimated size
  passes `tail_buffer_mb`. An entry larger than the cap is not kept.
- With tail capture on, the engine answers `capture_response: true` to the `start` of every
  traced request, so that the shim sends the response with `end`.
- `Recorder::flush_trace(trace_id)` takes the buffered ops of that trace and writes each as a
  `kind: "success"` capture with its response, effects, boot, support, and service, through the
  normal redaction and sink path. `stats.sampled_success` counts them.
- Replay of such a trace: a `success` member whose response changed but is still 2xx counts as
  `fixed`, because fixing that service changes its response on purpose. The verdict of the trace
  comes from the failing members.

The signal that makes a service flush:

| Sink | Signal |
|---|---|
| local | A `kind: "failure"` capture with a trace ID writes an empty file `.flush-<trace_id>` in the sink folder. `reproit proxy` reads the folder every 250 ms, ignores markers older than 60 s, and prunes old markers when it writes one. All services of the trace must share the sink folder |
| cloud | `reproit proxy` calls `GET /v1/traces/flushes?since_ms=<u64>` every 1 s with `Authorization: Bearer <org API key>` |
| s3 | None. Nothing is flushed |

The Cloud reply is `{"now_ms": <u64>, "trace_ids": ["<trace id>", ...]}`: the trace IDs whose
failure capture arrived at or after `since_ms` (Cloud clock, in ms since the Unix epoch), and the
Cloud clock to pass as `since_ms` next time. The first call sends the time `tail_capture_secs`
ago. The client drops a value that is not a valid trace ID, reads at most 1,000 IDs, and treats a
reply without `now_ms` as an error. A signal error prints a throttled warning and never changes
the app. Each trace ID is flushed once in 120 s.
