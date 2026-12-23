# Real-world validation

Repro It was tested on real bugs that open-source apps fixed upstream. Each result holds for the test conditions of its section.

## Method

1. Record the failing request on the parent of the fix commit with `reproit proxy`.
2. Stop every service.
3. Replay offline with `reproit <id>`.
4. Apply only the upstream fix and replay again.
5. Run `reproit keep <id>` and `reproit check`.
6. Revert the fix and run `reproit check` again.

A pass needs all of these results:

| Step | Required result |
|---|---|
| Record on the parent commit | 1 capture |
| Replay offline | `still_fails`, `upstream_sockets` 0, exit 1 |
| Replay with the fix | `fixed`, `upstream_sockets` 0, exit 0 |
| `keep`, then `check` | `PASS`, exit 0 |
| `check` with the fix reverted | `REGRESSION`, exit 1 |

Redis, MySQL, MongoDB, and fixes that add new queries (`--answer`) are also covered by `./scripts/ci.sh` ([development.md](development.md#checks)).

## Suite 1: four apps

All four apps passed every step, with every database and cache stopped.

| App | Stack | Upstream fix | Result |
|---|---|---|---|
| [PawSome-Backend](https://github.com/DebuggingDork/PawSome-Backend) | FastAPI, SQLAlchemy + asyncpg, Postgres, Redis | `007f7e23` (PR #1) | Pass |
| [Kutt](https://github.com/thedevs-network/kutt) | Node.js, Express, knex + `pg`, Postgres | `4a34cfe9` (PR #798) | Pass |
| [fastapi-redis-cache](https://github.com/a-luna/fastapi-redis-cache) | FastAPI, redis-py, Redis | [`e42e4e96`](https://github.com/a-luna/fastapi-redis-cache/commit/e42e4e96ebb5a40b32b37aa82bc7fde29a3200ca) (#47) | Pass |
| [Mealie](https://github.com/mealie-recipes/mealie) | FastAPI, SQLAlchemy, Postgres | [`04fb3b98`](https://github.com/mealie-recipes/mealie/commit/04fb3b98d05bb6ab5ebd42a3060460b82ed90726) (#8600) | Pass |

| App | Bug |
|---|---|
| PawSome-Backend | `POST /pets` returns 500: Pydantic `ValidationError`, the response needs `owner` but the model calls it `user` |
| Kutt | `POST /api/v2/auth/reset-password` with an unknown email returns 500: `TypeError` |
| fastapi-redis-cache | On a cache miss, `@cache()` serializes a value that the cache refused and returns 500: `TypeError` |
| Mealie | `PATCH /api/recipes/{slug}` with tag `Quick Serve!` returns 400 "Recipe already exists" when tag `Quick Serve` exists |

Notes:

- **PawSome-Backend:** the decrypted capture held no token, password, or JWT secret. The `verify_auth` hook recorded only the claims of the token.
- **fastapi-redis-cache:** the endpoint is a small harness that the validation wrote around the library, because the library has no app. The bug and fix are upstream. The request path is the harness code.
- **fastapi-redis-cache:** the Redis `TTL` and `GET` on the failing path are recorded. The fix added no call, so it needed no `--answer`.
- **Mealie:** the fix adds a `SELECT` by slug. The first replay after the fix reported `diverged` on that call key.
- **Mealie:** the replay reached `fixed` after 22 answers, written by hand from the `diverged` output. The recorded failure stops before Mealie builds its response, so the success path has no captured calls.

Findings from the Mealie run:

- The `verify_auth` hook called `jwt.decode`, which reads the clock. Replay timestamps differed from the recording, so a later `INSERT` diverged.
- The validation cleared the operation context inside the verify function as a workaround. It uses a private SDK attribute, so the SDK needs a supported way to skip the call.
- A handled 4xx response is not captured by default. The validation captured it with `capture_now` in a middleware.

## December 2026 suite

This suite covered stacks that suite 1 did not: Redis in Node, MySQL, MongoDB, outbound HTTP, Rust, .NET with EF Core, concurrent traffic, and a fix that adds a query.

- Versions: `reproit` 0.2.0 and the published 0.2.0 SDKs.
- Each app ran at the parent of the upstream fix.
- Every database, cache, and HTTP upstream was stopped, and its port was checked closed before replay.
- Each app needed some setup that is not part of the bug: a URL variable mapping where the app reads host and port separately, the SDK middleware, and in some apps a replay-only switch. All patches are saved next to the results.
- CampusFlow, Ferreteria-Razor, and KnowledgeQuiz.Api ran again with the same steps on a build that has the fixes [listed below](#defects-found-and-fixed).

| Category | App | Stack | Parent, fix | Answers | Result |
|---|---|---|---|---:|---|
| Redis (Node) | [Kutt](https://github.com/thedevs-network/kutt) | Express, knex + `pg`, ioredis, Postgres, Redis | `5413a5bc`, [`0c0a3de1`](https://github.com/thedevs-network/kutt/commit/0c0a3de1b15d21cd8cc81ad2633186d12b869b1d) (#762) | 4 (2 on the parent) | Pass |
| Concurrent traffic | Kutt, same bug | Same | Same | 2 | Pass |
| MySQL | [CampusFlow](https://github.com/enrico-garcia22/CampusFlow) | Express 5, mysql2 3.24.6, MySQL 8.4 | `e85a4b22`, `24d2db85` (#8) | 5 | Pass (later build) |
| MongoDB | [express-mongodb-starter](https://github.com/sharjeelfaiq/express-mongodb-starter) | Express 5, mongoose 9, MongoDB 8.0 | `51288421`, `b7ef6a5f` (#143) | 0 | Pass |
| Outbound HTTP | [MuSync](https://github.com/NishFishASU/MuSync) | FastAPI, httpx | `ce95320d`, `20d25d4d` (#30) | 0 | Pass |
| Rust | [atuin](https://github.com/atuinsh/atuin) | axum 0.7, sqlx, Postgres 16 | `5fe8ae05`, `a67cfc82` (#2232) | 3 | Pass |
| Fix adds a query | [MarketScraper](https://github.com/louiscoplot-ui/MarketScraper) | Flask, psycopg2, Postgres 17 | `5b73b9dd`, `91a16590` | 7 | Pass |
| .NET 8 + EF Core | [Ferreteria-Razor](https://github.com/pi34-glitch/Ferreteria-Razor) | Razor Pages, Identity, EF Core 8 + Npgsql | `00a7842a`, `8e7619aa` (#8) | 7 | Pass (later build) |
| .NET + EF Core | [KnowledgeQuiz.Api](https://github.com/abelpinheiro/KnowledgeQuiz.Api) | .NET 9, EF Core 9 + Npgsql | `984d6576`, `e99c42c4` (#18) | 2 | **Fail** |

- All 8 categories pass. KnowledgeQuiz.Api, a second app in the .NET category, still fails.
- Both .NET apps reached `still_fails` on the parent. With 0.2.0, neither passed the full cycle. "Answers" counts the hand-written `--answer` replies that the replays needed.

Notes per app:

- **Kutt (Redis):** on the parent, 2 answers replaced Redis `SET` calls whose bytes changed because redaction masked the cached user row.
- **Kutt (concurrency):** the same capture with 1,500 background requests, 12 in flight. With `instrumentPg` and `instrumentRedis`, it kept the capture with `dropped_ambiguous` 0.
- **Kutt (concurrency):** without the auto-taggers, the same load lost the failing capture (`dropped_ambiguous` 1, with 1,374 ambiguous Postgres calls and 767 ambiguous Redis calls).
- **CampusFlow:** records through the proxy with stock mysql2 3.24.6 and MySQL 8.4 (`fail_open` 0, 43 MySQL calls), with no client workaround.
- **express-mongodb-starter:** passes with mongoose `autoIndex` off.
- **MuSync:** passes with a local stub for the Spotify API.
- **MarketScraper:** replay gave `diverged`, then `fixed`, then the check took `keep --update`.
- **KnowledgeQuiz.Api:** the diverged startup migration prints its call key (`pg:alter:...`) and the `--answer` command. With answers for the migration, the request reaches the `INSERT INTO users`.
- **KnowledgeQuiz.Api:** that key changes on every replay, because its parameters hold the `DateTime.UtcNow` of the app and a random bcrypt salt. The .NET SDK records neither.

Ferreteria-Razor:

- With default redaction, the parent replay gives no verdict (exit 2), because the app answers 302 to the login page.
- With `[redact] inbound = false`, the full cycle passes. The parent gives `still_fails` (exit 1), the fix gives `fixed` (exit 0) with 7 answers, `check` gives `PASS`, and the reverted fix gives `REGRESSION` (exit 1).
- The answers cover the sales check of the fix, `BEGIN`, `SAVEPOINT`, `RELEASE`, `COMMIT`, the inventory `SELECT`, and the `DELETE` batch. The inventory answer returns the real row, with its `timestamptz` column.
- EF then deletes the inventory row and the product in one batch. Its call key differs from the recorded failing `DELETE`, so the recorded failure still replays on the reverted code.

Dropped candidates:

- Two SQL Server .NET candidates: the tested `reproit` 0.2.0 has no SQL Server support.
- A first Kutt fix (`0ca47b77`): it left the endpoint failing on a real database. Replay correctly gave `still_fails` for it.

### Defects found and fixed

These defects are fixed after 0.2.0, each with a regression test:

- Postgres answers with `timestamptz` and `numeric` columns.
- Statements that the SQLAlchemy asyncpg dialect reused with the op tag of an earlier request. With the fix, concurrent requests give 0 unattributed calls.
- A fresh SQLAlchemy replay process used up the recorded `BEGIN` and `ROLLBACK` when it connected.
- The mysql2 `CLIENT_QUERY_ATTRIBUTES` handshake (`ER_MALFORMED_PACKET` on MySQL 8.4).
- A false `fixed` when replay never reached the recorded calls. The correct result is no verdict (exit 2).
- An answered `BEGIN` that did not open a transaction (Postgres and MySQL).
- An `error` with no call key when a divergence made the app exit. The correct result is `diverged` with the key.
- Replay set backend URLs that the recorded app did not have.
- `keep --update` stored an unused answer without a warning.

## SQL Server

Test conditions: a Linux x86_64 host with `mcr.microsoft.com/mssql/server:2022-latest`, .NET 8.0, `Microsoft.Data.SqlClient` 5.2.3, and EF Core SqlServer 8.0.34. Every replay ran with the container stopped (`upstream_sockets` 0).

| App | Path | Result |
|---|---|---|
| [examples/mssql-dotnet](../examples/mssql-dotnet) | `SqlClient` and EF Core reads | Pass |
| [farmcentral](https://github.com/alpegulayni/farmcentral) | EF Core 8 + SqlClient, PR 38 (`9100c002`, fix `69b4de29`) | Pass |

### examples/mssql-dotnet

- `Reproit.TagSql` and `ReproitCommandInterceptor` tag the reads.
- Record: 8 SQL calls over 2 upstream connections, 2 captures, `fail_open` 0.
- Replay: both `still_fails` (status 200 with the failed assert), then `fixed` with a fix (status 422), `keep`, `check` `PASS`, and `REGRESSION` after the revert.
- Answers: with the EF read changed to a new query, replay gave `diverged` and a key.

| Answer | Replay result |
|---|---|
| `int` and `nvarchar` table | `fixed` (status 200) |
| Empty table | 404 |
| `{"error": {...}}` | A `SqlException` with the given message |
| `{"error": "timeout"}` | Closed connection |

Both `SqlClient` and EF Core read these answers. `SqlClient` needs two things that the answers copy from the recorded reply: a `DONEPROC` end for an RPC, and the key table count in `COLMETADATA` that follows an acknowledged column-encryption feature.

### farmcentral

- Record: `GET /feed/stock` and `GET /feed/purchases` both returned 500 (`SqlException`), 2 captures.
- Parent: both `still_fails` with status 500.
- The fix changes the SQL of both requests, so replay needs an answer for each new query. `GET /feed/stock` runs 3 new queries and `GET /feed/purchases` runs 2.
- Fix: five answers in all drove both to `fixed` with status 200. `keep` stored both captures with their answers.
- `check` gave `PASS` for both on the fix and `REGRESSION` for both on the parent (status 500).
- For stock, the parent error was "Cannot perform an aggregate function on an expression containing an aggregate or a subquery".

Answer types:

- The answers use `uniqueidentifier`, `nvarchar`, `bit`, `decimal(18,2)`, `decimal(18,3)`, and `date`.
- The purchases query reads four `DateOnly` columns. EF Core maps them to the SQL Server `date` type, and SqlClient reads them only from a `date` column.
- Typed as `datetime2` they fail with an `InvalidCastException` from `SqlBuffer.get_DateOnly`. Typed as `date` (for example `"2024-05-01"`) they work.
- EF Core also adds a `bit` column for `ProductionStage.HasValue`, so the answer needs it.

Setup changes that are not part of the bug: an `MSSQL_URL` variable for the connection string, the SDK middleware, and `--urls http://127.0.0.1:$PORT` in `[app] command`.

Dropped candidate: Urbaniq returned 500 on real SQL Server also after its upstream fix, so it has no `fixed` result and was not used.

## Limits found

- **Answer keys:** an answer replaces every call with its key, recorded ones included. An answer with the key of the recorded failing call hides that failure from `check`.
- **App-generated values:** the app can put a clock read or a random value in a call, not through the SDK. Then the call key changes on every replay.
- **Background calls:** calls that the app sends at startup or from timers (Bull, cron, mongoose index builds) can land inside the replayed request.
  - Replay can then give `diverged` on some runs only.
  - A clock value in a startup call changes its call key on every run.
  - Turn these calls off in replay mode (`REPROIT_MODE=replay`).
