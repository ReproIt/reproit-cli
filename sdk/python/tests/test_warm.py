"""A process that replays many captures runs each request in a child of its own."""

from __future__ import annotations

import json
import os
import subprocess
import sys

import pytest

from fake_control import FakeControl

pytestmark = pytest.mark.skipif(not hasattr(os, "fork"), reason="this system has no fork")

HEAD = """
import anyio.to_thread, asyncio, importlib, json, os, socket, sys, threading
from concurrent.futures import ThreadPoolExecutor
import reproit
reproit.install()
parent, seen = os.getpid(), []
pool = ThreadPoolExecutor(1)
pool.submit(int).result()  # The pool has an idle thread, which a child does not have.
"""

WSGI = """
def app(environ, start_response):
    seen.append(1)
    if environ["PATH_INFO"] == "/raise":
        raise ValueError("no")
    write = start_response("201 Created", [("X-Body", environ["wsgi.input"].read().decode())])
    write(b"a")
    return [json.dumps([len(seen), os.getpid() != parent, pool.submit(int, 5).result()]).encode()]

def call(path, op="op"):
    import io
    head = []
    environ = {"REQUEST_METHOD": "POST", "PATH_INFO": path, "CONTENT_LENGTH": "2",
               "wsgi.input": io.BytesIO(b"hi")} | ({"HTTP_X_REPROIT_OP": op} if op else {})
    try:
        body = b"".join(reproit.ReproItWsgiMiddleware(app)(environ, lambda *a: head.extend(a)))
    except Exception as err:
        return type(err).__name__
    return [*head, body.decode()]
"""

ASGI = """
async def app(scope, receive, send):
    seen.append(1)
    if scope["path"] == "/raise":
        raise ValueError("no")
    loop = asyncio.get_running_loop()
    body = (await receive())["body"].decode()
    await asyncio.sleep(0.01)
    done = [await anyio.to_thread.run_sync(int), await asyncio.to_thread(int, 4)]
    done.append(await loop.run_in_executor(pool, int, 5))
    left.write(b"ping\\n")  # A connection from the start of the app.
    done.append((await right.readline()).decode())
    await send({"type": "http.response.start", "status": 201, "headers": []})
    body = json.dumps([len(seen), os.getpid() != parent, body, done]).encode()
    await send({"type": "http.response.body", "body": body})

async def call(path):
    sent = []
    async def receive():
        return {"type": "http.request", "body": b"hi"}
    async def send(message):
        sent.append(message)
    scope = {"type": "http", "method": "POST", "path": path, "server": ("127.0.0.1", 1),
             "headers": [(b"x-reproit-op", b"op")]}
    try:
        await asyncio.wait_for(reproit.ReproItMiddleware(app)(scope, receive, send), 20)
    except Exception as err:
        return type(err).__name__
    return [sent[0]["status"], sent[1]["body"].decode()]

async def main():
    global left, right
    await asyncio.to_thread(int)  # These two pools have an idle thread too.
    await anyio.to_thread.run_sync(int)
    a, b = socket.socketpair()
    (_, left), (right, _) = [await asyncio.open_connection(sock=s) for s in (a, b)]
    for path in ("/", "/raise", "/"):
        print(json.dumps(await call(path)))
    print(len(seen))

asyncio.run(main(), loop_factory=importlib.import_module(sys.argv[1]).new_event_loop)
"""


def run(ctl: FakeControl, body: str, *args: str) -> list[object]:
    env = {**os.environ, "REPROIT_CONTROL": ctl.address, "REPROIT_MODE": "replay"}
    done = subprocess.run(
        [sys.executable, "-c", HEAD + body, *args],
        env={**env, "REPROIT_WARM": "1"}, text=True, capture_output=True, timeout=60,
    )  # fmt: skip
    assert done.returncode == 0, done.stderr
    print(done.stderr)  # Shown when a test fails.
    return [json.loads(line) for line in done.stdout.splitlines()]


@pytest.fixture
def replay() -> FakeControl:
    return FakeControl("replay")


def test_wsgi_requests_do_not_see_each_other(replay: FakeControl) -> None:
    calls = "\nfor path in ('/', '/raise', '/'): print(json.dumps(call(path)))\nprint(len(seen))"
    answer = ["201 Created", [["X-Body", "hi"]], "a[1, true, 5]"]
    assert run(replay, WSGI + calls) == [answer, "ChildError", answer, 0]
    statuses = [f["outcome"]["status"] for f in replay.wait_for("end", 3)]
    assert statuses == [201, 500, 201]
    assert len(replay.wait_for("hello", 3)) == 3  # One for each child, and none of the process.


def test_a_request_without_an_op_stays_in_the_process(replay: FakeControl) -> None:
    [status] = run(replay, WSGI + "\nprint(json.dumps(call('/', None)[0]))")
    assert status == "500 Internal Server Error"  # As in each replay: nothing is recorded for it.


def test_asgi_requests_do_not_see_each_other(replay: FakeControl) -> None:
    first, failed, second, in_process = run(replay, ASGI, "asyncio")
    body = json.dumps([1, True, "hi", [0, 4, 5, "ping\n"]])
    assert (first, failed, second, in_process) == ([201, body], "ChildError", [201, body], 0)
    assert [f["outcome"]["status"] for f in replay.wait_for("end", 3)] == [201, 500, 201]


def test_a_loop_that_cannot_fork_runs_the_requests_itself(replay: FakeControl) -> None:
    pytest.importorskip("uvloop")
    first, failed, second, in_process = run(replay, ASGI, "uvloop")
    assert (failed, in_process) == ("ValueError", 3)
    assert isinstance(first, list) and json.loads(first[1])[:2] == [1, False]
    assert isinstance(second, list) and json.loads(second[1])[:2] == [3, False]
