"""WSGI middleware: one op per HTTP request. Works with Django, Flask, and others, under a
threaded server such as gunicorn `--threads`."""

from __future__ import annotations

import base64
import io
import os
from collections.abc import Callable, Iterable, Iterator
from typing import Any
from urllib.parse import quote

from . import _op
from ._asgi import (
    NO_REPLAY_DATA,
    RECORD_START_TIMEOUT_S,
    REPLAY_START_TIMEOUT_S,
    error_identity,
    start_request,
    started_op,
)
from ._client import Client
from ._op import MAX_BODY_BYTES

Environ = dict[str, Any]
StartResponse = Callable[..., Any]
_PATH_SAFE = "/%:@!$&'()*+,;=-._~"


def _read_request(environ: Environ) -> dict[str, Any] | None:
    """Buffer the body for the app and describe the request. None means run unrecorded."""
    try:
        length = int(environ.get("CONTENT_LENGTH") or 0)
    except ValueError:
        return None
    if length < 0 or length > MAX_BODY_BYTES:
        return None
    body = environ["wsgi.input"].read(length) if length else b""
    environ["wsgi.input"] = io.BytesIO(body)
    path = quote(environ.get("SCRIPT_NAME", "") + environ.get("PATH_INFO", ""), safe=_PATH_SAFE)
    target = path + (f"?{environ['QUERY_STRING']}" if environ.get("QUERY_STRING") else "")
    try:
        text = {"text": body.decode("utf-8")}
    except UnicodeDecodeError:
        text = {"b64": base64.b64encode(body).decode("ascii")}
    headers = [
        [(k[5:] if k.startswith("HTTP_") else k).lower().replace("_", "-"), str(v)]
        for k, v in environ.items()
        if (k.startswith("HTTP_") or k in ("CONTENT_TYPE", "CONTENT_LENGTH")) and v != ""
    ]
    return {"method": environ["REQUEST_METHOD"], "target": target, "headers": headers, "body": text}


def _start(client: Client, request: dict[str, Any]) -> tuple[_op.Op | None, int]:
    """The op, or None plus a status to answer with (0 means run the app without Repro It)."""
    try:
        replay = client.connect() == "replay"
    except OSError:
        replay = os.environ.get("REPROIT_MODE") == "replay"
    refuse = 500 if replay else 0
    started = start_request(request, replay)
    if started is None or not client.mode:
        return None, refuse
    op_id, trace, frame = started
    timeout = REPLAY_START_TIMEOUT_S if replay else RECORD_START_TIMEOUT_S
    try:
        reply = client.request(frame).result(timeout)
        if (op := started_op(reply, op_id, trace, replay)) is not None:
            return op, 0
    except (OSError, TimeoutError, ValueError, TypeError, AttributeError):
        pass
    return None, refuse


class _Run:
    """The state of one request: its op, its status, and the single end frame."""

    def __init__(self, client: Client, op: _op.Op) -> None:
        self.client, self.op = client, op
        self.status = 0
        self.error: dict[str, Any] | None = None
        self.ended = False
        self.left: int | None = None  # Body bytes that `Content-Length` still announces.

    def end(self) -> None:
        if not self.ended:
            self.ended = True
            self.client.notify(self.op.end_frame(self.status or 500, self.error))


class _Body:
    """The response iterable. It keeps the op current while the server pulls chunks, and it
    sends the end frame once: before the chunk that completes the response, because a signal can
    end the process as soon as the client has it. With a length that nobody knows, the end goes
    out when the chunks run out or the server closes the iterable."""

    def __init__(self, result: Iterable[bytes], run: _Run) -> None:
        self._chunks = len(result) if isinstance(result, (list, tuple)) else None
        self._iter: Iterator[bytes] = iter(result)
        self._result, self._run = result, run

    def __iter__(self) -> _Body:
        return self

    def __next__(self) -> bytes:
        token = _op.context.set(self._run.op)
        try:
            chunk = next(self._iter)
        except StopIteration:
            self._run.end()
            raise
        except Exception as exc:
            self._run.error = error_identity(exc)
            self._run.end()
            raise
        finally:
            _op.context.reset(token)
        self._run.op.add_resp(chunk)
        if self._completes(chunk):
            self._run.end()
        return chunk

    def _completes(self, chunk: bytes) -> bool:
        if self._chunks is not None:
            self._chunks -= 1
        if self._run.left is not None:
            self._run.left -= len(chunk)
        return self._chunks == 0 or (self._run.left is not None and self._run.left <= 0)

    def close(self) -> None:
        # Django can send SQL here. Without a tag it would reach the other operations in flight.
        token = _op.context.set(self._run.op)
        try:
            if (close := getattr(self._result, "close", None)) is not None:
                close()
        finally:
            _op.context.reset(token)
            self._run.end()


class ReproItWsgiMiddleware:
    def __init__(self, app: Callable[[Environ, StartResponse], Iterable[bytes]]) -> None:
        self.app = app

    def __call__(self, environ: Environ, start_response: StartResponse) -> Iterable[bytes]:
        from . import get_client

        client = get_client()
        request = _read_request(environ) if client is not None else None
        op, refuse = _start(client, request) if client is not None and request else (None, 0)
        if op is None or client is None:
            if refuse:
                start_response("500 Internal Server Error", [("Content-Type", "text/plain")])
                return [f"reproit: {NO_REPLAY_DATA}".encode()]
            return self.app(environ, start_response)
        run = _Run(client, op)

        def wrapped_start(status: str, headers: list[tuple[str, str]], *rest: Any) -> Any:
            run.status = int(status.split(" ", 1)[0])
            length = next((v for k, v in headers if k.lower() == "content-length"), "")
            if length.isdecimal():
                run.left = 0 if environ["REQUEST_METHOD"] == "HEAD" else int(length)
            if op.resp is not None:
                op.resp_headers = [[k.lower(), v] for k, v in headers]
            return start_response(status, headers, *rest)

        token = _op.context.set(op)
        try:
            result = self.app(environ, wrapped_start)
        except Exception as exc:
            run.error = error_identity(exc)
            run.end()
            raise
        finally:
            _op.context.reset(token)
        return _Body(result, run)
