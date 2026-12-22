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
| MySQL | [CampusFlow](https://github.com/enrico-garcia22/CampusFlow) | Express 5, mysql2 3.24.6, MySQL 8.4 | `e85a4b22`, `24d2db85` (#8) | 5 | Pass, no client workaround (re-run on the fixes after 0.2.0) |
| MongoDB | [express-mongodb-starter](https://github.com/sharjeelfaiq/express-mongodb-starter) | Express 5, mongoose 9, MongoDB 8.0 | `51288421`, `b7ef6a5f` (#143) | 0 | Pass, with mongoose `autoIndex` off |
| Outbound HTTP | [MuSync](https://github.com/NishFishASU/MuSync) | FastAPI, httpx | `ce95320d`, `20d25d4d` (#30) | 0 | Pass, local stub for the Spotify API |
| Rust | [atuin](https://github.com/atuinsh/atuin) | axum 0.7, sqlx, Postgres 16 | `5fe8ae05`, `a67cfc82` (#2232) | 3 | Pass |
| Fix adds a query | [MarketScraper](https://github.com/louiscoplot-ui/MarketScraper) | Flask, psycopg2, Postgres 17 | `5b73b9dd`, `91a16590` | 7 | Pass, `diverged`, then `fixed`, then `keep --update` |
| .NET 8 + EF Core | [Ferreteria-Razor](https://github.com/pi34-glitch/Ferreteria-Razor) | Razor Pages, Identity, EF Core 8 + Npgsql | `00a7842a`, `8e7619aa` (#8) | 7 | Pass, with a `timestamptz` answer (re-run after 0.2.0, see below) |
| .NET + EF Core | [KnowledgeQuiz.Api](https://github.com/abelpinheiro/KnowledgeQuiz.Api) | .NET 9, EF Core 9 + Npgsql | `984d6576`, `e99c42c4` (#18) | 2 | Fail: the `INSERT` key changes on every replay (see below) |

"Answers" counts the hand-written `--answer` replies that the replays needed. On the Kutt parent, 2 answers replaced Redis `SET` calls whose bytes changed because redaction masked the cached user row. For each pass: the parent replay gave `still_fails` with `upstream_sockets` 0, the fix gave `fixed` with `upstream_sockets` 0, `keep` and `check` gave `PASS`, and the reverted fix gave `REGRESSION`. Both .NET apps reached `still_fails` on the parent. On 0.2.0 neither passed the full cycle. After the fixes below, Ferreteria-Razor passes, so all 8 categories pass. KnowledgeQuiz.Api, a second app in the .NET category, still fails. Two SQL Server .NET candidates were rejected, because Repro It 0.2.0 did not record SQL Server. A first Kutt fix (`0ca47b77`) was rejected because it left the endpoint failing on a real database. Replay correctly gave `still_fails` for it.

The Kutt concurrency run is the same capture with background load. Without the auto-taggers, the same load lost the failing capture (`dropped_ambiguous` 1, with 1,374 ambiguous Postgres calls and 767 ambiguous Redis calls). With `instrumentPg` and `instrumentRedis`, it kept the capture with `dropped_ambiguous` 0.

Each app needed some setup that is not part of the bug: a URL variable mapping where the app reads host and port separately, the SDK middleware, and in some apps a replay-only switch. All patches are saved next to the results.

The fixes after 0.2.0 were re-run on CampusFlow, Ferreteria-Razor, and KnowledgeQuiz.Api with the same steps:

- **CampusFlow** records through the proxy with stock mysql2 3.24.6 and MySQL 8.4 (`fail_open` 0, 43 MySQL calls), and passes the full cycle with 5 answers.
- **Ferreteria-Razor:** with default redaction, the parent replay used to give a false `fixed` (302 to the login page). It now gives no verdict (exit 2). With `[redact] inbound = false`, the full cycle passes: the parent gives `still_fails` (exit 1), the fix gives `fixed` (exit 0) with 7 answers, `check` gives `PASS`, and the reverted fix gives `REGRESSION` (exit 1). The answers cover the fix's sales check, `BEGIN`, `SAVEPOINT`, `RELEASE`, `COMMIT`, the inventory `SELECT`, and the `DELETE` batch. The inventory answer returns the real row, with its `timestamptz` column. EF then deletes the inventory row and the product in one batch, whose call key differs from the recorded failing `DELETE`, so the recorded failure still replays on the reverted code.
- **KnowledgeQuiz.Api:** the diverged startup migration now prints its call key (`pg:alter:...`) and the `--answer` command. With answers for the migration, the request reaches the `INSERT INTO users`. That key changes on every replay, because its parameters hold the app's `DateTime.UtcNow` and a random bcrypt salt, and the .NET SDK records neither.

Limits found in this run:

- **Answer keys:** an answer replaces every call with its key, recorded ones included. An answer with the key of the recorded failing call hides that failure from `check`.
- **App-generated values:** a clock read or a random value that the app puts in a call (not through the SDK) changes the call key on every replay.
- **Background calls:** calls that the app sends at startup or from timers (Bull, cron, mongoose index builds) can land inside the replayed request. Replay can then give `diverged` on some runs only. A clock value in a startup call changes its call key on every run. Turn these off in replay mode (`REPROIT_MODE=replay`).

Fixed after 0.2.0, each with a regression test: Postgres answers with `timestamptz` and `numeric` columns, statements that the SQLAlchemy asyncpg dialect reused with the op tag of an earlier request (now 0 unattributed calls under concurrent requests), a fresh SQLAlchemy replay process that used up the recorded `BEGIN` and `ROLLBACK` when it connected, the mysql2 `CLIENT_QUERY_ATTRIBUTES` handshake (`ER_MALFORMED_PACKET` on MySQL 8.4), the false `fixed` when replay never reaches the recorded calls (now no verdict, exit 2), the answered `BEGIN` that did not open a transaction (Postgres and MySQL), the `error` with no call key when a divergence makes the app exit (now `diverged` with the key), replay setting backend URLs that the recorded app did not have, and `keep --update` storing an unused answer without a warning.

## SQL Server

Run on a Linux x86_64 host with `mcr.microsoft.com/mssql/server:2022-latest`, .NET 8.0, `Microsoft.Data.SqlClient` 5.2.3, and EF Core SqlServer 8.0.34. Every replay ran with the container stopped (`upstream_sockets` 0).

| App | Path | Record | Replay |
|---|---|---|---|
| [examples/mssql-dotnet](../examples/mssql-dotnet) | `SqlClient` and EF Core reads, tagged by `Reproit.TagSql` and `ReproitCommandInterceptor` | 8 SQL calls over 2 upstream connections, 2 captures, `fail_open` 0 | Both `still_fails` (status 200 with the failed assert), then `fixed` with a fix (status 422), `keep`, `check` `PASS`, and `REGRESSION` after the revert |
| [farmcentral](https://github.com/alpegulayni/farmcentral) | EF Core 8 + SqlClient, PR 38 (`9100c002`, fix `69b4de29`) | `GET /feed/stock` and `GET /feed/purchases` both returned 500 (`SqlException`), 2 captures | Parent: both `still_fails` with status 500. Fix: both `fixed` with 5 answers in all, both kept, `check` PASS on the fix and REGRESSION on the parent |

- **Answers on the example:** with the EF read changed to a new query, replay gave `diverged` and a key. An `--answer` with an `int` and `nvarchar` table made the replay give `fixed` (status 200), an empty table gave 404, an `{"error": {...}}` answer gave a `SqlException` with the given message, and `{"error": "timeout"}` closed the connection. Both `SqlClient` and EF Core read these answers. The first version failed in `SqlClient` until the answers copied two things from the recorded reply: a `DONEPROC` end for an RPC, and the key table count in `COLMETADATA` that follows an acknowledged column-encryption feature.
- **farmcentral:** the fix changes the SQL of both requests, so replay needs an answer for each new query. `GET /feed/stock` runs 3 new queries and `GET /feed/purchases` runs 2. Five answers in all drove both to `fixed` with status 200. They use `uniqueidentifier`, `nvarchar`, `bit`, `decimal(18,2)`, `decimal(18,3)`, and `date`. The purchases query reads four `DateOnly` columns, which EF Core maps to the SQL Server `date` type, and SqlClient reads them only from a `date` column. Typed as `datetime2` they fail with an `InvalidCastException` from `SqlBuffer.get_DateOnly`. Typed as `date` (for example `"2024-05-01"`) they work. EF Core also adds a `bit` column for `ProductionStage.HasValue`, so the answer needs it. `keep` stored both captures with their answers. `check` gave PASS for both on the fix and REGRESSION for both on the parent (status 500, "Cannot perform an aggregate function on an expression containing an aggregate or a subquery" for stock). farmcentral needed three setup changes that are not part of the bug: an `MSSQL_URL` variable for the connection string, the SDK middleware, and `--urls http://127.0.0.1:$PORT` in `[app] command`.
- **Dropped candidate:** Urbaniq returned 500 on real SQL Server also after its upstream fix, so it has no `fixed` result and was not used.
