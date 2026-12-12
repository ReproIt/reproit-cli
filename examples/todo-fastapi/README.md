# todo-fastapi

A todo API in FastAPI that uses the Repro It Python SDK. The state is in
memory, so the example needs no service. It has one planted bug, `# BUG A`
in `main.py`: `GET /todos/{todo_id}` for a todo that does not exist gives
500, not 404.

A database driver comes in phase 2 of the Python SDK (asyncpg, psycopg with
SQLAlchemy, redis-py, httpx, and PyMongo). Until then, this app uses only
HTTP and memory.

## Run the flow

Build the CLI once from the repository root: `cargo build -p reproit-cli`.
Then, in this folder:

```sh
uv sync
uv run ../../target/debug/reproit init --yes
export REPROIT_REDACT_KEY_FILE=<the path that init gives>
REPROIT_MODE=record uv run python -m reproit.serve main:app --port 8000
```

In a second shell:

```sh
curl -s -X POST localhost:8000/todos -H 'content-type: application/json' \
  -d '{"title": "buy milk", "owner": "ada@example.com"}'
curl -s localhost:8000/todos/no-such-id     # 500: the planted bug
```

Stop the app. Then replay the failure with no network:

```sh
uv run ../../target/debug/reproit bugs
uv run ../../target/debug/reproit <id>          # still_fails
```

Fix the bug: return 404 when the todo is not there.

```python
    if todo is None:
        raise HTTPException(404, "not_found")
```

Then `uv run ../../target/debug/reproit <id>` gives `fixed`, and
`reproit keep <id>` keeps the check in `reproit/kept/`.

Run the CLI through `uv run`, so the replayed app finds the SDK in the
virtual environment of the app.

## Test routes

`GET /separator/{system}` has the OS bug of the cross-OS matrix
(`examples/matrix.mjs`). The routes in `crash.py` end the process, for
`examples/crash.sh todo-fastapi`. They exist only when
`EXAMPLE_CRASH_ROUTES` is set. `/crash/exception` raises in a worker thread,
and a thread hook then ends the process, as in a service that fails fast.
