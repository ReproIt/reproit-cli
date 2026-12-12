"""Inbound HTTP: the ASGI middleware that turns each request into an `http`
operation. It serves any ASGI app, and Starlette and FastAPI give it the
route template.

    app.add_middleware(reproit.asgi.Middleware)   # Starlette, FastAPI
    app = reproit.asgi.Middleware(app)            # any ASGI app

`python -m reproit.serve` adds it around the app when the app has none.

In record mode it records the request, the outcome, and the failure. In
replay mode the replay runner opens the operation, and the middleware only
reports the outcome, so both modes see the response at the same place. It
also ends the startup operation: at the end of the lifespan startup, or at
the first request of a server that runs no lifespan.
"""

from __future__ import annotations

import asyncio
import json

from . import _mode

BODY_BYTES = 256 * 1024
REQUEST_ID = "x-request-id"
CANCELLED_STATUS = 499


def _headers(scope_headers) -> list[tuple[str, str]]:
    return [(k.decode("latin-1").lower(), v.decode("latin-1")) for k, v in scope_headers]


def _header(headers: list[tuple[str, str]], name: str) -> str | None:
    return next((value for key, value in headers if key == name), None)


def path_of(scope) -> str:
    raw = scope.get("raw_path") or scope.get("path", "/").encode("utf-8")
    path = raw.decode("latin-1") if isinstance(raw, bytes) else str(raw)
    query = scope.get("query_string", b"").decode("latin-1")
    return f"{path}?{query}" if query else path


def route_name(app, scope) -> str:
    """`METHOD template` when a route of the Starlette router takes the
    request, else `METHOD path`, decided before the app runs."""
    method = scope.get("method", "GET")
    router = getattr(app, "router", None) or getattr(scope.get("app"), "router", None)
    partial = None
    for route in getattr(router, "routes", ()):
        try:
            match, _ = route.matches(scope)
        except Exception:  # noqa: BLE001, S112 - a route that cannot match this scope
            continue
        # Starlette `Match`: 2 is FULL, 1 is PARTIAL (the method differs).
        level = getattr(match, "value", match)
        if level == 2:
            return f"{method} {route.path}"
        if level == 1 and partial is None:
            partial = route.path
    return f"{method} {partial or scope.get('path', '/')}"


def _route_name(app, scope) -> str:
    """`route_name`, or the raw path when the router is not one it knows."""
    named = _mode.guarded(lambda: route_name(app, scope))
    return named or f"{scope.get('method', 'GET')} {scope.get('path', '/')}"


class _Response:
    """What the app sent: the status, the headers, and the body."""

    def __init__(self) -> None:
        self.status: int | None = None
        self.headers: list[tuple[str, str]] = []
        self.body = bytearray()
        self.stream = False

    def see(self, message) -> None:
        if message["type"] == "http.response.start":
            self.status = message["status"]
            self.headers = _headers(message.get("headers", []))
            media = (_header(self.headers, "content-type") or "").split(";")[0].strip().lower()
            # An event stream can stay open forever: the engine marks it unsupported.
            self.stream = media == "text/event-stream"
        elif message["type"] == "http.response.body" and not self.stream:
            self.body += message.get("body", b"")

    def outcome(self, operation: _mode.Operation, raised: BaseException | None) -> tuple:
        status = self.status if self.status is not None else 500
        if raised is not None:
            _mode.note_error(operation, raised)
            if self.status is None:
                status = 500
        error = _mode.failure_for(operation, status)
        content_type = _header(self.headers, "content-type")
        return status, self.headers, bytes(self.body), content_type, error


async def _server(work):
    """Server work (uvicorn's own send and receive) is not the app's."""
    token = _mode.set_quiet(True)
    try:
        return await work
    finally:
        _mode.reset_quiet(token)


async def read_body(receive) -> tuple[bytes, list]:
    """Reads the request body up to its limit. The messages read go to the
    app first. A larger body is stored as a digest by the engine."""
    body, messages = bytearray(), []
    while len(body) <= BODY_BYTES:
        message = await _server(receive())
        messages.append(message)
        if message["type"] != "http.request":
            break
        body += message.get("body", b"")
        if not message.get("more_body", False):
            break
    return bytes(body), messages


class Middleware:
    def __init__(self, app) -> None:
        self.app = app

    async def __call__(self, scope, receive, send) -> None:
        kind = scope["type"]
        if kind == "lifespan" and _mode.mode() != "off":
            return await self.app(scope, receive, self._lifespan_send(send))
        if kind != "http" or _mode.mode() == "off":
            return await self.app(scope, receive, send)
        _mode.finish_startup()
        operation = _mode.in_operation()
        if _mode.mode() == "replay":
            if operation is None or operation.outcome is not None:
                return await self.app(scope, receive, send)
            return await self._observe(operation, scope, receive, send)
        # An outer middleware already made the operation.
        if operation is not None:
            return await self.app(scope, receive, send)
        return await self._record(scope, receive, send)

    def _lifespan_send(self, send):
        async def lifespan_send(message):
            if message["type"] in ("lifespan.startup.complete", "lifespan.startup.failed"):
                if message["type"] == "lifespan.startup.failed":
                    _startup_failed(message.get("message", ""))
                _mode.finish_startup()
            if message["type"] == "lifespan.shutdown.complete" and _mode.mode() == "record":
                # Drains the uploads for at most 5 s. A shutdown is not a crash.
                _mode.guarded(_mode.engine().shutdown)
            return await send(message)

        return lifespan_send

    async def _observe(self, operation, scope, receive, send) -> None:
        """Replay: the outcome of the response, as record mode stores it."""
        response = _Response()

        async def observed(message):
            response.see(message)
            return await send(message)

        raised = None
        try:
            await self.app(scope, receive, observed)
        except BaseException as error:
            raised = error
            raise
        finally:
            operation.handled = "endpoint" in scope or "route" in scope
            operation.outcome = response.outcome(operation, raised)

    async def _record(self, scope, receive, send) -> None:
        engine = _mode.engine()
        name = _route_name(self.app, scope)
        headers = _headers(scope.get("headers", []))
        method, path = scope.get("method", "GET"), path_of(scope)
        if not _mode.guarded(lambda: engine.sample(name)):
            return await self._unsampled(name, method, path, headers, scope, receive, send)
        operation = _mode.Operation(_mode.next_http_id(), name)
        token = _mode.enter(operation)
        try:
            await self._recorded(operation, method, path, headers, scope, receive, send)
        finally:
            _mode.leave(token)

    async def _recorded(self, operation, method, path, headers, scope, receive, send) -> None:
        engine, op_id = _mode.engine(), operation.id
        empty = {
            "kind": "http",
            "input": {
                "method": method,
                "path": path,
                "headers": headers,
                "body": {"encoding": "empty"},
            },
        }
        # The begin record comes before the body, so a kill while the body
        # arrives still finds the request (decision 327).
        _mode.guarded(lambda: engine.begin(op_id, operation.name, None, json.dumps(empty)))
        if _mode.drifted():
            _mode.guarded(lambda: engine.mark_incomplete(op_id, _mode.drifted()))
        body, messages = await read_body(receive)
        content_type = _header(headers, "content-type")
        if body:
            _mode.guarded(
                lambda: engine.input_http(op_id, method, path, headers, body, content_type)
            )
        response = _Response()
        try:
            await self.app(scope, _replayed(messages, receive), _seen(response, send))
        except asyncio.CancelledError:
            error = _mode.identity(
                "cancelled",
                {"frame": ""},
                operation.name,
                "the caller dropped the request before its response",
            )
            _mode.guarded(lambda: engine.cancel(op_id, json.dumps(error)))
            raise
        except BaseException as error:
            _end(operation, response.outcome(operation, error))
            raise
        _end(operation, response.outcome(operation, None))

    async def _unsampled(self, name, method, path, headers, scope, receive, send) -> None:
        """A request that `[record] sample` left out: its hooks run as in off
        mode, and only a failure gives an incomplete capture."""
        engine = _mode.engine()
        operation = _mode.Operation(_mode.next_http_id(), name, sampled=False)
        _mode.guarded(lambda: engine.begin_unsampled(operation.id, method))
        response, raised = _Response(), None
        token = _mode.enter(operation)
        try:
            await self.app(scope, receive, _seen(response, send))
        except BaseException as error:
            raised = error
            raise
        finally:
            _mode.leave(token)
            status, _, _, _, error = response.outcome(operation, raised)
            request_id = _header(headers, REQUEST_ID)
            _mode.guarded(
                lambda: engine.end_unsampled(
                    operation.id, name, status, _mode.as_json(error), method, path, request_id
                )
            )


def _end(operation: _mode.Operation, outcome: tuple) -> None:
    status, headers, body, content_type, error = outcome
    _mode.guarded(
        lambda: _mode.engine().end(
            operation.id, status, headers, body, content_type, _mode.as_json(error)
        )
    )


def _replayed(messages: list, receive):
    """Gives the app the messages that the middleware read, then the rest."""
    pending = list(messages)

    async def replayed():
        if pending:
            return pending.pop(0)
        return await _server(receive())

    return replayed


def _seen(response: _Response, send):
    async def seen(message):
        response.see(message)
        return await _server(send(message))

    return seen


def _startup_failed(message: str) -> None:
    startup = _mode.current()
    if startup is not None and startup.failure is None:
        startup.failure = _mode.identity("startup_failed", {"frame": ""}, "startup", message)
