# Repro It protocol

The contract between the `reproit` binary, its wire proxies, and the four shims. The Rust types in `crates/record` are the source of truth for every JSON shape.

## Processes

```text
app (with shim) --NDJSON-->  control server    \
app --HTTP_PROXY---------->  HTTP proxy         |  one `reproit` process
app --DATABASE_URL-------->  Postgres proxy     |  (engine + proxies)
app --MYSQL_URL----------->  MySQL proxy        |
app --MSSQL_URL----------->  SQL Server proxy   |
app --MONGODB_URL--------->  MongoDB proxy      |
app --REDIS_URL----------->  Redis proxy        |
app --NATS_URL, AMQP_URL,->  broker proxies    /
       KAFKA_BROKERS
```

| Command | Behavior |
|---|---|
| `reproit proxy [-- <argv>...]` | Records. It forwards every call upstream and writes a capture for each failed inbound request |
| `reproit <id>` | Replays. Proxies listen on ephemeral ports with no upstream |
| `reproit <file.cap> [-- <argv>...]` | Replays an exported file, with no key and no sink. `show` and `bugreport` take such a file too. Its name ends with `.cap`, `.cap.txt`, or `.cap.json` |
| `reproit export <id> [--out <path>]` | Writes a scrubbed file and replays it. `--json` gives `path`, `verified`, `warnings`, `replaced` (all names), `suggested`, and `cannot_keep`. Exit 1 when the file no longer fails in the same way. See [exported files](security.md#exported-files) |

- `proxy` starts the app with the environment below: the `-- <argv>` when given, else `[app] command` from the project root. With neither, it prints that environment.
- `<id>` starts `[app] command`, sends the recorded request, and reports.
- The request keeps its recorded framing: a `content-length`, a chunked body, or neither. A recorded body with neither header (HTTP/2) goes chunked, as one chunk. An authored request has a `content-length`.

## Environment given to the app

### Control and HTTP

| Variable | Value |
|---|---|
| `REPROIT_MODE` | `record` or `replay`. A shim without `REPROIT_CONTROL` does nothing |
| `REPROIT_WARM` | `1` when `reproit check --warm` replays many captures in one process. A shim that can fork runs each request with `x-reproit-op` in a child of its own, which sends `start` and `end` on its own connection. Other shims ignore it |
| `REPROIT_CONTROL` | `127.0.0.1:<port>` of the control server. It has no authentication, so `[proxy] control` must be a loopback address |
| `REPROIT_REDIS_PROXY` | Comma-separated `host:port` of each Redis listener that takes `REPROIT.OP`: the Redis proxy, and in replay also the queue stand-in. Empty when none runs. A shim sends the tag to no other server. Without the variable, it tags every client |
| `REPROIT_POSTGRES_PROXY` | `host:port` of the Postgres proxy, which takes a hold in a `CopyData` message. Empty when it does not run. A shim sends that message to no other server, and to none without the variable |
| `HTTP_PROXY`, `HTTPS_PROXY` (and lowercase) | `http://127.0.0.1:<port>` |
| `NO_PROXY`, `no_proxy` | Replay: empty. Record: `[proxy] no_proxy` (default empty) |
| `NODE_USE_ENV_PROXY` | `1` |
| `NODE_EXTRA_CA_CERTS`, `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE` | `.reproit/ca-bundle.pem` when HTTPS interception is on |

### Backends

Each variable name comes from `[env]`. The value points at the matching proxy.

| Variable (default) | Changes to the URL |
|---|---|
| `DATABASE_URL` | `sslmode` and `channel_binding` become `disable`. `ssl` and `sslnegotiation=direct` are removed |
| `PGCHANNELBINDING` | `disable`, only with a Postgres URL |
| `PGSSLMODE` | Set only when it was not `disable`: `prefer`, or `disable` with no local CA |
| `REDIS_URL` | `rediss://` becomes `redis://` |
| `MYSQL_URL` | `ssl-mode` becomes `DISABLED`, `sslmode=disable`, `ssl=false`. `sslaccept` is removed |
| `MSSQL_URL` | A URL or an ADO.NET string. Only the server host and port change, and `Encrypt` becomes `False` ([config.md](config.md)) |
| `MONGODB_URL` | No `tls*`, `ssl`, or `replicaSet`, and `directConnection=true` |
| `NATS_URL` | Points at the NATS proxy |
| `AMQP_URL` | `amqps://` becomes `amqp://` |
| `KAFKA_BROKERS` | One bootstrap `host:port`, replaced by the Kafka proxy address. A list is refused |

An app can also name Postgres, MySQL, or Redis with a host variable and a port variable ([the pairs](config.md#host-and-port-variables)). The host variable gets `127.0.0.1` and the port variable gets the port of the proxy. `PGHOSTADDR`, when set, becomes `127.0.0.1`, also with a URL.

A `mongodb+srv://` URL or a host list becomes one host, the primary at start. Replay also removes the MongoDB user and `auth*` options.

### Backends in replay

- A backend variable is set when the recorded app got it, or when the capture or an answer calls that backend.
- An app that recorded a host and port pair, and no URL variable, gets no URL variable for that server type.
- The capture keeps both variable names of each pair and its server type (`pair+postgres:///PGPORT`), never the host, port, or password. So a replay in a clean shell sets the same pairs, also when `[env]` no longer names them. `backend_env` also holds `reproit:pairs`, which says that the CLI knows pairs.
- **Older captures.** A capture without `reproit:pairs` cannot say which pairs the app had. A Postgres or MySQL pair in the shell or in `.env` then points at a proxy and is not removed, and a Redis pair goes to the queue stand-in.
- **A recorded name that `[env]` no longer holds.** When it has a value in the shell or in `.env`, and no pair or queue rule takes it, it points at the proxy of its recorded scheme. A Kafka value has no scheme, so replay then stops with exit 2 before the app starts, and prints the `[env]` line to restore.
- Each pair in the shell or in a `.env` file points at a proxy, also one that record did not take. A pair of an unknown type points at port 1. A pair that the recorded app did not have is removed. A Redis pair that record did not take goes to the [queue stand-in](#job-queues-in-replay). For a capture that names no variables, such as an exported file, a Redis pair goes to the proxy when the capture calls Redis and the Redis URL variable is not set.
- A capture with no list of recorded variables also gets a variable that `[env]` renames.
- An authored capture gets all backend variables.
- An exported file holds no list of recorded variables. So its replay also sets each backend variable that the shell of `reproit` holds with a server in it, because the app can need it to start. The value points at the proxy, which has no recorded call for that backend, and a call to it diverges offline. The scheme, login, and database are those of the shell value. An empty value and a `sqlite`, `file:`, or `memory:` value stay as they are. A variable that is set nowhere is not made up.
- Otherwise replay removes the variable, also one in the shell of `reproit`, as in record.
- A backend variable that a `.env` file holds is set in each replay, so a call to a backend that the capture does not use diverges offline. See [`.env` files in replay](#env-files-in-replay).
- The URL scheme and database are the recorded ones, when the capture has them. The capture keeps the scheme and path of each backend URL, never the user, password, host, or query.
- With no recorded value, Postgres uses `postgresql://` and MongoDB the database of its recorded calls.
- With no value in the shell, replay uses a fallback on port 1 (SQL logins `reproit:reproit`).

### Job queues in replay

A queue with its own variable, such as `CELERY_BROKER_URL` or `QUEUE_URL`, is not recorded. Record passes the variable on unchanged. Replay never lets the app reach the real server:

- Each environment variable that is not an `[env]` name and holds a Redis, Valkey, or AMQP URL points at a local stand-in, whatever its name is. The login, the TLS options, and the host are replaced.
- A broker URL with another scheme (Sentinel, Redis Cluster, NATS, Kafka, MQTT, Pulsar, STOMP, Beanstalk) points at port 1, which refuses connections. `reproit` prints the variable name.
- The capture keeps the scheme and path of up to 16 of these variables, so replay sets them on a machine that does not have them.
- Celery reads `CELERY_BROKER_URL` before the broker in its code. Replay sets it to the stand-in when neither the shell nor the capture has it.
- The stand-in accepts messages from Celery and BullMQ. It delivers none and compares none. The output has a `QUEUE:` line, and `--json` has `queue` with `messages` and `variables`.
- Any other command gets an error reply, because its true reply is not known. When the replayed code sends one, a result other than a failure is no verdict (exit 2).
- `.env` and `.env.*` in the project root count too (at most 32 files of 1 MiB, no `.example`, `.sample`, `.template`, or `.dist`). Replay sets their queue variables. A variable in the shell wins. An `[env]` name that has no proxy in this replay, such as a `REDIS_URL` that only `.env` has, goes to the stand-in.
- Except for [the pairs that a proxy takes](config.md#host-and-port-variables), `<PREFIX>HOST` or `<PREFIX>HOSTNAME` with `<PREFIX>PORT` points at a stand-in when the prefix holds `REDIS`, `VALKEY`, `QUEUE`, `BULL`, `CELERY`, `BROKER`, `RABBIT`, or `AMQP`, or the port is 6379 or 5672. Well-known ports of web, mail, and SQL servers do not count.
- Such a host with no port variable becomes a name that does not exist, and `reproit` prints the variable. The app can take the port from its code, and a real server can listen there.
- **Limit:** replay cannot replace an address that is only in the code, in another config file, or in a `.env` file outside the project root. The app then reaches the real server, and `upstream_sockets` does not count it. For these apps, stop the server or block the network before a replay.

### `.env` files in replay

The files are `.env` and `.env.*` in the project root, with the limits above. A loader in the app must not take a live server from them.

- A pair with a host in one of these files points at a proxy, as above.
- Each `[env]` name with a value in one of these files gets a replay URL. A queue URL goes to the stand-in, and each other one to its proxy. The scheme and database come from the shell, else from the file. A `sqlite`, `file:`, or `memory:` value names no server and stays.
- A loader that keeps set variables needs no more. This covers the defaults of dotenv and pydantic-settings, and `node --env-file` and `process.loadEnvFile`.
- An override loader needs a guard. Replay adds it only when a file has a value for a variable that replay controls (the `[env]` names and pairs that it sets, and the queue variables).
- With the guard, a read of a file named `.env` or `.env.*` returns the replay values for these variables. All other lines stay as they are, and the file on disk does not change.
- Node gets the guard with `--require` in `NODE_OPTIONS`, after your options. It covers `fs.readFileSync`, `fs.readFile`, and `fs.promises.readFile`.
- Python gets it as a `sitecustomize` first on `PYTHONPATH`, before your paths. It covers `open` and `io.open`, and it then runs your `sitecustomize`.
- The guard files are in the `guard` folder of the cache (`[store] cache_dir`). The values go to the app in `REPROIT_ENV_GUARD`, never to disk. When `reproit` cannot write the guard, the replay stops.
- **Limit:** there is no guard for other runtimes, such as `dotenvy::dotenv_override` in Rust or DotNetEnv in .NET, which overrides by default. In these apps, load `.env` without override when `REPROIT_MODE` is `replay`.
- **Limit:** the guard does not apply to `python -E`, `-I`, or `-S`, to a command that replaces `NODE_OPTIONS` or `PYTHONPATH`, or to a read with other functions, such as `fs.createReadStream` or `os.open`.

### Replay, trace, and jobs

| Variable | Value |
|---|---|
| `PORT` (`[app] port_env`) | Replay only: a free port for the app |
| `TZ` | Replay only: the timezone of the capture host, when this machine has another one |
| `PYTHONHASHSEED` | Record: the seed in your shell, else a random one for the run. Replay: the recorded seed |
| `REPROIT_INTERNAL_HOSTS` | Comma-separated `[trace] internal_hosts`. Empty means none |
| `REPROIT_REPLAY_JOB`, `REPROIT_REPLAY_OP` | Job replay only: the job name and recorded op ID |

Replay also puts the port in the app command: `$PORT`, `${PORT}`, and the number in `--port N`, `-p N`, `--bind host:N`, `-b host:N`, and `--urls http://host:N`.

Record mode takes upstream URLs and pairs from its own environment and relays startup and auth bytes unchanged.

### Timezone

Drivers such as Node `pg` write a `Date` in the timezone of the process, so the same instant has other bytes in another timezone.

- Record keeps the timezone of the app in the optional capture field `timezone`: `TZ`, else the IANA name from the OS, else the POSIX rule in `/etc/localtime`, such as `UTC0`.
- Replay sets `TZ` to it. The recorded timezone wins over a `TZ` in your shell. To use another one, put it in the app command: `["env", "TZ=Asia/Tokyo", "node", "server.js"]`.
- A capture from before `v0.4.7` has no timezone. When its calls differ only in the UTC offset of a timestamp, the `diverged` output has a `hint` with the command to run, such as `TZ=UTC reproit <id>`.
- On Windows, Node.js reads an IANA name in `TZ`. Python reads only `UTC` or a POSIX rule, and .NET ignores `TZ`.

### Python hash seed

Python orders a `set` of strings by a hash seed that is random in each process. A query that lists a `set` (Django `get_for_models`) then has other bytes in each replay, and replay diverges.

- `reproit proxy` sets `PYTHONHASHSEED` for the app and keeps it in the optional capture field `python_hash_seed`. Replay sets it again. The recorded seed wins over the one in your shell.
- Without a seed in your shell, each run of `reproit proxy` draws a new random seed. Tradeoff: all Python processes of one run share that seed, where Python alone gives each process its own.
- `wrap_lambda` records inside a process that already has a seed, so its captures have none. Captures from before this field and authored captures also have none. For these, sort the `set` in the app.

## Control frames

```json
{"id":1,"t":"hello","sdk":"node","version":"0.4.8"}
```

Frames are one JSON object per line (UTF-8, max 8 MiB). Each shim frame has an `id` unique on the connection, echoed in the reply.

A shim uses one loopback TCP connection per process. The Python ASGI middleware uses one more for each running event loop. A forked Python child opens its own connection. The `start` and `end` of an op always go on the same connection.

| Shim sends | Record reply | Replay reply |
|---|---|---|
| `hello` | `{"id":1,"t":"hello","mode":"record"}` | The same with `"replay"` |
| `start` | `{"id":2,"t":"ok"}` | `{"id":2,"t":"ticks","ticks":{...}}` |
| `skip` | `{"id":2,"t":"ok"}` | An error |
| `end` | `{"id":3,"t":"ok"}` | The same |
| Anything invalid | `{"id":n,"t":"error","message":"..."}` | The same |

```json
{"id":2,"t":"start","op":"<op>","req":{"method":"GET","target":"/x?a=1","headers":[["host","a"]],"body":{"text":""}}}
```

```json
{"id":3,"t":"end","op":"<op>","outcome":{"status":500,"error":{"kind":"TypeError","message":"...","frame":"server.js:22"}},"ticks":{}}
```

```json
{"id":4,"t":"skip","op":"<op>","target":"/upload","reason":"too_large"}
```

### Skipped requests

A shim sends `skip` in place of `start` for a request or job that it cannot record.

- `reason` is `too_large` (a body over 4 MiB, or a frame over 8 MiB) or `unreadable` (a body that the shim could not read to its end or in time, or a payload that is not JSON).
- **Body wait.** In record, the Rust and .NET shims read at most 4 MiB ahead. They stop after 250 ms with no new bytes, or after 2 s in all, and the rest of the body then streams to the handler. So a paused or slow upload works but makes no capture.
- The request runs as an op with tagged calls, and the shim sends `end`. So its calls never go to another op in flight.
- It never becomes a capture. A failure counts in `dropped_too_large` or `dropped_incomplete`.
- A skipped job inside another op sends nothing, and that op keeps the calls.
- An engine before this frame answers with an error, and the request then runs without an op.

### Fields

| Field | Rule |
|---|---|
| `trace`, `parent` | Optional on `start`. A trace ID is 1 to 64 chars of `[A-Za-z0-9_-]`. Shims make 32 lowercase hex from the OS random source |
| `payload`, `metadata` | In job replay, the `ticks` reply also holds `"payload":{"text":"..."}` and, when recorded, `"metadata":[["id","7"]]` |
| Bodies | `{"text":"..."}` for UTF-8, else `{"b64":"..."}`, max 4 MiB. Over the limit the shim sends `skip` |
| `no_wait` | Optional on `start` and on its record reply. See [Handlers that do not wait](#handlers-that-do-not-wait) |
| `capture_response` | A record `start` reply may add `true`. Only then does the shim copy that response (replay always does) |
| `outcome.response` | `{"status":200,"headers":[[...]],"body":{"text":"..."}}`. Over 4 MiB, the shim sends no `response` |
| `capture_reason` | Optional on an outcome, max 1,000 chars, cut by the shim. It makes the op a failure like a 5xx |
| `outcome.unrecorded` | Optional in replay only. It says which value the app read live because the capture does not hold it. `reproit` then reports an error in place of `fixed` |

### Waiting and ending

- The shim waits for the `start` reply before the handler runs, except as [Handlers that do not wait](#handlers-that-do-not-wait) allows. Record waits at most 2 s, then runs without Repro It (fail open).
- **Engine that hangs.** In record, one missed deadline makes the shim skip the engine for 30 s: requests and jobs run at once and make no capture. Then one op tries the engine again. An op whose `start` timed out still gets an `end`, with status 499, so that it does not stay open in the engine. Replay never skips.
- Replay fails the request with 500 if ticks do not come (fail closed).
- **Open calls.** When a failed op ends with a call that has no reply, the engine waits at most 1 s for it. Then it drops the capture and counts it in `dropped_incomplete`.
- `end` is fire-and-forget. Record sends the ticks that were read. Replay sends `"ticks":{}`.
- The shim sends `end` before the last byte of the response, or before the job function returns. A signal can end the process as soon as the client or the queue has the result.
- Only a streamed response in Node.js can end before its `end`.
- When the app drops an op (a timeout, a cancelled task), the shim still sends `end`, with status 500 for a job.
- **Client that goes away.** A request whose client leaves before it has the whole response is no success. In record the shim sends status 499 with no `response`, which writes no capture. It sends the real status when the app had already answered with 500 or more, and the error when the app failed for another reason. In replay the shim sends no `end`, so `reproit` reports that the app did not answer. Only an app failure (an uncaught error, a 5xx head that went out, or `captureNow`) still gets its `end`.
- **WSGI limit.** A WSGI app cannot see a lost client before it returns its body, so there the shim sees only a body that the server closes early.
- An `end` that is over 8 MiB or is not valid JSON costs the capture and never the request.
- **Refused frames.** The engine answers a frame that it cannot read with `error`, counts it in `bad_frames`, and prints a warning. A frame nested deeper than 127 levels is such a frame. When it can still read that the frame is the `end` of an op, the op leaves the ops in flight at once and counts in `dropped_incomplete`.
- On exit, the engine reads a closed connection to its end, also when its replies no longer reach the app. So no `end` that the app sent before it exited is lost.

### Handlers that do not wait

In record, the reply to a `start` can add `"no_wait":true`. The shim can then run the next handlers of that connection at once, and the calls of an op can reach a proxy before its `start` reaches the engine.

- The engine allows this only when each call of the app since its first op had a tag, and two or more ops are in flight. `[record] sample_success` and tail capture also prevent it, because the shim must then know `capture_response` before the response.
- **With the permission**, each `start` has `"no_wait":true`, also when its handler waits. The shim still waits when the last reply that allowed it is over 1 s old, so an engine that hangs is found as before. It always waits for the reply to `skip`.
- **A later reply without `no_wait`** takes the permission back. From then on the handlers wait, and each `start` has `"no_wait":false`. Frames keep their order on a connection, so the engine then knows that no such `start` is still on its way.
- The permission belongs to one connection. A new connection starts without it, and a shim that never got it sends no `no_wait`. Replay never gives it.
- **Tagged call before its `start`.** The engine keeps it for the op, at most 10 s and for at most 4,096 ops. When it must give one up, it counts the calls in `dropped_unattributed`, and a `start` of that op that comes later makes no capture (`dropped_incomplete`). A tagged call of an op that ended is dropped at once.
- **Untagged call.** While a connection has the permission, such a call goes to no op, also with one op in flight, because another `start` can be on its way. All ops in flight become ambiguous, and the engine takes the permission back until the app starts again. An op whose `start` was on its way then makes no capture (`dropped_incomplete`).

### Connection close

EOF, a reset, or an error means that the app ended.

- Each open op becomes a capture with `"status":"process_crashed"` and error kind `process_crashed`. It holds the calls recorded before the close, `boot`, and `support`, but no ticks. It counts in `crashed`.
- After `reproit proxy` passes a stop signal (SIGINT, SIGTERM) to the app, open ops are dropped and counted in `dropped_at_stop`, because the app ended on that signal.
- Replay ignores a close.
- A capture with no `status` field counts as `failed`.

### Ticks

```json
{"clock":[1765800000000.5],"rand":[0.25],"uuid":["..."],"env":{"NAME":"v"},"auth":[],"values":{"flags":[{"beta":true}]}}
```

Every field is optional.

| Field | Content |
|---|---|
| `clock` | Unix ms as float |
| `rand` | Values in `[0, 1)` |
| `uuid` | UUID values |
| `env` | `null` means unset |
| `auth` | Claims of each verify-auth call, `null` for a failed check |
| `values` | Name to list of record-value reads in order |

- At most 100,000 entries in total.
- A `values` name is 1 to 256 bytes with no control char, and its list is not empty.
- Each value is at most 4 MiB as compact JSON.
- Captures over a limit are dropped (`dropped_too_large`).
- Values are redacted like HTTP bodies.
- A shim records no value or claims nested deeper than 100 levels. Node.js and Python record `null` in that place. Rust records `{"reproit_unrecorded":"<why>"}` for a value, and `null` for claims.
- Names that start with `reproit:` belong to the shim. `recordValue` calls `f` for such a name and records nothing.

| Reserved name | Content |
|---|---|
| `reproit:random/<n>` | Requests of `n` random bytes, as lowercase hex. Each size has its own list, so a request of another size shifts nothing |
| `reproit:random-int/<min>/<max>` | Results of `crypto.randomInt` in Node.js |
| `reproit:clock` | `["app"]` when `clock` leaves out the reads of loggers and database drivers. Replay leaves them out only for such a capture, or for one with an empty `clock` |
| `reproit:real-kafkajs` | `["real"]` when Node.js kept the clock reads and random bytes of KafkaJS out of the tape. Without it, replay takes the ticks that KafkaJS recorded, and still gives KafkaJS the real time |

### Record filters

| Setting | Behavior |
|---|---|
| `[record] ignore_paths` | Exact path match, query ignored. `start` gets `ok` but no op opens (`ignored_requests`) |
| `[record] cooldown_secs` | Default 60, 0 is off. One capture per shape per window |

- An ignore path starts with `/`, has no `?`, `#`, or space, and is at most 256 bytes. At most 64 entries. An empty list tracks all.
- A shape is method, route (path without query, with ID segments as `:id`), status, error kind, and assert reason. The trace ID and the error message are not part of it.
- Held back captures count in `suppressed_duplicates`, with a warning at exit. Notices use the same shape.

## What a shim does

1. **Inbound.** Make the op ID, send `start`, run the handler with the op ID in async context, and send `end` with status and error identity.
   - Record op ID: 16 lowercase hex from the OS random source. Replay op ID: the `x-reproit-op` header.
   - Error identity: `kind` (exception type), `message`, and `frame` (first app frame as `path:line`, or `null`).
   - The request body is captured and passed through unchanged.
2. **Trace.** Record takes `x-reproit-trace` when valid, else makes one (edge service), and takes `x-reproit-parent` when valid. Replay uses the trace header or a new one. The engine ignores trace and parent in replay.
3. **Ticks** (only inside an op): clock, random, UUID v4, and `env(name)`.
   - Record appends. Replay serves in order.
   - When a list runs out, clock repeats its last value and env reads the real variable. Random and UUID come from a PRNG seeded with the op ID.
4. **Verify-auth.** Record runs the check and appends its claims (never the token), or `null`. The claims are copied to JSON at the call. Claims with no JSON form, such as a cycle, count as `null`. Replay returns the next claims without calling the check. `null` or an empty list throws the auth replay error of the shim.
5. **Record-value.** Record calls `f` and appends its JSON result to `values[name]`. It is `null` when the result has no JSON form or has more than 100 levels in Node.js and Python. The app always gets its own value or error.
   - Replay returns the next value without calling `f`. A spent list or unknown name calls `f`.
   - .NET checks the value against `T` and falls back to `f`.
   - Outside an op it only calls `f`. Values travel in `start` and `end`, with no extra frame.
6. **Outbound.** Inside an op, HTTP calls get `x-reproit-op: <op>`. Calls to an internal host also get `x-reproit-trace` and `x-reproit-parent`.
   - The host match ignores case. An entry without a port matches every port. A URL without a port uses 80 or 443. IPv6 uses brackets (`[::1]:8001`).
   - `tagSql(sql)` returns `/*reproit:<op>*/ <sql>` inside an op, else `sql`.
7. **Jobs.** Record makes a new op (trace and parent from the current op, if any) and sends this `start` request:

   ```json
   {"method":"JOB","target":"/<name>","headers":[["id","7"]],"body":{"text":"<payload JSON>"}}
   ```

   - `headers` is the metadata. The engine moves both into the capture field `job` (`{"name","payload","metadata"}`). HTTP captures have no such field.
   - `end` has status 200, or 500 with the error identity. A passing job sends its result as `response` (status 200, no headers, the JSON as body) under the `capture_response` rules.
   - Replay: when `REPROIT_REPLAY_JOB` equals `name`, the first call uses `REPROIT_REPLAY_OP` and the payload and metadata from the `ticks` reply.
   - The replay function (`replayJobs`) makes that call itself, waits for the reply to `end`, and exits 0.
   - Replay sends no HTTP request and waits for the `end` of the job. A job that never sends `start` is an error with no verdict.
   - Cloud gets the route `job:<name>`.
8. **`captureNow(reason)`.** Marks the op (first reason wins) and sends it as `capture_reason`, even on 2xx. No effect outside an op.

Shims never patch drivers unless an opt-in tagger is on ([sdks.md](sdks.md#attribution)). Node sends a named statement unnamed. Python skips t-strings, `copy()`, and `stream()`. Any shim or socket error in record mode runs the handler as if Repro It were absent.

## Wire proxies

| Proxy | One call is |
|---|---|
| Postgres v3 | Client messages up to `Sync`, one `Query`, or a prepare-only trip ending in `Flush` |
| Redis RESP2/3 | One command and its reply |
| MySQL 4.1 | `COM_QUERY`, `COM_STMT_PREPARE`, or `COM_STMT_EXECUTE` and the full reply |
| SQL Server TDS 7.4 | A `SQLBatch`, an RPC, or a transaction request and its reply |
| MongoDB `OP_MSG` | One command and reply (`requestID`/`responseTo`) |
| HTTP/1.1 | One request |
| HTTP/2 | One stream and its trailers |
| NATS | One `PUB` or `HPUB`, and the `MSG`/`HMSG` reply when it has a reply subject (JetStream publish, request) |
| AMQP 0-9-1 | One `Basic.Publish` with its content, and its `Basic.Ack`/`Nack` in confirm mode |
| Kafka | The records of one op in one `Produce` request (v3 to v8, uncompressed) and their results. `acks=0` has none |

### Postgres

- In record, `SSLRequest` gets `S` with a certificate of the local CA, or `N`. Replay answers `N`.
- The proxy strips the first `/*reproit:<op>*/ ` from `Query` and `Parse`. The same text in a literal, a quoted name, or another comment is data of the app and stays. The MySQL and SQL Server proxies do the same. A `Bind` takes the tag of its `Parse`.
- A `Query` that is only `/*reproit:hold=<op>*/` gives the connection to that op: each later statement without a tag belongs to it, except `BEGIN` and `ROLLBACK`. `/*reproit:hold=*/` ends the hold. A tag still wins. The server gets an empty query. A pool sends the hold each time it lends the connection.
- A `CopyData` message with the body `reproit:hold=<op>` is the same hold with no reply, so a shim sends it in one write with the next statement. An empty op ends the hold. The statement text then stays the same for each op, and the driver keeps its prepared statements.
  - Send it only when no reply is due on the connection. Else it can be a row of a `COPY`, so the proxy forwards it and stops recording the connection.
  - The server never gets it from a proxy that records. Postgres ignores `CopyData` outside of a `COPY`, so it also does no harm after the proxy stops recording the connection.
- The rows of a cursor belong to the op that opened it, also when the connection has another hold later.
- A connection can run a statement that an earlier op prepared, with only `Bind` and `Execute`. The capture then also holds the `RowDescription` or `NoData` that the server sent for the statement, after `BindComplete`. This is the only message that record adds. Replay matches the run with or without its `Parse`, and answers only the messages that the live client sent.

### Redis

- `REPROIT.OP <op>` tags the next command. The proxy answers `+OK` in reply order and never forwards it. A malformed tag gets `-ERR`.
- `REPROIT.HOLD <op>` tags every command until the next `REPROIT.HOLD`, for a connection that one operation at a time has for itself. The proxy answers it in the same way. `REPROIT.OP` still wins for the next command.
  - The connection must have set the client name `reproit-lease` (`CLIENT SETNAME`), else the tag gets `-ERR`. A client sets its name again when it reconnects, so the proxy knows that the tag is gone.
  - On such a connection, a call without a tag is recorded for no operation, and no capture of the operations in flight is kept (`dropped_incomplete`). Setup and `QUIT` do not count.
- `HELLO` and `AUTH` take any credentials in replay. A recorded reply to the same call (with each password masked) wins. Else the proxy answers as a standalone Redis 7.4 does. It refuses only what Redis refuses with any credentials, such as `NOPROTO` for a protocol other than 2 or 3.
- A replay connection can use another protocol than the recording did, for example after a client upgrade. Replay then changes each recorded reply and `--answer` to the protocol of the connection. RESP3 types become RESP2 types. In the other direction, the command gives the RESP3 type: maps (`HGETALL`, `CONFIG GET`, `XREAD`, `XREADGROUP`), sets (`SMEMBERS`, `SINTER`, `SUNION`, `SDIFF`, `SPOP` with a count), scores, and pairs (`WITHSCORES`, `WITHVALUES`, `ZPOPMIN`, `ZPOPMAX`). Other commands, and replies inside `EXEC` or a script, change by type only. A reply that nests deeper than 64 levels diverges.
- `ECHO` is relayed and never recorded. Replay sends back the bytes of the live call.
- StackExchange.Redis opens a second connection that subscribes to `__Booksleeve_MasterChanged`. The proxy relays that subscription, its messages, and `UNSUBSCRIBE`, and records none of them. Replay confirms the subscription and sends no message.
- `SUBSCRIBE` to any other channel, `PSUBSCRIBE`, `SSUBSCRIBE`, `MONITOR`, `CLIENT REPLY`, and other push frames fail open. In replay such a call diverges.

### MySQL

- The greeting offers no TLS, compression, optional metadata, or query attributes. Auth is relayed.
- An execute takes the tag of its prepare.
- The server never gets a tag: the proxy removes it from each query and prepare. A driver that caches statements by their text still prepares one for each op, so the proxy closes the old ones of ended ops when the same SQL is prepared again.
- Replay gives each prepare of a connection a new statement ID.
- Ping, init DB, reset, and close are relayed and not recorded.
- Replay accepts any credentials.

### SQL Server

- The proxy records `SQLBatch`, RPC `sp_executesql` and named procedures, `TransactionManager` requests, and `Attention`.
- `SqlClient` sends begin, commit, rollback, and savepoints as `TransactionManager` requests with no tag. Other clients send them as batches, such as `BEGIN TRAN` and `COMMIT`. The proxy treats both forms in the same way, as for Postgres:
  - A commit goes to the operation of the last tagged statement since the begin on that connection. A savepoint and a rollback to a savepoint do the same.
  - A begin and a rollback without a tag belong to no operation. Every capture holds them.
  - A transaction or savepoint with a name can hold a value of a request, so it is never in every capture. `__EFSavePoint` of EF Core is an exception.
  - The owner ends at a commit, a rollback, and a connection reset (`RESETCONNECTION` or `sp_reset_connection`). A statement with no certain owner stays untagged. With concurrent operations it counts in `dropped_ambiguous`.
  - Nested transactions have one owner. After an inner `BEGIN TRAN` with no tagged statement behind it, a commit has no certain owner.
  - A batch that holds a transaction statement and other statements is not one of these forms. Tag it.
- The limits are in [development.md](development.md#limits).

### MongoDB

- The tag is `comment` (`reproit:<op>` or starting with `/*reproit:<op>*/`). The proxy removes it before it forwards.
- `hello` replies lose `hosts`, `passives`, `arbiters`, `primary`, `me`, `compression`, and `topologyVersion`.
- `OP_COMPRESSED` and exhaust streams fail open. Checksums are not verified.

### HTTP/1.1 and HTTP/2

- HTTP/1.1 is a forward proxy, with `CONNECT` interception when `.reproit/ca.pem` exists. It removes `x-reproit-op`.
- HTTP/2 is h2c with prior knowledge on the proxy port or inside `CONNECT`, or TLS ALPN `h2`. Record offers `h2` only when the origin does.
- HTTP/2 uses the same call key as HTTP/1.1. gRPC binary messages and `grpc-status` trailers replay exactly.
- Streams share one upstream connection.
- An HTTP/1.1 response that is over the size limit, cut short, reset, or relayed raw makes the capture of its op incomplete, so it is dropped (`dropped_incomplete`). HTTP/2 does the same for a stream that the upstream resets or cuts short, or that passes on unrecorded. A call that the app gives up, such as a timeout, an abandoned body, or a cancelled stream, does the same.
- **Head that the proxy cannot record.** A header value that is not UTF-8 or more than 128 headers goes on with its own bytes, in both directions. The call is not recorded, and the capture of its op is dropped (`dropped_incomplete`). A request head over 64 KiB gets a 431.

### NATS

- `CONNECT` credentials are relayed and never recorded. `SUB` to `_INBOX.*` pairs replies.
- Any other `SUB` (a consumer), `tls_required`, and oversized or bad lines fail open.
- The header `reproit-op` or `x-reproit-op` tags the publish.
- Replay sends its own `INFO`, answers `PING`, and sends the recorded reply to the new inbox.

### AMQP

- Handshake, channel, declare, and bind methods are relayed and never recorded (`Connection.StartOk` credentials stay out).
- The header `reproit-op` or `x-reproit-op` tags the publish.
- `Basic.Consume`, `Basic.Get`, `Basic.Deliver`, `Basic.Return`, `Tx.Select`, and oversized or bad frames fail open.
- Replay answers the handshake, declares, and confirms itself.

### Kafka

- `ApiVersions` replies are capped to the versions that the proxy reads.
- `Metadata` replies point every broker at the proxy, so the client never bypasses it.
- The record header `reproit-op` or `x-reproit-op` tags a record.
- A producer puts the records of concurrent requests in one `Produce` request. Record mode gives each op one call with its own records only. The reply of that call holds only the partitions of those records, and each base offset is the offset of the first record of the op. A request whose records all say the same stays one call with the reply of the broker.
- Records with no tag in a request with tags follow the rule for untagged calls ([attribution](#attribution-in-record-mode)). With one op in flight they are part of its call. With two or more, those ops become ambiguous (`dropped_ambiguous`). With none, they count in `dropped_unattributed`.
- A record whose headers name two or more ops goes to none of them, and their captures are dropped (`dropped_incomplete`). The same applies to an op when the reply of the broker does not name a partition of its records. The proxy prints a warning in each of these cases.
- Consumer and SASL APIs (`Fetch`, `JoinGroup`, `SyncGroup`, `Heartbeat`, offsets, `SaslHandshake`), compressed batches, and other versions fail open.
- Replay answers `ApiVersions` (v0 to v4, and error 35 with the offered versions for a newer one), `Metadata` (one partition per topic), and `InitProducerId` itself. It also offers `Fetch` v4, which librdkafka (Confluent.Kafka) needs before it sends record batches, and it closes the connection on a `Fetch` request.
- Replay matches a `Produce` by its records, because the app can group them in another way than it did live. A recorded call with the same records is first. Else each record takes the first recorded record with the same topic, key, and value that no call has taken. A record with none is a divergence. An error of a recorded partition reaches the app for that topic. After a gap that another op left in a partition, an offset can be lower than the live one.

### All proxies

- **Upstream TLS (record).** A TLS URL option makes the proxy open TLS upstream while the app talks plaintext on loopback.
  - Certificates are checked with host name match. Databases, caches, and brokers use the Mozilla and system roots and `[proxy] upstream_ca`. HTTPS upstreams use the Mozilla roots and `upstream_ca` only.
  - Postgres follows libpq modes ([config.md](config.md#postgres-tls)). `require` does not check the certificate, and fails with `08001` if the server answers `N`.
  - An app that sends `SSLRequest` gets `S` and a certificate of the local CA, or `N` when TLS is only preferred and the server has none.
- Replay never opens upstream sockets.
- **Idle.** `[proxy] idle_timeout_secs` (default 300) closes a connection with no bytes either way. An HTTP body that is cut this way reaches the app as a transfer error, never as a complete body.
- **Fail open.** A frame that the proxy cannot parse stops the recording of that connection and relays its bytes.

### Call keys and support

- **Brokers.** A key covers the subject (NATS), exchange and routing key (AMQP), or topic and record keys (Kafka), and the payload. It leaves out headers, partitions, reply inboxes, timestamps, and producer IDs. A changed payload diverges. A publish that replay never makes is a missing write.
- **MongoDB.** A key leaves out `lsid`, `$clusterTime`, `txnNumber`, `$readPreference`, `recoveryToken`, `readConcern.afterClusterTime`, and the tag, and sets every `ObjectId` to zero. Calls with the same key replay in recorded order.
- **`support` list** (reusable in replay):
  - Postgres prepare-only trips without a literal or a parameter value. `messages` of a step (`P` Parse, `B` Bind, `D` Describe) tells two trips with one key apart.
  - Redis setup: `HELLO`, `AUTH`, `SELECT`, `PING` without a message, `READONLY`, `INFO`, the `CLIENT` forms that set up a connection, and the handshake of StackExchange.Redis: `CONFIG GET` of `timeout`, `databases`, `slave-read-only`, or `replica-read-only`, `SENTINEL MASTERS`, `CLUSTER NODES`, and `GET __Booksleeve_TieBreak`. `CLIENT SETNAME` is not recorded.
  - MySQL prepares without a literal, and the greeting.
  - A prepare with a literal goes only into captures whose op runs the same SQL.
  - MongoDB `hello`, `isMaster`, `ping`, `buildInfo`, `connectionStatus`, `endSessions`. Replay gives the recorded reply, or a plain `ok` without one. MongoDB logins are not recorded.
  - Driver session SQL: `SELECT @@max_allowed_packet`, `SELECT version()`, `SHOW`, `pg_type` lookups, `DISCARD`, `DEALLOCATE`, `RESET`, `UNLISTEN *`, `CLOSE ALL`, and an untagged `SET` or `set_config` of a known driver setting with a plain value, such as `client_encoding` or `TimeZone`.
  - Setup of Prisma 8, also with a tag: `SELECT set_config($1, $2, false)` when each parameter pair names an output format, such as `DateStyle`, the catalog lookup of a table in the schema `prisma`, and the read of `prisma.signatures`. A `set_config` of any other name stays with its op.
- **Values of a request never go into `support`.** Any other `SET`, such as `search_path`, `role`, `application_name`, or `app.user_id`, stays with its op. Replay answers a `SET` that the capture does not have, unless the op sets the same name to another value. The serverless recorders use the same list of settings on a warm connection.
- **Postgres notifications** reach the app and are never recorded, so replay sends none.

## Attribution in record mode

| Call | Goes to |
|---|---|
| Tagged with an in-flight op | That op |
| Tagged with an op that is not in flight | Dropped (`dropped_unattributed`). With [handlers that do not wait](#handlers-that-do-not-wait), kept for a `start` that comes later |
| Untagged, one op in flight and no ignored request | That op |
| Untagged, none in flight | `boot` before the first op when no ignored request is in flight, else dropped (`dropped_unattributed`) |
| Untagged, two or more in flight, or one beside an ignored request | All in-flight ops become ambiguous: no capture, `dropped_ambiguous`, and `ambiguous_by_protocol` |

When `dropped_ambiguous > 0`, `reproit proxy` prints a warning, on the first occurrence per protocol and after the exit stats:

```text
WARNING: 3 failed requests were dropped: untagged concurrent redis traffic made them ambiguous. Use instrumentPg(pg) or instrumentRedis(Redis) in Node, PgConnection or instrument_redis() in Python, ReproitCommandInterceptor (EF Core) or Reproit.TagSql in .NET. For StackExchange.Redis use AddReproitLease. See docs/sdks.md#attribution.
```

- Stats go to the sink as `stats-<record ID>.json.sealed` at start, at most every 5 s while ambiguity changes, and at exit.
- The record ID is random and stays in `.reproit/record-source`, so a restart clears its warning. Delete the object of a retired copy.
- With the Cloud sink, stats stay in the local cache and never reach Cloud.
- `reproit list` sums all stats objects that it can see and shows the same warning.

## Replay and matching

1. Before the request, calls match `boot`. During it, they match the `effects` of the op. After it ends, unmatched calls get an error but no divergence.
2. A call with key `k` takes, in order:
   1. An `--answer k` file.
   2. The answer in the capture (authored captures).
   3. The first unused effect `k`.
   4. A `support` effect `k`.
3. A transaction command can take the reply of the same command in another spelling (see below).
4. Connection setup calls get a neutral reply. A plain Postgres `BEGIN` or `ROLLBACK` can reuse its recorded reply. Anything else diverges. This includes a `SET TRANSACTION`, a `SET SESSION TRANSACTION`, and a Postgres `ROLLBACK AND CHAIN` or `ABORT AND CHAIN` that the capture does not have, because they can change what the queries of the request see.

### Transaction commands in another spelling

Commands in one cell are the same command. Case, spaces, and one `;` at the end do not matter.

| Database | Open | Commit | Roll back |
|---|---|---|---|
| Postgres | `BEGIN [WORK \| TRANSACTION]`, `START TRANSACTION` | `COMMIT` or `END`, `[WORK \| TRANSACTION]` | `ROLLBACK [WORK \| TRANSACTION]` |
| MySQL | `BEGIN [WORK]`, `START TRANSACTION` | `COMMIT [WORK]` | `ROLLBACK [WORK]` |
| SQL Server (batch) | `BEGIN TRAN`, `BEGIN TRANSACTION` | `COMMIT [TRAN \| TRANSACTION]` | `ROLLBACK [TRAN \| TRANSACTION]` |

- A command that opens a transaction can also name default modes: `ISOLATION LEVEL READ COMMITTED`, `READ WRITE`, and `NOT DEFERRABLE` in Postgres, and `START TRANSACTION READ WRITE` in MySQL.
- A named default mode matches a command without it only when the server, the database, and the role keep the default modes. Replay cannot check this, so the note says it. When the capture or the app changes these modes for a session, there is no match.
- A command with another mode, a name, a savepoint, a chain, or a comment never takes the reply of another spelling. Redis and MongoDB have no two spellings of a transaction command.
- Each pair gives a `NOTE` line in the text and Markdown output, and an entry in `transaction_equivalents`.

On divergence the app gets a protocol error:

| Protocol | Error |
|---|---|
| Postgres | `XX000` |
| MySQL | ERR 1105 |
| SQL Server | Error 50000 |
| Redis | `-ERR reproit replay diverged` |
| MongoDB | `{ok: 0, errmsg: "reproit replay diverged", code: 1}` |
| HTTP | 599 |
| NATS | `-ERR` or a 503 no-responders reply |
| AMQP | `Basic.Nack` in confirm mode |
| Kafka | Error 2 per partition |

The result is:

```json
{"result":"diverged","id":"f-...","upstream_sockets":0,
 "diverged":{"actual":{"key":"pg:select:...","call":{}},
             "expected":{"key":"pg:select:...","call":{}},
             "answer":"reproit f-... --answer pg:select:... answer.json",
             "answer_template":"reproit f-... --answer 'pg:select:...={...}'"}}
```

`expected` is the first unused effect of the same protocol, or `null`. Secrets in shown calls become `[REDACTED]` in every output.

## Results and exit codes

| Result | Meaning | Exit |
|---|---|---|
| `fixed` | Status under 500, no unhandled exception, no failed assert (`process_crashed` capture: 2xx) | 0 |
| `still_fails` | Status 500+, an unhandled exception, or a failed assert | 1 |
| `pass` | Success check: 2xx, no exception, no failed assert, no diff | 0 |
| `regression` | Success check: anything else | 1 |
| `diverged` | The code made a call that has no recorded reply | 3 |
| `not_called` | Trace replay: no request reached this service | 0 |
| error | Config, key, capture, or app start problem. The message has the exit status and last stderr lines | 2 |
| error (no verdict) | Replay cannot judge the run. See below | 2 |

- A `process_crashed` capture is also `still_fails` on `app_exited` or `no_response` within `[app] request_timeout_ms`.
- `still_fails` says that the replay failed, not that it failed for the recorded reason. When the status, the error kind, or the error message differs from the recorded one, the text output adds `WARNING: different failure: ...` and the JSON has `different_failure`. The result and the exit code stay. Digits, IDs, masked secrets, and the code location do not count as a difference.
- With a request that redaction did not change, or with a [proof](#proof-of-a-masked-capture), `fixed` with a 4xx that production did not answer prints `fixed (status 422, client error)` and a warning. The app now refuses the request, which can be the right fix or a sign that it still does not work. The exit code stays 0.
- A divergence that makes the app exit, before or after it listens, is still `diverged`. The output keeps the call key and the `--answer` command.
- No verdict: the app never started a job.
- No verdict: the request got no whole answer (a timeout, or a connection that closed early), and the `end` of the shim names no failure. An `end` with status 200 does not count then. A `process_crashed` capture is `still_fails` instead. An interim response (`1xx`) is not the answer.
- No verdict: in a trace replay, a service got its request and its shim sent no `end`. It is not `not_called`. The caller can answer without it, so replay gives it `[app] request_timeout_ms` more.
- No verdict: the replayed code asked a [job queue](#job-queues-in-replay) for data, and the result is no failure.
- No verdict: redaction changed a value that the app gets (in the inbound request, a `verify_auth` claim, a recorded value, or an HTTP reply), the result would be `fixed` or `regression`, the app answers a 3xx or 4xx that production did not answer, and the capture has no [proof](#proof-of-a-masked-capture). A masked value can be the cause. The message names each masked field, never its value. A 401 or 403 gets no verdict also with a proof. A 5xx of a success check stays `regression` with a warning.
- A masked value can also make the app take another branch and answer 2xx. Replay detects that only when a recorded call changes (`diverged`) or a success check finds another response. So a `fixed` result without a proof has a `warning` when redaction changed a value other than a built-in credential header (`authorization`, `cookie`, and the others in the redaction list). The exit code stays 0, and there is no `note`.
- No verdict: a failure capture gets a 2xx/3xx before the app made any of the recorded calls (a login redirect for a masked cookie, or missing in-memory state). A capture with no recorded calls gets a verdict as usual.

### Proof of a masked capture

A replay that gives `still_fails` with the recorded status and error shows that the masked values do not stop the failure. For a success capture, `pass` shows the same. This is the proof of the capture.

- A run with `--answer`, `--value`, or stored answers gives no proof. A proof of a run without them also counts for a run with them.
- The proof is a SHA-256 of the capture content, without its name and answers. A capture with other content has no proof.
- `replay`, `check`, `trace`, and MCP store it as an empty file in `.reproit/cache/proofs/`. The folder holds at most 1000 files, and the oldest go first.
- `keep` writes it into the check, under the reserved recorded value `reproit:proof`, so that `check` on another machine gives the same verdict. `reproit` 0.4.x opens such a check and ignores the proof.

With a proof, a new 3xx or 4xx other than 401 and 403 is `fixed` (or `regression` for a success check) with a warning. A proof says nothing about a branch that the fix adds. When that branch reads a masked value, `fixed` can be false and has no warning.

A success check with a recorded response is diffed. `--diff` reports the diff for bug captures without failing them:

```json
{"behavior": {"status": {"recorded": 200, "replayed": 500},
  "fields": [{"path": "$.total_cents", "recorded": 2900, "replayed": 290}],
  "body": {"recorded": "...", "replayed": "..."},
  "missing_writes": [{"key": "pg:insert:abc123def456", "call": "INSERT INTO orders ..."}]}}
```

- `status` is `null` when equal.
- `fields` holds at most 50 entries.
- `body` is used when the bodies are not both JSON.
- Redacted values are not compared.
- `behavior` is left out when nothing differs.

## Commands

| Command | Contract |
|---|---|
| `check` | Replays `.reproit/checks/` with stored answers |
| `keep <id>` | Writes `.reproit/checks/<id>.cap` only on `fixed` or `pass`, with the [proof](#proof-of-a-masked-capture) of the capture when it has one |
| `remove <id>` | Deletes from sink and checks. `--kept-only` deletes only the check (`"removed_from_sink": false`) |
| `rename <id> <name>` | Sets the display name of a kept check or trace. `""` clears it |
| `show <id>` | Prints the request, the recorded clock, the `verify_auth` claims, and each recorded call with its decoded reply. Alias: `inspect`. Flags: `--full`, `--json` |
| `list` | Newest first. Flags: `--kept`, `--all`, `--success` |

- `check` prints `PASS [bug|success] <id>: <note>` (exit 0) or `REGRESSION ...` (exit 1). Divergence is exit 3. With no checks it prints `no checks found` (exit 0).
- When Cloud refuses the report (401, 402, 403), passing checks exit 2. A run with no checks reads from Cloud once, so a revoked key fails there too. `--markdown` prints a GitHub step summary.
- `keep --answer <key> <file>` (repeatable) is stored. `--update` starts from the kept check and adds or replaces answers. A warning on stderr names each `--answer` key that no replayed call used.
- `list --json` gives `{"bugs", "traces", "unreadable", "warnings", "dropped_ambiguous", "ambiguous_by_protocol"}`, with `kept` on each row.
- `<id> --json` gives `result`, `id`, `name`, `capture_status`, `status`, `error`, `upstream_sockets`, `kind` (`failure`/`success`), `diverged`, and `behavior`. `queue` is present when a queue stand-in took messages.
- `transaction_equivalents` is present when replay matched a transaction command in another spelling. Each entry has `recorded`, `replayed`, `calls`, and `needs_server_defaults`.
- It also gives `warning` (one sentence) and `different_failure` (`recorded` and `replayed`, each with `status` and `error`) when they apply. `check --json` and the trace report have the same fields.
- `note` says what a pass shows: `bug fixed` for a bug, and a text that starts with `UNCHANGED` for a success check with a recorded response. It is left out for other results, and when there is a `warning`.
- `diverged.startup` is `true` when the call came before the replayed request or job. `diverged.hint` names a likely cause, when there is one.
- `show --json` gives `request`, `outcome`, `source` (`sink` or `kept check`), `call_count`, and `calls`. Each call has `n`, `phase` (`startup` or `request`), `key`, `call`, and `reply`. A SQL reply has `results`, each with `columns`, `rows`, and `row_count`, or with `command` or `affected_rows`. A reply that cannot be decoded has only `undecoded_bytes`.
- `show` gives at most 50 rows for each result, 200 calls, and 2,000 characters for each text. `--full` lifts these limits. `show` starts no app.

### Notices

| Target | Request |
|---|---|
| Slack | `{"text": ...}` |
| Linear | An `issueCreate` mutation |
| Jira | `POST {url}/rest/api/2/issue` (type `Bug`, basic auth `email:token`) |

Posts run in the background with a 10 s timeout, at most 8 in flight. Failures count in `notify_errors`.

## Trace replay

`.reproit/system.toml` or `--service name=path:cmd` lists the services ([traces.md](traces.md)). The MCP `trace` tool takes only service names of `system.toml`.

- The captures of each service for the trace load from its own sink and key.
- A capture whose parent op belongs to another capture in the trace is a hop.
- Every HTTP proxy sends calls for the recorded `host` of a hop live to the local app of that service. It sets `x-reproit-op` to the op of the hop. Everything else replays.
- The report has one line per service and the sum of `upstream_sockets`.

## Tail capture

```toml
[trace]
tail_capture_secs = 30   # 0 to 300
tail_buffer_mb = 32      # 1 to 1024
```

These settings turn on a record-mode ring buffer.

- Completed 2xx traced ops outside `ignore_paths` enter it with no redaction, encryption, disk, or network.
- Entries expire after `tail_capture_secs`, and the oldest go first past the size cap. An entry over the cap is not kept.
- With it on, every traced `start` gets `capture_response: true`.
- A flush writes the buffered ops of the trace as `kind: "success"` captures through the normal path (`sampled_success`).
- In trace replay, a success member whose response changed but stays 2xx counts as `fixed`.

| Sink | Signal |
|---|---|
| local | A traced failure writes `.flush-<trace_id>` in the sink folder. Proxies poll every 250 ms |
| cloud | A long-poll of `GET /v1/traces/flushes` |
| s3 | None |

Local proxies ignore markers older than 60 s and prune old ones.

The Cloud long-poll:

```text
GET /v1/traces/flushes?since_ms=<u64>&wait_ms=25000
Authorization: Bearer <org API key>
```

```json
{"now_ms": 1765800000000, "trace_ids": []}
```

- Cloud answers the moment a failure arrives, else empty after at most 25 s (self-hosted) or 6 s (hosted).
- At most one poll starts per second.
- The first call uses now minus `tail_capture_secs`.
- A reply has at most 1,000 IDs. Invalid IDs are dropped. A missing `now_ms` is an error.

Each trace is flushed once per 120 s. Signal errors print a throttled warning and never affect the app.
