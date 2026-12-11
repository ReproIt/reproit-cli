"""A todo API in FastAPI, with its state in memory. It has one planted bug,
marked `# BUG A`: a todo that does not exist gives 500, not 404. The route
`/separator/{system}` has the OS bug of the cross-OS matrix
(examples/matrix.mjs). The routes of crash.py are for examples/crash.sh.

Start it with the SDK runner:

    uv run python -m reproit.serve main:app --port 8000
"""

import os
import sys
import uuid
from datetime import datetime, timezone

from fastapi import FastAPI, HTTPException
from pydantic import BaseModel

from crash import add_crash_routes

app = FastAPI()
TODOS: dict[str, dict] = {}


class NewTodo(BaseModel):
    title: str
    owner: str


class Change(BaseModel):
    done: bool


@app.get("/health")
async def health():
    return {"ok": True}


@app.get("/todos")
async def todos():
    return sorted(TODOS.values(), key=lambda todo: todo["created"])


@app.post("/todos", status_code=201)
async def add(todo: NewTodo):
    made = {
        "id": str(uuid.uuid4()),
        "title": todo.title.strip(),
        "owner": todo.owner,
        "done": False,
        "created": datetime.now(timezone.utc).isoformat(),
    }
    TODOS[made["id"]] = made
    return made


@app.get("/todos/{todo_id}")
async def one(todo_id: str):
    todo = TODOS.get(todo_id)
    return {"title": todo["title"], "done": todo["done"]}  # BUG A


@app.patch("/todos/{todo_id}")
async def change(todo_id: str, change: Change):
    if todo_id not in TODOS:
        raise HTTPException(404, "not_found")
    TODOS[todo_id]["done"] = change.done
    return TODOS[todo_id]


@app.get("/stats")
async def stats():
    done = sum(1 for todo in TODOS.values() if todo["done"])
    return {"total": len(TODOS), "done": done}


# The OS bug of the cross-OS matrix: the path separator of a client system.
# Only a client of the server's own system takes the native branch, which has
# the bug, so a capture fails only on the system that served it.
SEPARATORS = {"linux": "/", "macos": "/", "windows": "\\"}
NATIVE = {"linux": "linux", "darwin": "macos", "win32": "windows"}.get(sys.platform)


@app.get("/separator/{system}")
async def separator(system: str):
    if system not in SEPARATORS:
        raise HTTPException(404, "no such system")
    # OS BUG: the native separator is the first character, not the second.
    found = os.sep[1] if system == NATIVE else SEPARATORS[system]
    return {"system": system, "separator": found}


if os.environ.get("EXAMPLE_CRASH_ROUTES") is not None:
    add_crash_routes(app)
