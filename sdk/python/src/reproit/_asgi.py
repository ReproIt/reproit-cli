"""Pure ASGI middleware: one op per HTTP request. Works with Starlette, FastAPI, and others."""

from __future__ import annotations

import asyncio
import base64
import os
import sys
from collections import deque
from collections.abc import Awaitable, Callable, MutableMapping
from typing import Any

from . import _op, _warm
from ._aconn import AsyncConn
from ._answer import Answer
from ._client import Client
from ._error import error_identity, is_app_file, watch_frameworks
from ._hooks import HEADER
from ._op import MAX_BODY_BYTES, TOO_LARGE, UNREADABLE

Scope = MutableMapping[str, Any]
Message = MutableMapping[str, Any]
Receive = Callable[[], Awaitable[Message]]
Send = Callable[[Message], Awaitable[None]]

# The messages that carry the body. The last two are extensions for files, whose bytes stay unseen.
_BODY = "http.response.body"
_FILES = ("http.response.pathsend", "http.response.zerocopysend")
NO_REPLAY_DATA = 'replay has no recorded data for this request. Run it with "reproit <id>".'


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
        if outer is None and file and is_app_file(os.path.realpath(file)):
            outer = str(getattr(code, "__name__", code))
    return None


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
    watch_frameworks()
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


class _Client:
    """The client of one request, which can go away before it has the whole response."""

    def __init__(self, receive: Receive, buffered: deque[Message], read: bool) -> None:
        self._receive, self._buffered = receive, buffered
        self._read = read  # The body was read whole, so only a disconnect can still come.
        self.gone = False

    async def receive(self) -> Message:
        if self._buffered:
            return self._buffered.popleft()
        if self.gone:
            return {"type": "http.disconnect"}
        msg = await self._receive()
        self.gone = msg["type"] == "http.disconnect"
        return msg

    async def left(self) -> bool:
        """Asks the server also when the app never did. It never waits: a server that knows of a
        disconnect answers at once. A task of its own keeps a cancel away from the app."""
        if not self.gone and self._read:
            asking = asyncio.ensure_future(self._receive())
            try:
                await asyncio.sleep(0)
            finally:
                if not asking.cancel() and not asking.cancelled() and not asking.exception():
                    self.gone = asking.result()["type"] == "http.disconnect"
        return self.gone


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
        caller = _Client(receive, buffered, read=skip is None)
        if skip is None and _warm.wanted(request) and _warm.can_fork_loop():
            return await self._fork(scope, request, caller, send)
        await self._serve(client, scope, request, skip, caller, send)

    async def _fork(
        self, scope: Scope, request: dict[str, Any], caller: _Client, send: Send
    ) -> None:
        from . import get_client

        async def whole() -> list[Message]:
            messages: list[Message] = []

            async def collect(message: Message) -> None:
                messages.append(dict(message))

            if (client := get_client()) is not None:  # The child has a client of its own.
                await self._serve(client, scope, request, None, caller, collect)
            return messages

        server = scope.get("server")
        for message in await _warm.run_async(whole, server[1] if server else None):
            await send(message)

    async def _serve(
        self,
        client: Client,
        scope: Scope,
        request: dict[str, Any],
        skip: str | None,
        caller: _Client,
        send: Send,
    ) -> None:
        op, refuse, conn = await _start(client, request, skip)
        if op is not None and conn is not None:
            return await self._run(conn, op, scope, caller, send)
        if refuse:
            await send({"type": "http.response.start", "status": refuse, "headers": []})
            body = f"reproit: {NO_REPLAY_DATA}".encode()
            return await send({"type": "http.response.body", "body": body})
        return await self.app(scope, caller.receive, send)

    async def _run(
        self, conn: AsyncConn, op: _op.Op, scope: Scope, caller: _Client, send: Send
    ) -> None:
        answer = Answer(conn.notify, op, scope["method"] == "HEAD")
        kept = op.resp is not None  # Only then can a success matter to the engine.
        lost = False  # The server refused a message, because the client went away.

        async def wrapped_send(msg: Message) -> None:
            nonlocal lost
            if msg["type"] == "http.response.start":
                answer.status = msg.get("status")
                if op.resp is not None:
                    try:
                        answer.start(answer.status, _header_pairs(msg.get("headers", [])))
                    except Exception:  # Headers that are no bytes are for the server to refuse.
                        op.resp = None
            elif msg["type"] == _BODY:
                answer.add(msg.get("body", b""))
            elif msg["type"] in _FILES:
                op.resp = None
            is_body = msg["type"] == _BODY or msg["type"] in _FILES
            if is_body and not answer.ended and (answer.whole or not msg.get("more_body")):
                # Before the last byte, so the engine knows the outcome when the client does.
                gone = await caller.left() if kept else caller.gone
                answer.abort() if gone else answer.end()
                await conn.flushed()
            try:
                await send(msg)
            except OSError:
                lost = True
                raise

        token = _op.context.set(op)
        try:
            await self.app(scope, caller.receive, wrapped_send)
            # An app that stops in the middle of a response saw its client leave, as a rule.
            if not answer.ended:
                answer.abort() if await caller.left() or answer.status else answer.end()
        except asyncio.CancelledError:
            # Some servers cancel for a lost client. A timeout around this middleware is a failure.
            if not answer.ended:
                answer.abort() if await caller.left() else answer.end()
            raise
        except (Exception, SystemExit, KeyboardInterrupt) as exc:
            answer.abort() if lost else answer.end(error_identity(exc))
            await conn.flushed()
            raise
        finally:
            _op.context.reset(token)
            answer.abort()  # Does nothing after an end.
