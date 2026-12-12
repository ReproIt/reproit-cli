"""Serving: `python -m reproit.serve MODULE:APP [uvicorn options]`.

It starts the SDK before the app loads, then loads the ASGI app and adds
the middleware when the app has none. In record and off mode uvicorn serves
it with the given options. In replay mode nothing listens: the CLI sends
each recorded operation over the control channel, and the runner gives it
to the app in this process, on the replay event loop.

`[app] start` of `reproit.toml` is this command, so `reproit <id>`, `keep`,
and `check` start a Python app with no other setup.
"""

from __future__ import annotations

import asyncio
import contextvars
import importlib
import json
import os
import sys
import traceback
from urllib.parse import unquote

from . import (
    _mode,
    _order,
    _seeded,
    asgi,
    register,  # noqa: F401 - first: the hooks install before the app loads
)

USAGE = "usage: python -m reproit.serve MODULE:APP [uvicorn options]"


def load(target: str):
    """The ASGI app at `MODULE:APP`, with the middleware around it when it
    has none. The module attribute is replaced, so uvicorn loads the same."""
    module_name, _, attribute = target.partition(":")
    if not module_name or not attribute:
        raise SystemExit(USAGE)
    sys.path.insert(0, os.getcwd())
    module = importlib.import_module(module_name)
    app = getattr(module, attribute)
    added = getattr(app, "user_middleware", ())
    if not isinstance(app, asgi.Middleware) and not any(
        getattr(entry, "cls", None) is asgi.Middleware for entry in added
    ):
        app = asgi.Middleware(app)
        setattr(module, attribute, app)
    return app


def main(argv: list[str]) -> None:
    if not argv or argv[0].startswith("-"):
        raise SystemExit(USAGE)
    app = load(argv[0])
    if _mode.mode() == "replay":
        replay(app)
        return
    import uvicorn.main

    try:
        uvicorn.main.main(args=argv, prog_name="python -m reproit.serve", standalone_mode=False)
    finally:
        if _mode.mode() == "record":
            _mode.guarded(_mode.engine().shutdown)


# Replay ----------------------------------------------------------------------


def replay(app) -> None:
    """Runs the replay loop. A fault in it ends the process: replay fails closed."""
    loop = _order.new_loop()
    asyncio.set_event_loop(loop)
    try:
        loop.run_until_complete(_replay(app))
    except BaseException:  # noqa: BLE001 - any fault ends replay
        traceback.print_exc()
        print("reproit: replay failed", file=sys.stderr)
        os._exit(70)
    _mode.engine().close_control()
    sys.stdout.flush()
    sys.stderr.flush()
    # Tasks of the app may still wait. The CLI has every outcome.
    os._exit(0)


async def _replay(app) -> None:
    lifespan = _Lifespan(app)
    await lifespan.startup()
    _mode.finish_startup()
    engine = _mode.engine()
    engine.connect_control(_mode.SDK_VERSION)
    loop = asyncio.get_running_loop()
    running: set[asyncio.Task] = set()
    while True:
        text = await _seeded.waited("reproit-next-operation", engine.next_operation)
        if text is None:
            break
        operation = json.loads(text)
        context = contextvars.copy_context()
        task = context.run(loop.create_task, _run(app, operation, lifespan.state))
        running.add(task)
        task.add_done_callback(_finished(running))


def _finished(running: set):
    def finished(task: asyncio.Task) -> None:
        running.discard(task)
        if not task.cancelled() and task.exception() is not None:
            traceback.print_exception(task.exception())
            print("reproit: replay failed", file=sys.stderr)
            os._exit(70)

    return finished


async def _run(app, run: dict, state: dict) -> None:
    """Runs one operation and sends its outcome. The CLI starts the next one
    without waiting, so overlapping operations run at the same time
    (decision 94)."""
    operation = _mode.Operation(run["id"], run["name"], parent=run.get("parent"))
    _mode.enter(operation)
    kind = run["input"]["kind"]
    if kind == "http":
        status, headers, body, content_type, error = await _http(
            app, operation, {**run["input"]["input"], "body_bytes": run.get("body_bytes")}, state
        )
    else:
        error = _mode.identity("unsupported_operation", {"frame": ""}, operation.name, "")
        status, headers, body, content_type = 500, [], b"", None
    _mode.engine().send_outcome(
        operation.id, status, headers, body, content_type, _mode.as_json(error), operation.handled
    )


def _scope(request: dict, state: dict) -> dict:
    target = request.get("path", "/")
    path, _, query = target.partition("?")
    return {
        "type": "http",
        "asgi": {"version": "3.0", "spec_version": "2.4"},
        "http_version": "1.1",
        "method": request.get("method", "GET"),
        "scheme": "http",
        "path": unquote(path),
        "raw_path": path.encode("latin-1", "replace"),
        "query_string": query.encode("latin-1", "replace"),
        "root_path": "",
        "headers": [
            (k.encode("latin-1"), v.encode("latin-1", "replace"))
            for k, v in request.get("headers", [])
        ],
        "client": ("127.0.0.1", 0),
        "server": ("127.0.0.1", 80),
        "state": dict(state),
    }


def _receive(request: dict):
    """The recorded body, then nothing. A body that the request declared and
    the recording does not hold never came: the process ended first, so the
    app waits for it as it did (decision 328)."""
    body = b""
    if request.get("body", {}).get("encoding", "empty") != "empty":
        body = _mode.engine().body_bytes(json.dumps(request["body"])) or b""
    body = body.ljust(request.get("body_bytes") or 0, b" ")  # decision 434
    headers = dict(request.get("headers", []))
    declared = int(headers.get("content-length", "0") or 0) > 0 or "transfer-encoding" in headers
    sent = (
        []
        if (not body and declared)
        else [{"type": "http.request", "body": body, "more_body": False}]
    )

    async def receive():
        if sent:
            return sent.pop()
        await asyncio.get_running_loop().create_future()

    return receive


async def _http(app, operation: _mode.Operation, request: dict, state: dict) -> tuple:
    """Gives the request to the app. The middleware reports the outcome. An
    app with none of it has the response as its outcome."""
    response = asgi._Response()

    async def send(message):
        response.see(message)

    raised = None
    try:
        await app(_scope(request, state), _receive(request), send)
    except Exception as error:  # noqa: BLE001 - the app's error is its outcome
        raised = error
    if operation.outcome is not None:
        return operation.outcome
    operation.handled = response.status not in (None, 404)
    return response.outcome(operation, raised)


class _Lifespan:
    """The ASGI lifespan of the app, as uvicorn runs it with `--lifespan auto`:
    an app that does not take it runs with none."""

    def __init__(self, app) -> None:
        self.app = app
        self.state: dict = {}
        self.queue: asyncio.Queue = asyncio.Queue()
        self.done = None

    async def startup(self) -> None:
        started = asyncio.get_running_loop().create_future()

        async def receive():
            return await self.queue.get()

        async def send(message):
            if message["type"].startswith("lifespan.startup") and not started.done():
                started.set_result(message)

        async def run():
            scope = {"type": "lifespan", "asgi": {"version": "3.0"}, "state": self.state}
            try:
                await self.app(scope, receive, send)
            except BaseException as error:  # noqa: BLE001 - an app with no lifespan
                if not started.done():
                    started.set_result({"type": "none", "error": error})

        self.done = asyncio.ensure_future(run())
        await self.queue.put({"type": "lifespan.startup"})
        message = await started
        if message["type"] == "lifespan.startup.failed":
            raise RuntimeError(f"the app startup failed: {message.get('message', '')}")


if __name__ == "__main__":
    main(sys.argv[1:])
