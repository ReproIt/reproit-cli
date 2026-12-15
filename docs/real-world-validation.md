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
