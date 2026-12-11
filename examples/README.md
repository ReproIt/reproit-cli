# Reference scenario

`todo-axum` (Rust) and `todo-express` (TypeScript) are the same todo backend.
They are the acceptance tests of Repro It: each walks the full flow from a
request to a kept check. Both apps implement this file exactly, so one
acceptance script drives both.

## Services

Start the backing services, then load their environment:

```sh
examples/services/dev
eval "$(examples/services/dev env)"
```

| Service | Use |
|---|---|
| Postgres | Users, todos, attachments, coupons, items |
| Redis | Sessions, the job queue, and the stock summary |
| MinIO | Attachment bodies (S3 API, SigV4 header signing) |
| Mailpit | Email, through its HTTP API |

## Environment

| Variable | Use |
|---|---|
| `PORT` | HTTP port, default `8080` |
| `DATABASE_URL` | Postgres URL |
| `REDIS_URL` | Redis URL |
| `S3_ENDPOINT`, `S3_BUCKET`, `S3_REGION`, `S3_ACCESS_KEY`, `S3_SECRET_KEY` | MinIO, path-style requests |
| `MAIL_URL` | Mailpit base URL |
| `JWT_SECRET` | HS256 key |

## Startup

1. Connect to Postgres and run the migration (idempotent):

   ```sql
   CREATE TABLE IF NOT EXISTS users (
     id BIGSERIAL PRIMARY KEY,
     email TEXT NOT NULL UNIQUE,
     password_hash TEXT NOT NULL,
     created_at TIMESTAMPTZ NOT NULL
   );
   CREATE TABLE IF NOT EXISTS todos (
     id BIGSERIAL PRIMARY KEY,
     user_id BIGINT NOT NULL REFERENCES users(id),
     title TEXT NOT NULL,
     done BOOLEAN NOT NULL DEFAULT FALSE,
     archived BOOLEAN NOT NULL DEFAULT FALSE,
     created_at TIMESTAMPTZ NOT NULL
   );
   CREATE TABLE IF NOT EXISTS attachments (
     id BIGSERIAL PRIMARY KEY,
     todo_id BIGINT NOT NULL REFERENCES todos(id),
     object_key TEXT NOT NULL,
     content_type TEXT,
     size BIGINT NOT NULL
   );
   CREATE TABLE IF NOT EXISTS coupons (
     code TEXT PRIMARY KEY,
     discount INTEGER
   );
   INSERT INTO coupons (code, discount)
   VALUES ('SAVE10', 10), ('SAVE20', 20), ('LEGACY', NULL), ('SPRING', NULL)
   ON CONFLICT (code) DO NOTHING;
   CREATE TABLE IF NOT EXISTS items (
     id BIGSERIAL PRIMARY KEY,
     name TEXT NOT NULL,
     stock INTEGER NOT NULL
   );
   INSERT INTO items (id, name, stock)
   SELECT n, 'item ' || n, 1 FROM generate_series(1, 20) AS n
   ON CONFLICT (id) DO NOTHING;
   ```

2. Connect to Redis.
3. Create the S3 bucket (`PUT /<bucket>`). A 409 response means it exists.
4. Start the job worker, then serve HTTP on `PORT`.

## Routes

All bodies are JSON unless stated. Timestamps are RFC 3339 strings in UTC.
Every route except `/health`, `/register`, `/login`, and `/coupons/apply` needs
`Authorization: Bearer <token>`. Without a valid token and a live session the
response is `401 {"error":"unauthorized"}`.

| Route | Behavior |
|---|---|
| `GET /health` | `200 {"ok":true}` |
| `POST /register` `{email,password}` | `400` if email has no `@` or password is shorter than 8. Hash with argon2id. Insert the user with `created_at` = now. `409` on a duplicate email. `201 {"id","email"}` |
| `POST /login` `{email,password}` | Verify with argon2. `401` on an unknown email or a wrong password. Session ID = a new UUID v4. Redis `SET session:<sid> <user_id> EX 3600`. JWT HS256 claims `{sub: "<user_id>", sid, exp: now + 3600}`. `200 {"token"}` |
| auth check | Verify the JWT (HS256, `exp` checked). Redis `GET session:<sid>` must equal `sub` |
| `POST /logout` | Redis `DEL session:<sid>`. `204` |
| `GET /todos` | The user's todos with `archived = false`, by `id`. `200 [{"id","title","done","created_at"}]` |
| `POST /todos` `{title}` | `400` if the title is empty. Insert with `created_at` = now. Enqueue the job `{"type":"todo_created","todo_id","user_id"}` (Redis `LPUSH jobs <json>`). `201 {"id","title","done","created_at"}` |
| `PATCH /todos/:id` `{done}` | Update the user's todo. `404` if not found. `200` todo |
| `POST /todos/:id/archive` | Set `archived = true` for the user's todo, `404` if not found. Push the ID to the in-memory undo list of the user. `200 {"archived": id}` |
| `POST /todos/undo-archive` | Bug C, below. Pop the last ID from the in-memory undo list of the user, set `archived = false`. `200 {"restored": id}` |
| `GET /stats` | Bug B, below. Read the `done` and `archived` columns of all the user's todos with one query, then count in the app: `total` = not archived, `done`, `open = total - done`. `200 {"total","done","open"}` |
| `POST /todos/:id/attachments` | Raw body, up to 1 MiB. Object key `todos/<todo_id>/<uuid v4>`. S3 `PUT`. Insert the row with `content_type` from the request header, or NULL when the header is absent. `201 {"id","size"}` |
| `GET /todos/:id/attachments/:aid` | Bug A, below. Find the row, S3 `GET` the object, then set the content type. `200` with the bytes and the stored content type |
| `POST /todos/import` `{titles}` | `400` for more than 100 titles. Each title is trimmed. An empty title or one longer than 200 characters is a validation error: the route catches it, logs it at error level (`// ERROR LOG`), and skips it. Insert each valid title with `created_at` = now, with no job. `200 {"imported","skipped"}` |
| `POST /coupons/apply` `{code,amount,email}` | Bug D, below. No login. `400` for a negative or missing amount. `SELECT code, discount FROM coupons WHERE code = $1`, `404` if not found. `price = amount - amount * discount / 100` in integers. The email is the receipt address and is not used yet. `200 {"code","price"}` |
| `GET /items` | All items: `SELECT id, name, stock FROM items ORDER BY id`. No `WHERE`, so a capture holds the whole table. `200 [{"id","name","stock"}]` |
| `POST /orders` `{item_id,quantity}` | Bug E, below. `400` if `quantity` is less than 1. `SELECT id, stock FROM items WHERE id = $1`, `404` if not found, `409` if the stock is less than `quantity`. Then `UPDATE items SET stock = stock - $1 WHERE id = $2 RETURNING stock`, `409` if it returns no row. `201 {"item_id","quantity","stock"}` |
| `GET /summary` | Bug F, below. Redis `GET summary`. On a miss: `SELECT sum(stock) AS total FROM items`, then `SET summary <json> EX 60`. On a hit: the same `SELECT`, then the assertion `fail("summary is stale")` when the total differs from the cached one. `200 {"total_stock"}`, the cached value on a hit |

## Job worker

Loop: Redis `BRPOP jobs 1`. For `todo_created`, read the user's email and the
todo title from Postgres and send one mail with Mailpit
`POST <MAIL_URL>/api/v1/send`:

```json
{"From":{"Email":"todo@example.test"},"To":[{"Email":"<email>"}],"Subject":"New todo","Text":"<title>"}
```

A non-2xx mail response is a job failure.

## Planted bugs

Each bug has one fix. The acceptance scripts apply each fix as a source
edit, so the fix lines are marked with a `BUG A` to `BUG F` comment. Bug D
has a `BUG D` comment, and only the cross-OS matrix fixes it. The fixes of bugs A to C add
no dependency call, so strict replay can prove them: there, a fix that makes
a new call can only be reported as `diverged`. The fixes of bugs E and F
change the database and cache calls, so `examples/seeded.sh` proves them
with seeded replay.

- **Bug A (server error).** The download route assumes `content_type` is set.
  An attachment uploaded without a `Content-Type` header makes the route fail
  with a 500 after the S3 `GET` (Rust: `unwrap` panics, TypeScript: a thrown
  `TypeError`). Fix: use `application/octet-stream` when it is NULL.
- **Bug B (assertion).** `GET /stats` counts `done` over archived todos too,
  so `open = total - done` can be negative. The app then calls the assertion
  hook `fail("negative open count")` and still returns 200. Fix: count only
  done todos that are not archived.
- **Bug C (needs a prefix).** `POST /todos/undo-archive` returns 404 when the
  user has no undo list. When the list exists but is empty (after an archive
  and one undo), the pop fails with a 500. Fix: return 404 for an empty list
  too.
- **Bug D (a value from the database).** Old coupons (`LEGACY`, `SPRING`)
  have a NULL discount. The coupon route assumes a number, so it fails with
  a 500 (Rust: `expect` panics, TypeScript: a thrown `TypeError`). It has no
  fix in the acceptance script: `examples/finding-bugs.sh` shows that
  `reproit <id>` names the `discount` field. The cross-OS matrix fixes it in
  `todo-axum`: a NULL discount is 0.
- **Bug E (a race).** The order route reads the stock, checks it, and then
  subtracts in a second statement. The read is awaited before the update, so
  two orders at the same time for an item with stock 1 both pass the check,
  and the stock becomes -1. When the update returns a negative stock, the app
  calls the assertion `fail("stock went negative")` and still answers 201.
  Fix: make the update atomic,
  `UPDATE items SET stock = stock - $1 WHERE id = $2 AND stock >= $1 RETURNING stock`.
  It returns no row when the stock is too low, and the route answers 409.
- **Bug F (a stale cache).** A successful order does not delete the cached
  summary, so the next `GET /summary` answers an old total, and the
  assertion `fail("summary is stale")` sees it. Fix: Redis `DEL summary`
  after a successful order.

A third marked edit, `INCOMPLETE`, is not a fix. `examples/seeded.sh` uses
it to make the order route also read a coupon. No capture of the script read
the `coupons` table, so seeded replay of the race must give `incomplete`.

## Cross-OS replay matrix

A release check: a capture recorded on one system must replay with the same
verdict on Linux, macOS, and Windows. `examples/matrix.mjs` runs on all three
systems with Node.js, so Windows needs no bash.

Two apps record two bugs each by default. `MATRIX_APPS` can add
`todo-fastapi`, the Python app:

- The planted bug. `todo-axum`: bug D (`POST /coupons/apply` with
  `LEGACY`). `bench-fastify`: `GET /price/1`. The route reads the item from
  Postgres and its discount from Redis. No discount is cached, so the route
  reads a field of null and fails with a 500 (the `// BUG` line).
  `todo-fastapi`: bug A (`GET /todos/no-such-id`), with no service.
- The OS bug: `GET /separator/<system>`, where `<system>` is the recording
  system. The route gives the path separator of a client system. Only the
  server's own system takes the native branch, and that branch reads the
  second character of the one-character native separator (the `// OS BUG`
  line). So the request fails only on the system that serves it, and its
  capture fails only when replay runs on that system. No other test calls
  this route.

`matrix.mjs` fixes each planted bug as the acceptance scripts do: one edit of
the marked line, which fails when the line is gone. Bug D takes 0 for a NULL
discount, the `/price` route takes 0 for a null discount, and bug A gives 404
for a todo that is not there. No fix makes a new call, so strict replay can
prove it.

Each capture replays on each system in strict replay (`reproit <id>
--json`) and in seeded replay (`reproit check <id> --seeded --json`, because
`reproit <id>` has no `--seeded` flag). A seeded cell must say `seeded`. The
table has four rows for each app and recorded system:

| Kind | What runs | Expected |
|---|---|---|
| `bug` | the planted bug on the code with the bug | `still_fails` |
| `fix` | the planted bug on the fixed code | `fixed` |
| `kept` | `reproit check` of the kept check, on the fixed code | `fixed`, and on another system the detail names the proof |
| `os` | the OS bug on the code with the bug | `still_fails` on the recorded system, else `unsupported` that names it |

`kept` proves decision 343. The recording system keeps its planted bug on
the fixed code, and the kept check must hold the proof `reproduced` and
`fixed` with that system. Each host then removes its own proofs and markers
(`.reproit/proofs` and `.reproit/reproduced`), so on another system only the
proof in the kept check can give a real verdict. Without it the verdict is
`unsupported` (decision 339). The detail must say "the failure reproduced on
<system> and the fix passed on <system>".

`os` proves decision 339: replay on another system ends without the
recorded failure, and that never gives `fixed`. The detail must say "did not
reproduce on <system>. It was recorded on <system>".

Run it from a Mac. Each host needs Docker, Rust, and Node.js, and uv for
`todo-fastapi`. A host other than `local` runs through the `on` tool:

```sh
MATRIX_SETUP_LINUX='export PATH=<node bin folder>:$PATH' \
  examples/matrix.sh macos=local linux=<linux host> windows=<windows host>
```

The driver makes one key pair and mask key, so every host opens the
captures of the others. It copies the source and the keys to each host,
records on each host, gives each host all captures, replays and keeps on
each host, gives each host all kept checks, checks them on each host, and
prints the table. It exits with 1 when a cell fails. The results stay in the
work folder that it prints. The keys are removed at the end.

The steps also run alone, on one host:

```sh
node examples/matrix.mjs keys keys.json
node examples/matrix.mjs record todo-axum --keys keys.json --out captures
node examples/matrix.mjs replay captures --keys keys.json --kept kept > replay-linux.jsonl
node examples/matrix.mjs check kept --keys keys.json > check-linux.jsonl
node examples/matrix.mjs table replay-*.jsonl check-*.jsonl
```

`record` starts its own containers on loopback ports and removes them. It
writes the captures to `captures/<system>-<app>`. `replay` writes the kept
checks to `kept/<system>-<app>`. `replay` and `check` print one JSON line
for each cell: the recorded system, the replay system, the app, the kind,
the mode, the verdict, and the detail. They put the source, `reproit.toml`,
and `reproit/kept/` back at the end. A cell with another verdict fails,
unless `KNOWN` in `matrix.mjs` labels it with a reason.
