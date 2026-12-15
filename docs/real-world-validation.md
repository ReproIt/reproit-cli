# Real-world validation: one historical bug fix

This note records one run of Repro It against a real bug in a public open-source backend. The
bug was fixed upstream. We recorded the failing request on the parent of the fix commit,
replayed it offline with no services, applied only the upstream fix, and replayed it again.

## The app and the bug

| Item | Value |
|---|---|
| Repository | https://github.com/DebuggingDork/PawSome-Backend |
| Stack | FastAPI, SQLAlchemy 2 with asyncpg, Postgres, Redis (`backend/` folder) |
| Fix commit | `007f7e23e5eda0dd44805d9f0260c61d2dc6d1b0` ("Fix pet response owner serialization", merged as PR #1) |
| Parent (the buggy version) | `1c9a5bf8bd6ce5e9f1d1e8dddd2650b4cc353ee3` |

`POST /pets` creates a pet for the signed-in user. The handler reads the user from Postgres,
counts the user's pets, inserts the pet, commits, reads the pet again, grants an achievement
(more reads and an insert), and then builds the response with
`PetResponse.model_validate(pet)`. `PetResponse` has a required `owner` field, but the
`PetProfile` model calls that relationship `user`, not `owner`. Validation fails with a
pydantic `ValidationError` ("owner Field required") and the request ends with status 500.

The upstream fix adds one line before the validation, `pet.owner = user`. It also changes the
spacing of one other line. The fix is in the app's own code. It adds no database call, so a
replay of the recorded calls can run the fixed handler to the end.

## Setup

The app is cloned into a temporary folder outside this repository. Its source is not in this
repository. `<reproit>` is this repository, and `<tmp>` is the temporary folder.

```sh
git clone https://github.com/DebuggingDork/PawSome-Backend.git <tmp>/app
cd <tmp>/app
git checkout 007f7e23e5eda0dd44805d9f0260c61d2dc6d1b0~1      # 1c9a5bf8
<reproit>/scripts/e2e-services.sh start <tmp>/svc            # Postgres 17 and Redis 8 on free ports
cargo build --release -p reproit-cli --manifest-path <reproit>/Cargo.toml
```

In `<tmp>/app/backend`:

```sh
uv add --editable <reproit>/sdk/python     # the shim, as a local path dependency
uv add greenlet                            # SQLAlchemy async needs it, the lock file left it out
printf 'JWT_SECRET=local-demo-secret-0123456789abcdef\nACCESS_TOKEN_EXPIRE_MINUTES=600\n' > .env
export DATABASE_URL=postgresql://app:secret@127.0.0.1:<pg-port>/shop
export REDIS_URL=redis://127.0.0.1:<redis-port>
```

The Alembic history at this commit does not create the `users` and `pet_profiles` tables, so
`alembic upgrade head` fails. The schema was made from the models instead:

```sh
uv run python -c '
import asyncio, app.models, app.models.user_achievement
from app.core.database import Base, engine
async def main():
    async with engine.begin() as c: await c.run_sync(Base.metadata.create_all)
asyncio.run(main())'
```

## Shim wiring

These are the only changes to the app for Repro It, in `backend/app/main.py`:

```diff
+import reproit
+
+reproit.install()  # before the app imports datetime and uuid
+
 from fastapi import FastAPI
 ...
 setup_cors(app)
+app.add_middleware(reproit.ReproItMiddleware)
```

No SQL tagger was added. The requests were sent one at a time, so every untagged call went to
the only request in flight.

## Record

```sh
reproit init -- sh -c 'exec uv run --no-sync uvicorn app.main:app --host 127.0.0.1 --port "$PORT"'
```

The app checks a bearer token. This first run kept the inbound request exact with this line in
`.reproit/config.toml` (see fix 2). From v2.2.1 the verify-auth hook replaces it, see
[Rerun on v2.2.1](#rerun-on-v221-auth-hook-with-default-redaction):

```toml
[redact]
inbound = false
```

A user was registered, and a token was taken from `POST /auth/login` on a plain run of the
app (no `reproit`). Then the app ran behind the proxies:

```sh
PORT=8765 reproit proxy -- sh -c 'exec uv run --no-sync uvicorn app.main:app --host 127.0.0.1 --port "$PORT"'

body='{"name":"Biscuit","species":"dog","breed":"Beagle","age_months":18,"gender":"male","bio":"Loves walks","lat":52.37,"lng":4.89}'
curl -i -X POST http://127.0.0.1:8765/pets -H "authorization: Bearer <token>" \
  -H 'content-type: application/json' -d "$body"
# HTTP/1.1 500 Internal Server Error
```

```text
$ reproit list
f-1797338929024-b9171c61  POST /pets  500  ValidationError: 1 validation error for PetResponse
```

The exit stats of the record run: 27 Postgres calls, 1 capture, 0 dropped requests.

## Replay offline, before the fix

Postgres and Redis were stopped (`<reproit>/scripts/e2e-services.sh stop <tmp>/svc`), and no
process listened on their ports. `DATABASE_URL` and `REDIS_URL` still named the stopped
servers.

```text
$ reproit f-1797338929024-b9171c61 --json
{"capture_status":"failed","error":{"frame":"app/api/routes/pets.py:121","kind":"ValidationError",
"message":"1 validation error for PetResponse\nowner\n  Field required [type=missing, ...]"},
"id":"f-1797338929024-b9171c61","result":"still_fails","status":500,"upstream_sockets":0}
exit code 1
```

## Replay offline, after the upstream fix

Only the diff of the fix commit was applied to the app:

```sh
git -C <tmp>/app diff 007f7e23~1 007f7e23 | git -C <tmp>/app apply
```

```text
$ reproit f-1797338929024-b9171c61 --json
{"capture_status":"failed","error":null,"id":"f-1797338929024-b9171c61","result":"fixed",
"status":201,"upstream_sockets":0}
exit code 0
```

The app log of that replay shows `"POST /pets HTTP/1.1" 201 Created`.

## Repro It bugs that this run found

The first attempts did not work. Each problem below was fixed in this branch with a
regression test.

1. Python shim: `isinstance` failed for the patched `datetime` class. `install()` replaces
   `datetime.datetime` with a subclass. Code that imports `datetime` after `install()` gets
   the subclass, but the op clock, C drivers, and parsers make real `datetime` values.
   python-jose checks `isinstance(claims["exp"], datetime)` before it encodes a JWT, so in
   record mode `POST /auth/register` failed with "Object of type datetime is not JSON
   serializable". The shim changed app behavior. Fix: a metaclass on the subclass makes
   `isinstance` and `issubclass` accept real `datetime` values
   (`sdk/python/src/reproit/_hooks.py`, test
   `test_isinstance_holds_for_patched_datetime_class`).
2. Engine: redaction masked the inbound request. The `authorization` header was stored as
   `[REDACTED]`, so replay sent a request with no valid token. The app answered 401, and
   replay reported `fixed` for a bug that never ran. The same happens to a masked `password`
   field on a login request. The run recorded the inbound request exact (sealed, as database
   and cache bytes are). After the run, inbound redaction became the default again, with an
   opt-out for such apps: `[redact] inbound = false` in `.reproit/config.toml` keeps the inbound
   request exact. With inbound redaction on, replay now refuses a `fixed` verdict when the app
   answers 401 or 403 to a request with masked values, and says to use the opt-out. Outbound
   HTTP call headers and HTTP replies are always redacted (`crates/engine/src/redact.rs`, test
   `inbound_request_is_redacted_unless_kept_and_the_mask_is_seen`).
3. Postgres proxy: asyncpg prepares a statement with Parse, Describe, and Flush, and waits for
   the description before it sends Bind, Execute, and Sync. Replay answered only at Sync, so
   the app hung on its first statement and replay ended with "the app did not answer within
   30000 ms". Fix: record and replay treat a prepare-only round trip that ends with Flush as
   its own call. Its reply ends with the reply to its last message, or at an error
   (`crates/proxy/src/pg.rs`, `pg_trip.rs`, `pg_replay.rs`, tests
   `flushed_prepare_records_and_replays_before_sync` and
   `flushed_prepare_error_waits_for_sync`).
4. Postgres proxy, found by the Python SDK overlap test after fix 3: the Bind of a flushed
   prepare is in a later round trip and has no SQL, so it had no op tag. With the asyncpg
   tagger and two requests in flight, both requests were dropped as ambiguous. Fix: each named
   statement keeps the op tag of its Parse, and a Bind takes it (`crates/proxy/src/pg_trip.rs`,
   checked in `flushed_prepare_records_and_replays_before_sync` and by
   `test_concurrent_requests_need_the_tagger`).

## Limits

- This is one bug in one small app. The bug is a validation error after the database calls.
  The fix adds no call, so replay could serve every call from the capture. A fix that adds or
  changes a query needs `--answer` for the new call.
- SQLAlchemy opens its connection pool on the first request that uses the database, and runs
  its setup queries (`select pg_catalog.version()` and others) on that connection. Those
  queries belong to that first request. The capture of a later request in the same process
  does not hold them. A second record run did `POST /auth/login` and then `POST /pets` in one
  process, and replay of that capture gave `diverged` (exit code 3) with
  `actual: pg:select:d30f844d4757  select pg_catalog.version()`. For
  this run, `POST /pets` was the first request in the record process (the token came from a
  separate plain run). This is a real limit for long-running production processes. An app
  that opens its pool at start would put the setup queries in the `boot` list. This run did
  not test that.
- The app needed two changes that have nothing to do with Repro It: `greenlet` (missing from
  its lock file on this platform) and a schema made from the models (its Alembic history is
  incomplete at this commit).
- The run used local Postgres 17 and Redis 8 on macOS. `POST /pets` used only Postgres. Redis
  was used by `POST /auth/register` in an earlier record run.
- A Flush wait after Bind or Execute, for example a `pg-cursor` batch, is still not served in
  replay. Fix 3 covers only round trips that only prepare (Parse and Describe).

## Rerun on the final v2.2 build

After inbound redaction became the default again, the whole run was repeated from a fresh
clone of the parent commit, with the same wiring and commands. The token came from
`POST /auth/register` on a plain run of the app. The same `POST /pets` request was recorded
twice, each time as the first request of a new record process: once with the default config,
and once with `[redact] inbound = false`. Then Postgres and Redis were stopped and their ports
were checked closed.

| Capture | Before the fix | After the upstream fix |
|---|---|---|
| Default config (inbound redacted) | error, exit 2: "the app answered 401 to the replayed request, whose secrets were redacted at record time, so replay cannot judge the fix. Record with `[redact] inbound = false` for this app" | the same error, exit 2 |
| `[redact] inbound = false` | `still_fails`, status 500, `ValidationError` at `app/api/routes/pets.py:121`, `upstream_sockets` 0, exit 1 | `fixed`, status 201, `upstream_sockets` 0, exit 0 |

With the default config, replay does not report a false `fixed`. With the opt-out, the result
is the same as in the first run.

## Rerun on v2.2.1: auth hook with default redaction

v2.2.1 stores each secret as a keyed placeholder `tok_<16 hex>` and adds the verify-auth hook
to the shims. The run was repeated with `scripts/prepare-demo.sh`, from a fresh clone of the
parent commit, with the default config (no `[redact]` opt-out). One change was added to the
wiring above, in `app/api/deps.py`:

```diff
-        user_id = verify_token(
+        claims = reproit.verify_auth(
             credentials.credentials,
-            TOKEN_TYPE_ACCESS
+            lambda token: verify_token_payload(token, TOKEN_TYPE_ACCESS),
         )
+        user_id = uuid.UUID(claims["sub"])
```

Postgres 17 and Redis 8 ran in Docker. The token came from `POST /auth/register` on a plain
run, with a random password and a random `JWT_SECRET`. `POST /pets` was recorded once, as the
first request of the record process. Then Docker was stopped and the ports were checked closed.

The decrypted capture held none of the token, the password, or `JWT_SECRET`. Its inbound header
was `authorization: Bearer tok_a32f590f5c2db2c3`, and `ticks.auth` held only the claims
`{"exp", "iat", "jti", "sub", "type"}`.

| Step | Result |
|---|---|
| `reproit <id>` on the parent | `still_fails`, status 500, `ValidationError` at `app/api/routes/pets.py:121`, `upstream_sockets` 0, exit 1 |
| `reproit <id>` with the upstream fix | `fixed`, status 201, `upstream_sockets` 0, exit 0 |
| `reproit keep <id>`, `reproit check` | kept, `PASS (1 checks)`, exit 0 |
| `reproit check` on the parent again | `REGRESSION <id>: status 500: ValidationError ...`, exit 1 |

With the hook, the default config gives the same verdicts as the opt-out did, and no live
secret is stored. The same capture was replayed once more with the hook taken out of
`deps.py`. The app answered 401 to the placeholder, and replay refused a verdict with exit 2:
"the app answered 401 to the replayed request, whose secrets were redacted at record time, so
replay cannot judge the fix. Wrap the token check in the shim verify-auth hook, or record with
`[redact] inbound = false`". The steps are in [stage-demo.md](stage-demo.md).

## Second app: Kutt, a Node.js and Express app on Postgres

The same sequence was run on a real fix in a Node.js app, with the Node shim.

| Item | Value |
|---|---|
| Repository | https://github.com/thedevs-network/kutt |
| Stack | Node.js, Express 4, knex 3 with `pg` 8, Postgres |
| Fix commit | `4a34cfe99384ee18fc423df030adb2b9ece44688` ("fix reset password error when user does not exist", merged with PR #798, https://github.com/thedevs-network/kutt/pull/798) |
| Parent (the buggy version) | `91ea35f7ae59a3d44ab275ef12eeb52f97ab2f94` |

`POST /api/v2/auth/reset-password` takes an email address. The handler calls
`query.user.update`, which runs a knex transaction: it reads the user, and returns `null` when
there is no such user. The caller destructures the result,
`const { user, updated_user } = await knex.transaction(...)`, so an unknown email address throws
`TypeError: Cannot destructure property 'user' of '(intermediate value)' as it is null` and the
request ends with status 500. The fix returns `{}` instead of `null`. It is one line in
`server/queries/user.queries.js` and adds no database call.

### Setup

The app is cloned into a temporary folder outside this repository. `<reproit>` is this
repository, and `<tmp>` is the temporary folder. The app at this commit does not start on
Node.js 26 (its `jwa` dependency reads `SlowBuffer`, which Node.js 26 removed), so the run used
Node.js 24.

```sh
git clone https://github.com/thedevs-network/kutt.git <tmp>/kutt
cd <tmp>/kutt
git checkout 4a34cfe99384ee18fc423df030adb2b9ece44688~1      # 91ea35f
npm ci --ignore-scripts                    # skips the better-sqlite3 build, the run uses pg
(cd <reproit>/sdk/node && npm ci && npm run build)
npm install --no-save --ignore-scripts <reproit>/sdk/node
cargo build -p reproit-cli --manifest-path <reproit>/Cargo.toml
docker run -d --name rp-nodeval-pg -e POSTGRES_USER=kutt -e POSTGRES_PASSWORD=<pw> \
  -e POSTGRES_DB=kutt -p 127.0.0.1::5432 postgres:17
```

`.env` (ignored by the app's git) sets `DB_CLIENT=pg`, the `DB_*` values of the container for
the migrations, a random `JWT_SECRET`, `MAIL_ENABLED=true` (the route needs it, no mail is sent
on this path), and `NODE_APP_INSTANCE=1`, which turns off the app's cron job that deletes
expired links every 30 seconds. The schema comes from the app's own migrations:

```sh
npx knex migrate:latest
export DATABASE_URL=postgres://kutt:<pw>@127.0.0.1:<pg-port>/kutt
```

### Shim wiring

These are the only changes to the app. They stay uncommitted in the clone, and the fix commit
does not touch these files, so they stay in place across `git checkout`.

```diff
 # server/knex.js: Kutt reads DB_HOST and DB_PORT, Repro It rewrites DATABASE_URL
-  connection: {
+  connection: process.env.DATABASE_URL || {

 # server/server.js
 const env = require("./env");
+const reproit = require("@reproit/node");
 ...
 const app = express();
+app.use(reproit.expressMiddleware());
 ...
+app.use(reproit.expressErrors());
 app.use(helpers.error);
```

No SQL tagger was added. One request was in flight at a time.

### Steps and results

```sh
reproit init -- node server/server.js       # then set the four [proxy] addresses to port 0
PORT=8765 reproit proxy -- node server/server.js
curl -X POST http://127.0.0.1:8765/api/v2/auth/reset-password \
  -H 'content-type: application/json' -H 'accept: application/json' \
  -d '{"email":"nobody@example.com"}'
# {"error":"An error occurred."}  HTTP 500
```

```text
$ reproit list
f-1797360965832-14f6558d  POST /api/v2/auth/reset-password  500  TypeError: Cannot destructure
property 'user' of '(intermediate value)' as it is null.  trace ae404e0be94697ebc3d5432fdb8aa3b4
```

The exit stats of the record run: 6 Postgres calls, 1 upstream connection, 1 capture, 0 dropped
requests. Then `docker stop rp-nodeval-pg`, and a connect to the Postgres port failed.
`DATABASE_URL` still named the stopped server.

| Step | Command | Result |
|---|---|---|
| 1 | record on `91ea35f`, as above | 1 capture, `TypeError` at status 500 |
| 2 | `reproit <id> --json` on `91ea35f` | `still_fails`, status 500, `TypeError` at `server/queries/user.queries.js:68`, `upstream_sockets` 0, exit 1 |
| 3 | `git checkout 4a34cfe`, then `reproit <id> --json` | `fixed`, status 200, `upstream_sockets` 0, exit 0 |
| 4 | `reproit keep <id>`, then `reproit check` | `kept .reproit/checks/<id>.cap`, then `PASS (1 checks)`, exit 0 |
| 5 | `git checkout 4a34cfe~1`, then `reproit check` | `REGRESSION <id>: status 500: TypeError: Cannot destructure property 'user' ... at server/queries/user.queries.js:68`, exit 1 |

### Repro It bug that this run found

5. Replay: the replayed request had the wrong `host` header. Replay always sent
   `host: 127.0.0.1:<replay port>`, not the recorded value. Kutt reads the host in a middleware
   that runs before every route, to find a custom domain, and queries
   `select * from "domains" where "address" = $1` with it. The parameter changed from
   `127.0.0.1:8765` to `127.0.0.1:<replay port>`, so the first replay gave `diverged` (exit 3)
   on that query, before the handler ran. Any app that uses the host (virtual hosts, tenant by
   domain, absolute links) has the same problem. Fix: replay sends the recorded `host` header,
   and uses `127.0.0.1:<port>` only when the capture has no usable host
   (`crates/cli/src/request.rs`, test `replay_request_keeps_the_recorded_host` in
   `crates/cli/tests/pure.rs`). The steps in the table above ran with the fix, on a new capture.

### Limits of this run

- One bug in one small app. The fix adds no call, so replay served every call from the capture.
- knex opens its pool lazily (`DB_POOL_MIN=0`), so the connection setup belongs to the first
  request. The recorded request was the first request of the record process.
- Redis was not used. Kutt uses Redis only as an optional cache and queue, and this route does
  not touch it.
- The run used Postgres 17 in Docker and Node.js 24 on macOS.
