"""Pure ASGI middleware: one op per HTTP request. Works with Starlette, FastAPI, and others."""

from __future__ import annotations

import base64
import contextlib
import os
import sys
import sysconfig
import traceback
from collections import deque
from collections.abc import Awaitable, Callable, MutableMapping
from typing import Any

from . import _op
from ._aconn import AsyncConn
from ._client import Client
from ._hooks import HEADER
from ._op import MAX_BODY_BYTES, TOO_LARGE, UNREADABLE

Scope = MutableMapping[str, Any]
Message = MutableMapping[str, Any]
Receive = Callable[[], Awaitable[Message]]
Send = Callable[[Message], Awaitable[None]]

_NOT_APP = (os.path.dirname(__file__), sysconfig.get_paths()["stdlib"])
_DEP_MARKERS = ("site-packages", "dist-packages", ".venv")
NO_REPLAY_DATA = 'replay has no recorded data for this request. Run it with "reproit <id>".'


def _is_app_file(path: str) -> bool:
    """True for a real path in the folder of the app that is no dependency."""
    cwd = os.path.realpath(os.getcwd()) + os.sep
    vendored = any(marker in path for marker in _DEP_MARKERS)
    return path.startswith(cwd) and not path.startswith(_NOT_APP) and not vendored


def outer_middleware(app: Any) -> str | None:
    """The name of a middleware of the app's own code that wraps `ReproItMiddleware`. A package can
    want to be the outermost one, so only app code counts. `app` is a Starlette app or None."""
    outer = None
    for item in getattr(app, "user_middleware", ()):  # The outermost one is first.
        if item.cls is ReproItMiddleware:
            return outer
        # `@app.middleware("http")` puts the function of the app in a Starlette class.
        code = getattr(item, "kwargs", {}).get("dispatch") or item.cls
        file = getattr(sys.modules.get(getattr(code, "__module__", "")), "__file__", None)
        if outer is None and file and _is_app_file(os.path.realpath(file)):
            outer = str(getattr(code, "__name__", code))
    return None


def error_identity(exc: BaseException) -> dict[str, Any]:
    """The exception type, its message, and the innermost frame in app code. Never raises, because
    an error here would replace the one of the app."""
    frame = None
    with contextlib.suppress(Exception):  # The working directory can be gone, for example.
        cwd = os.path.realpath(os.getcwd())
        for entry in traceback.extract_tb(exc.__traceback__):
            path = os.path.realpath(entry.filename)
            if _is_app_file(path):
                frame = f"{os.path.relpath(path, cwd)}:{entry.lineno}"
    return {"kind": type(exc).__name__, "message": _op.text_of(exc), "frame": frame}


async def _read_request(
    scope: Scope, receive: Receive, buffered: deque[Message]
) -> tuple[dict[str, Any], str | None]:
    """Buffer the body for the app and describe the request. The second item says why the request
    cannot be recorded. Its body is then empty."""
    body = b""
    more = True
    skip = None
    while more and len(body) <= MAX_BODY_BYTES:
        buffered.append(msg := await receive())
        if msg["type"] != "http.request":
            skip = UNREADABLE
            break
        body += msg.get("body", b"")
        more = msg.get("more_body", False)
    if skip is None and len(body) > MAX_BODY_BYTES:
        skip = TOO_LARGE
    if skip:
        body = b""
    target = (scope.get("raw_path") or scope["path"].encode()).decode("latin-1")
    if scope.get("query_string"):
        target += "?" + scope["query_string"].decode("latin-1")
    try:
        text = {"text": body.decode("utf-8")}
    except UnicodeDecodeError:
        text = {"b64": base64.b64encode(body).decode("ascii")}
    headers = [[k.decode("latin-1"), v.decode("latin-1")] for k, v in scope["headers"]]
    request = {"method": scope["method"], "target": target, "headers": headers, "body": text}
    return request, skip


def start_request(
    request: dict[str, Any], replay: bool, skip: str | None
) -> tuple[str, str, dict[str, Any]] | None:
    """The op ID, trace ID, and start or skip frame of a request. None when replay finds no valid
    op ID. Shared by the ASGI and WSGI middleware."""
    headers = {k.lower(): v for k, v in request["headers"]}
    op_id = _op.valid_id(headers.get(HEADER) if replay else os.urandom(8).hex())
    if op_id is None:
        return None
    trace = _op.valid_id(headers.get(_op.TRACE_HEADER)) or os.urandom(16).hex()
    parent = _op.valid_id(headers.get(_op.PARENT_HEADER))
    if skip:
        return op_id, trace, _op.skip_frame(op_id, request["target"], skip)
    return op_id, trace, _op.start_frame(op_id, request, trace, parent)


def started_op(reply: Any, op_id: str, trace: str, replay: bool) -> _op.Op | None:
    """The op that a reply to `start` or `skip` begins. None when it does not fit the mode."""
    if replay and reply.get("t") == "ticks":
        op = _op.Op(op_id, reply["ticks"], trace)
        op.resp = bytearray()  # Replay always captures.
        return op
    if not replay and reply.get("t") == "ok":
        op = _op.Op(op_id, None, trace)
        op.resp = bytearray() if reply.get("capture_response") is True else None
        return op
    return None


async def _start(
    client: Client, request: dict[str, Any], skip: str | None
) -> tuple[_op.Op | None, int, AsyncConn | None]:
    """The op and the connection it runs on, or None plus a status to answer with (0 means run
    the app without Repro It)."""
    conn: AsyncConn | None = None
    try:
        conn = await client.aconn()
        replay = conn.mode == "replay"
    except OSError:
        replay = os.environ.get("REPROIT_MODE") == "replay"
    if replay and skip:
        return None, 0, None  # Not the recorded request, which was read whole.
    refuse = 500 if replay else 0
    started = start_request(request, replay, skip)
    if started is None or conn is None:
        return None, refuse, None
    op_id, trace, frame = started
    try:
        reply = await client.astart(conn, frame, replay)
        if (op := started_op(reply, op_id, trace, replay)) is not None:
            return op, 0, conn
    except (OSError, TimeoutError, ValueError, TypeError, AttributeError):
        pass
    return None, refuse, None


def _header_pairs(headers: Any) -> list[list[str]]:
    if not isinstance(headers, (list, tuple)):
        raise TypeError("reading an iterator would take the headers from the server")
    return [[k.decode("latin-1").lower(), v.decode("latin-1")] for k, v in headers]


class ReproItMiddleware:
    def __init__(self, app: Callable[[Scope, Receive, Send], Awaitable[None]]) -> None:
        self.app = app
        self._order_checked = False

    def _check_order(self, app: Any) -> None:
        self._order_checked = True
        if name := outer_middleware(app):
            print(
                f"reproit: WARNING: {name} wraps ReproItMiddleware, so its errors and calls are"
                " not recorded. Call app.add_middleware(reproit.ReproItMiddleware) last.",
                file=sys.stderr,
            )

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        from . import get_client

        client = get_client()
        if client is not None and not self._order_checked:
            self._check_order(scope.get("app"))  # At startup: the first scope is `lifespan`.
        if scope["type"] != "http" or client is None:
            return await self.app(scope, receive, send)
        buffered: deque[Message] = deque()
        request, skip = await _read_request(scope, receive, buffered)

        async def replay_receive() -> Message:
            return buffered.popleft() if buffered else await receive()

        op, refuse, conn = await _start(client, request, skip)
        if op is not None and conn is not None:
            return await self._run(conn, op, scope, replay_receive, send)
        if refuse:
            await send({"type": "http.response.start", "status": refuse, "headers": []})
            body = f"reproit: {NO_REPLAY_DATA}".encode()
            return await send({"type": "http.response.body", "body": body})
        return await self.app(scope, replay_receive, send)

    async def _run(
        self, conn: AsyncConn, op: _op.Op, scope: Scope, recv: Receive, send: Send
    ) -> None:
        state: dict[str, Any] = {"status": 0, "error": None, "ended": False}

        def end() -> None:
            if not state["ended"]:
                state["ended"] = True
                conn.notify(op.end_frame(state["status"] or 500, state["error"]))

        async def wrapped_send(msg: Message) -> None:
            if msg["type"] == "http.response.start":
                state["status"] = msg.get("status")
                if op.resp is not None:
                    try:
                        op.resp_headers = _header_pairs(msg.get("headers", []))
                    except Exception:  # Headers that are no bytes are for the server to refuse.
                        op.resp = None
            elif msg["type"] == "http.response.body":
                op.add_resp(msg.get("body", b""))
            if msg["type"] == "http.response.body" and not msg.get("more_body"):
                end()  # Before the last byte, so the engine knows the outcome when the client does.
                await conn.flushed()
            await send(msg)

        token = _op.context.set(op)
        try:
            await self.app(scope, recv, wrapped_send)
        except Exception as exc:
            state["error"] = error_identity(exc)
            end()
            await conn.flushed()
            raise
        finally:
            _op.context.reset(token)
            end()
