"""A todo API in FastAPI, with its state in memory. It has one planted bug,
marked `# BUG A`: a todo that does not exist gives 500, not 404.

Start it with the SDK runner:

    uv run python -m reproit.serve main:app --port 8000
"""

import uuid
from datetime import datetime, timezone

from fastapi import FastAPI, HTTPException
from pydantic import BaseModel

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
