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
