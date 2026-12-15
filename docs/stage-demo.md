# Stage demo: a real FastAPI bug, fixed and kept, offline

The demo uses the real bug in [real-world-validation.md](real-world-validation.md): `POST /pets`
in the public FastAPI app PawSome-Backend fails with a pydantic `ValidationError` (status 500),
and the upstream commit `007f7e23` ("Fix pet response owner serialization") fixes it.

## Before the talk

```sh
scripts/prepare-demo.sh
```

The script needs git, uv, cargo, curl, openssl, and Docker. It does these steps and stops at
the first surprise:

1. It builds `reproit` (release).
2. It clones the app into `/tmp/reproit-stage-demo/app`. It adds the Repro It wiring as one
   commit on the parent of the fix: `ReproItMiddleware`, and the verify-auth hook in
   `get_current_user`. It then puts the upstream fix on top as the tag `fix`. So `fix~1` is the
   buggy app, and `git diff fix~1 fix` is exactly the upstream fix.
3. It starts Postgres 17 and Redis 8 in Docker, on loopback ports that Docker picks. It makes
   the schema, and registers a user on a plain run of the app with a new random password and
   JWT secret.
4. It records `POST /pets` with the user's bearer token once, behind `reproit proxy`, with the
   default config: inbound redaction is on.
5. It stops Docker and checks that the database ports are closed.
6. It decrypts the capture and fails if the token, the password, or the JWT secret is in it.
   The stored header is `authorization: Bearer tok_<16 hex>`, and the hook recorded only the
   claims (`sub`, `exp`, `iat`, `jti`, `type`).
7. It writes `/tmp/reproit-stage-demo/env.sh` and prints the capture ID. It reads the ID from
   the second column of `reproit list`, because a row starts `[bug] <id>`.

The wiring in the app is 4 lines in `app/main.py` and this change in `app/api/deps.py`:

```python
claims = reproit.verify_auth(
    credentials.credentials,
    lambda token: verify_token_payload(token, TOKEN_TYPE_ACCESS),
)
user_id = uuid.UUID(claims["sub"])
```

## On stage

```sh
source /tmp/reproit-stage-demo/env.sh       # PATH, and URLs of the stopped servers
```

| Step | Commands | Result |
|---|---|---|
| 1 | `git checkout fix~1` then `reproit <id>` | `still_fails`, status 500, `ValidationError` at `app/api/routes/pets.py:121`, `upstream_sockets: 0`, exit 1 |
| 2 | `git checkout fix`, `git diff fix~1 fix`, then `reproit <id>` | `fixed`, status 201, `upstream_sockets: 0`, exit 0 |
| 3 | `reproit keep <id>` then `reproit check` | `kept .reproit/checks/<id>.cap`, then `PASS (1 checks)`, exit 0 |
| 4 | `git checkout fix~1` then `reproit check` | `REGRESSION [bug] <id>: status 500: ValidationError: ...`, exit 1 |

Add `--json` to `reproit <id>` to show `upstream_sockets`.

## Verified run

The table shows a run of `scripts/prepare-demo.sh` on macOS with Docker, followed by the four
steps in a new shell with only `env.sh` sourced. No demo container ran, and `DATABASE_URL`
named a closed port. The upstream diff that step 2 shows:

```diff
-        is_active=False,  # Start as inactive, will be activated after first photo
+        is_active= False,  # Start as inactive, will be activated after first photo
...
+    pet.owner = user
     pet_dict = PetResponse.model_validate(pet).model_dump()
```

To run the demo again, delete the kept check (`.reproit/checks/<id>.cap`) and run
`git checkout fix~1`, or run `scripts/prepare-demo.sh` again for a new capture.

## Limits

- The first request of the record process is the recorded one, because SQLAlchemy connects
  lazily (see the lazy setup limit in the README).
- `env.sh` and the capture belong to one prepare run. A new prepare makes a new capture ID.
