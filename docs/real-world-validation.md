# Real-world validation

Repro It was tested on real bugs that two open-source apps fixed upstream. For each bug: record the failing request on the parent of the fix commit, stop every service, replay offline, apply only the upstream fix, and replay again.

| App | Stack | Upstream fix | Bug |
|---|---|---|---|
| [PawSome-Backend](https://github.com/DebuggingDork/PawSome-Backend) | FastAPI, SQLAlchemy + asyncpg, Postgres, Redis | `007f7e23` (PR #1) | `POST /pets` returns 500: Pydantic `ValidationError`, the response needs `owner` but the model calls it `user` |
| [Kutt](https://github.com/thedevs-network/kutt) | Node.js, Express, knex + `pg`, Postgres | `4a34cfe9` (PR #798) | `POST /api/v2/auth/reset-password` with an unknown email returns 500: `TypeError` |

## Results

Both apps gave the same results, with every database and cache stopped:

| Step | Result |
|---|---|
| `reproit proxy` on the parent commit | 1 capture |
| `reproit <id>` offline | `still_fails`, `upstream_sockets` 0, exit 1 |
| Apply the upstream fix, `reproit <id>` | `fixed`, `upstream_sockets` 0, exit 0 |
| `reproit keep <id>`, `reproit check` | `PASS`, exit 0 |
| Revert the fix, `reproit check` | `REGRESSION`, exit 1 |

For PawSome-Backend, the decrypted capture held no token, password, or JWT secret. The `verify_auth` hook recorded only the token's claims.

Redis, MySQL, MongoDB, and fixes that add new queries (`--answer`) are covered by `./scripts/ci.sh` ([development.md](development.md#checks)).
