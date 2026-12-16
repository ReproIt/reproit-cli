# Real-world validation

Repro It was run against real bugs fixed upstream in two public apps. For each: record the failing request on the parent of the fix commit, stop every service, replay offline, apply only the upstream fix, replay again.

## FastAPI: PawSome-Backend

| Item | Value |
|---|---|
| Repository | https://github.com/DebuggingDork/PawSome-Backend (`backend/`) |
| Stack | FastAPI, SQLAlchemy 2 + asyncpg, Postgres, Redis |
| Fix | `007f7e23` "Fix pet response owner serialization" (PR #1), parent `1c9a5bf8` |
| Bug | `POST /pets` builds `PetResponse` (required `owner`), but the model calls the relation `user`. Pydantic `ValidationError`, status 500. Fix: one line, `pet.owner = user`, no new database call |

Results (v2.2.1, default redaction, Postgres 17 and Redis 8 stopped and their ports checked closed):

| Step | Result |
|---|---|
| Record on the parent | 1 capture, 27 Postgres calls, 0 dropped |
| `reproit <id>` on the parent | `still_fails`, 500, `ValidationError` at `app/api/routes/pets.py:121`, `upstream_sockets` 0, exit 1 |
| `reproit <id>` with the fix | `fixed`, 201, `upstream_sockets` 0, exit 0 |
| `keep`, `check`, then revert to the parent | `PASS (1 checks)`, exit 0. Then `REGRESSION <id>: status 500: ValidationError ...`, exit 1 |
| Same capture, auth hook removed | App answers 401 to the placeholder token, replay refuses a verdict, exit 2 |

The decrypted capture held no token, password, or `JWT_SECRET`: the header was `Bearer tok_a32f590f5c2db2c3`, and `ticks.auth` held only the claims.

### Reproduce

```sh
git clone https://github.com/DebuggingDork/PawSome-Backend.git app && cd app
git checkout 007f7e23~1
<reproit-cli>/scripts/e2e-services.sh start <dir>   # Postgres 17 and Redis 8 on free ports
cd backend
uv add --editable <reproit-cli>/sdk/python
uv add greenlet                          # missing from the app's lock file
printf 'JWT_SECRET=local-demo-secret-0123456789abcdef\nACCESS_TOKEN_EXPIRE_MINUTES=600\n' > .env
export DATABASE_URL=postgresql://app:secret@127.0.0.1:<pg-port>/shop REDIS_URL=redis://127.0.0.1:<redis-port>
```

The Alembic history at this commit is incomplete, so create the schema from the models (`Base.metadata.create_all`). App changes for Repro It: `reproit.install()` at the top of `app/main.py` (before `datetime` and `uuid` imports), `app.add_middleware(reproit.ReproItMiddleware)`, and in `app/api/deps.py` wrap the token check: `claims = reproit.verify_auth(token, lambda t: verify_token_payload(t, TOKEN_TYPE_ACCESS))`, then `user_id = uuid.UUID(claims["sub"])`.

```sh
reproit init -- sh -c 'exec uv run --no-sync uvicorn app.main:app --host 127.0.0.1 --port "$PORT"'
PORT=8765 reproit proxy -- sh -c 'exec uv run --no-sync uvicorn app.main:app --host 127.0.0.1 --port "$PORT"'
curl -X POST http://127.0.0.1:8765/pets -H "authorization: Bearer <token>" -H 'content-type: application/json' \
  -d '{"name":"Biscuit","species":"dog","breed":"Beagle","age_months":18,"gender":"male","bio":"Loves walks","lat":52.37,"lng":4.89}'
<reproit-cli>/scripts/e2e-services.sh stop <dir>
reproit <id> --json                                        # still_fails
git -C .. diff 007f7e23~1 007f7e23 | git -C .. apply       # the upstream fix only
reproit <id> --json                                        # fixed
```

Get `<token>` from `POST /auth/register` on a plain run (no `reproit`). Send `POST /pets` as the first request of the record process.

## Node.js: Kutt

https://github.com/thedevs-network/kutt (Express 4, knex 3 + `pg` 8, Postgres 17, Node.js 24). Fix `4a34cfe9` (PR #798), parent `91ea35f7`.
Bug: `POST /api/v2/auth/reset-password` with an unknown email destructures `null`: `TypeError`, status 500 at `server/queries/user.queries.js:68`.

Results: record (6 Postgres calls, 1 capture), then offline `still_fails` (exit 1), `fixed` with the fix (200, exit 0), `keep` and `check` `PASS`, `REGRESSION` after reverting (exit 1). All with `upstream_sockets` 0.

## Repro It bugs these runs found (all fixed, with regression tests)

| Area | Bug | Test |
|---|---|---|
| Python shim | Patched `datetime` broke `isinstance` (python-jose) | `test_isinstance_holds_for_patched_datetime_class` |
| Redaction | Masked `authorization` gave a false `fixed` on 401. Replay now refuses a verdict on 401/403 | `inbound_request_is_redacted_unless_kept_and_the_mask_is_seen` |
| Postgres | asyncpg prepare with `Flush` hung replay | `flushed_prepare_records_and_replays_before_sync` |
| Postgres | `Bind` of a flushed prepare had no op tag | `test_concurrent_requests_need_the_tagger` |
| Replay | Replay sent `host: 127.0.0.1:<port>`, not the recorded host (Kutt diverged) | `replay_request_keeps_the_recorded_host` |

## Limits

- Two small apps, one bug each. Neither fix adds a query. A fix that does needs `--answer`.
- SQLAlchemy and knex open their pools lazily, so setup queries belong to the first request. A capture of a later request in the same process diverged (`select pg_catalog.version()`, exit 3). The recorded request was the first in each process.
- Redis was not on either failing path.
