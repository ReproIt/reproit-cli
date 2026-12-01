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
| Postgres | Users, todos, attachments |
| Redis | Sessions and the job queue |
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

## Job worker

Loop: Redis `BRPOP jobs 1`. For `todo_created`, read the user's email and the
todo title from Postgres and send one mail with Mailpit
`POST <MAIL_URL>/api/v1/send`:

```json
{"From":{"Email":"todo@example.test"},"To":[{"Email":"<email>"}],"Subject":"New todo","Text":"<title>"}
```

A non-2xx mail response is a job failure.

## Planted bugs

Each bug has one fix. The acceptance script applies each fix as a source
edit, so the fix lines are marked with a `BUG A`, `BUG B`, or `BUG C`
comment. Bug D has a `BUG D` comment and no fix in a script. No fix adds a dependency call, so replay can prove each fix: a fix
that makes a new call can only be reported as `diverged`.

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
  `reproit diff` names the `discount` field.
