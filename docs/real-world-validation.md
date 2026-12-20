# Real-world validation

Repro It was tested on real bugs that four open-source apps fixed upstream. For each bug: record the failing request on the parent of the fix commit, stop every service, replay offline, apply only the upstream fix, and replay again.

| App | Stack | Upstream fix | Bug |
|---|---|---|---|
| [PawSome-Backend](https://github.com/DebuggingDork/PawSome-Backend) | FastAPI, SQLAlchemy + asyncpg, Postgres, Redis | `007f7e23` (PR #1) | `POST /pets` returns 500: Pydantic `ValidationError`, the response needs `owner` but the model calls it `user` |
| [Kutt](https://github.com/thedevs-network/kutt) | Node.js, Express, knex + `pg`, Postgres | `4a34cfe9` (PR #798) | `POST /api/v2/auth/reset-password` with an unknown email returns 500: `TypeError` |
| [fastapi-redis-cache](https://github.com/a-luna/fastapi-redis-cache) | FastAPI, redis-py, Redis | [`e42e4e96`](https://github.com/a-luna/fastapi-redis-cache/commit/e42e4e96ebb5a40b32b37aa82bc7fde29a3200ca) (#47) | On a cache miss, `@cache()` serializes a value the cache refused and returns 500: `TypeError`. The Redis `TTL` and `GET` on the failing path are recorded. |
| [Mealie](https://github.com/mealie-recipes/mealie) | FastAPI, SQLAlchemy, Postgres | [`04fb3b98`](https://github.com/mealie-recipes/mealie/commit/04fb3b98d05bb6ab5ebd42a3060460b82ed90726) (#8600) | `PATCH /api/recipes/{slug}` with tag `Quick Serve!` returns 400 "Recipe already exists" when tag `Quick Serve` exists. The fix adds a `SELECT` by slug. |

The fastapi-redis-cache endpoint is a small harness that the validation wrote around the library, because the library has no app. The bug and fix are upstream. The request path is the harness code.

## Results

All four apps followed the same steps, with every database and cache stopped:

| Step | Result |
|---|---|
| `reproit proxy` on the parent commit | 1 capture |
| `reproit <id>` offline | `still_fails`, `upstream_sockets` 0, exit 1 |
| Apply the upstream fix, `reproit <id>` | `fixed`, `upstream_sockets` 0, exit 0 |
| `reproit keep <id>`, `reproit check` | `PASS`, exit 0 |
| Revert the fix, `reproit check` | `REGRESSION`, exit 1 |

The fastapi-redis-cache fix added no call, so it needed no `--answer`. The Mealie fix added a `SELECT` by slug. Its first replay after the fix reported `diverged` on that call key. The replay reached `fixed` after 22 answers, and those answers were written by hand from the `diverged` output. The recorded failure stops before Mealie builds its response, so the success path has no captured calls.

For PawSome-Backend, the decrypted capture held no token, password, or JWT secret. The `verify_auth` hook recorded only the token's claims.

Two findings from the Mealie run:

- The `verify_auth` hook called `jwt.decode`, which reads the clock. Replay timestamps differed from the recording, so a later `INSERT` diverged. The validation worked around this by clearing the operation context inside the verify function. The workaround uses a private SDK attribute, so the SDK needs a supported way to skip the call.
- A handled 4xx response is not captured by default. The validation captured it with `capture_now` in a middleware.

Redis, MySQL, MongoDB, and fixes that add new queries (`--answer`) are also covered by `./scripts/ci.sh` ([development.md](development.md#checks)).

## December 2026 suite

A second run covered the stacks above did not: Redis in Node, MySQL, MongoDB, outbound HTTP, Rust, .NET 8 with EF Core, concurrent traffic, and a fix that adds a query. Each app ran at the parent of the upstream fix with `reproit` 0.2.0 and the published 0.2.0 SDKs. Every database, cache, and HTTP upstream was stopped and its port checked closed before replay.

| Category | App | Stack | Parent, fix | Answers | Result |
|---|---|---|---|---:|---|
| Redis (Node) | [Kutt](https://github.com/thedevs-network/kutt) | Express, knex + `pg`, ioredis, Postgres, Redis | `5413a5bc`, [`0c0a3de1`](https://github.com/thedevs-network/kutt/commit/0c0a3de1b15d21cd8cc81ad2633186d12b869b1d) (#762) | 4 (2 on the parent) | Pass |
| Concurrent traffic | Kutt, same bug | Same, 1,500 background requests, 12 in flight | Same | 2 | Pass, `dropped_ambiguous` 0 |
| MySQL | [CampusFlow](https://github.com/enrico-garcia22/CampusFlow) | Express 5, mysql2 3.24.6, MySQL 8.4 | `e85a4b22`, `24d2db85` (#8) | 5 | Pass, with a client flag workaround |
| MongoDB | [express-mongodb-starter](https://github.com/sharjeelfaiq/express-mongodb-starter) | Express 5, mongoose 9, MongoDB 8.0 | `51288421`, `b7ef6a5f` (#143) | 0 | Pass, with mongoose `autoIndex` off |
| Outbound HTTP | [MuSync](https://github.com/NishFishASU/MuSync) | FastAPI, httpx | `ce95320d`, `20d25d4d` (#30) | 0 | Pass, local stub for the Spotify API |
| Rust | [atuin](https://github.com/atuinsh/atuin) | axum 0.7, sqlx, Postgres 16 | `5fe8ae05`, `a67cfc82` (#2232) | 3 | Pass |
| Fix adds a query | [MarketScraper](https://github.com/louiscoplot-ui/MarketScraper) | Flask, psycopg2, Postgres 17 | `5b73b9dd`, `91a16590` | 7 | Pass, `diverged`, then `fixed`, then `keep --update` |
| .NET 8 + EF Core | [Ferreteria-Razor](https://github.com/pi34-glitch/Ferreteria-Razor) | Razor Pages, Identity, EF Core 8 + Npgsql | `00a7842a`, `8e7619aa` (#8) | 6 | Fail: the fix adds a transaction, and an answered `BEGIN` does not open one |
| .NET + EF Core | [KnowledgeQuiz.Api](https://github.com/abelpinheiro/KnowledgeQuiz.Api) | .NET 9, EF Core 9 + Npgsql | `984d6576`, `e99c42c4` (#18) | | Fail: the fix adds a startup migration, and replay gives `error` with no call key |

"Answers" counts the hand-written `--answer` replies that the replays needed. On the Kutt parent, 2 answers replaced Redis `SET` calls whose bytes changed because redaction masked the cached user row. For each pass: the parent replay gave `still_fails` with `upstream_sockets` 0, the fix gave `fixed` with `upstream_sockets` 0, `keep` and `check` gave `PASS`, and the reverted fix gave `REGRESSION`. Both .NET apps reached `still_fails` on the parent but not `fixed`. Two SQL Server .NET candidates were rejected, because Repro It does not record SQL Server. A first Kutt fix (`0ca47b77`) was rejected because it left the endpoint failing on a real database. Replay correctly gave `still_fails` for it.

The Kutt concurrency run is the same capture with background load. Without the auto-taggers, the same load lost the failing capture (`dropped_ambiguous` 1, with 1,374 ambiguous Postgres calls and 767 ambiguous Redis calls). With `instrumentPg` and `instrumentRedis`, it kept the capture with `dropped_ambiguous` 0.

Each app needed some setup that is not part of the bug: a URL variable mapping where the app reads host and port separately, the SDK middleware, and in some apps a replay-only switch. All patches are saved next to the results.

Limits found in this run:

- **MySQL:** mysql2 3.24.6 sets `CLIENT_QUERY_ATTRIBUTES` even though the proxy greeting clears it. Through the proxy, MySQL 8.4 then refuses every query with `ER_MALFORMED_PACKET`. Workaround: `flags: ['-CLIENT_QUERY_ATTRIBUTES']` in the mysql2 options.
- **False `fixed`:** a failure capture whose replay ends before it uses the recorded calls can report `fixed`. This happened for a cookie-auth redirect (302) with redacted inbound data, and for a request that needs in-memory state from an earlier request (307). Use `verifyAuth`, `[redact] inbound = false`, or `recordValue` for such state.
- **Answers:** an answered Postgres `BEGIN` does not open a transaction, so a fix that adds `BeginTransaction` cannot replay to `fixed`.
- **Background calls:** calls that the app sends at startup or from timers (Bull, cron, mongoose index builds) can land inside the replayed request. Replay can then give `diverged` on some runs only. A clock value in a startup call changes its call key on every run. Turn these off in replay mode (`REPROIT_MODE=replay`).
- **App exit:** if a divergence makes the app exit (an unhandled rejection or a failed startup migration), the result is `error` with no call key.
- **Optional backends:** replay sets `REDIS_URL`, `DATABASE_URL`, `MYSQL_URL`, and `MONGODB_URL` also when the recorded app had none. Point an unused backend's `[env]` key at a variable that the app does not read.
