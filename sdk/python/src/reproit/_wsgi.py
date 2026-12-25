"""WSGI middleware: one op per HTTP request. Works with Django, Flask, and others, under a
threaded server such as gunicorn `--threads`."""

from __future__ import annotations

import base64
import io
import os
from collections.abc import Buffer, Callable, Iterable, Iterator
from typing import Any
from urllib.parse import quote

from . import _op
from ._asgi import (
    NO_REPLAY_DATA,
    error_identity,
    start_request,
    started_op,
)
from ._client import Client
from ._op import MAX_BODY_BYTES, TOO_LARGE, UNREADABLE

Environ = dict[str, Any]
StartResponse = Callable[..., Any]
_PATH_SAFE = "/%:@!$&'()*+,;=-._~"
_PIECE_BYTES = 64 * 1024


class _Rest(io.RawIOBase):
    """A body too large to record: the bytes already read, then the live rest of the stream."""

    def __init__(self, head: io.BytesIO, source: Any, error: Exception | None) -> None:
        self._head, self._source, self._error = head, source, error

    def readable(self) -> bool:
        return True

    def readinto(self, buffer: Buffer) -> int:
        view = memoryview(buffer)
        if count := self._head.readinto(view):
            return count
        # A read after a failed one can report a clean end, which would hide the truncation.
        if self._error is not None:
            raise self._error
        piece = self._source.read(len(view))
        view[: len(piece)] = piece
        return len(piece)


def _read_to_end(environ: Environ) -> tuple[bytes, str | None]:
    """The body of a stream that the server ends, such as a chunked one. When it does not fit or a
    read failed, the reason comes back and the app gets all of it from `wsgi.input`."""
    source = environ["wsgi.input"]
    head = io.BytesIO()
    error: Exception | None = None
    try:
        while (room := MAX_BODY_BYTES + 1 - head.tell()) > 0:
            if not (piece := source.read(min(room, _PIECE_BYTES))):
                environ["wsgi.input"] = io.BytesIO(head.getvalue())
                return head.getvalue(), None
            head.write(piece)
    except Exception as exc:
        error = exc  # The app gets it from its own read.
    head.seek(0)
    environ["wsgi.input"] = io.BufferedReader(_Rest(head, source, error))
    return b"", TOO_LARGE if error is None else UNREADABLE


def _buffer_body(environ: Environ) -> tuple[bytes, str | None]:
    """The whole body, which the app can still read, or why it cannot be recorded."""
    declared = environ.get("CONTENT_LENGTH")
    if declared:
        try:
            length = int(declared)
        except ValueError:
            return b"", UNREADABLE
        if length < 0 or length > MAX_BODY_BYTES:
            return b"", UNREADABLE if length < 0 else TOO_LARGE
        body: bytes = environ["wsgi.input"].read(length) if length else b""
    elif environ.get("wsgi.input_terminated"):
        return _read_to_end(environ)
    elif "chunked" in environ.get("HTTP_TRANSFER_ENCODING", "").lower():
        # A raw socket does not end with the body, so a read here can block forever.
        return b"", UNREADABLE
    else:
        body = b""
    environ["wsgi.input"] = io.BytesIO(body)
    return body, None


def _read_request(environ: Environ) -> tuple[dict[str, Any], str | None]:
    """Buffer the body for the app and describe the request. The second item says why the request
    cannot be recorded."""
    headers = [
        [(k[5:] if k.startswith("HTTP_") else k).lower().replace("_", "-"), str(v)]
        for k, v in environ.items()
        if (k.startswith("HTTP_") or k in ("CONTENT_TYPE", "CONTENT_LENGTH")) and v != ""
    ]
    body, skip = _buffer_body(environ)
    if body and not environ.get("CONTENT_LENGTH"):
        # Django reads no byte without a length. Replay sends the same body with this framing.
        environ["CONTENT_LENGTH"] = str(len(body))
        environ.pop("HTTP_TRANSFER_ENCODING", None)
    path = quote(environ.get("SCRIPT_NAME", "") + environ.get("PATH_INFO", ""), safe=_PATH_SAFE)
    target = path + (f"?{environ['QUERY_STRING']}" if environ.get("QUERY_STRING") else "")
    try:
        text = {"text": body.decode("utf-8")}
    except UnicodeDecodeError:
        text = {"b64": base64.b64encode(body).decode("ascii")}
    method = environ["REQUEST_METHOD"]
    return {"method": method, "target": target, "headers": headers, "body": text}, skip


def _start(client: Client, request: dict[str, Any], skip: str | None) -> tuple[_op.Op | None, int]:
    """The op, or None plus a status to answer with (0 means run the app without Repro It)."""
    connected = False
    try:
        replay = client.connect() == "replay"
        connected = True
    except OSError:
        replay = os.environ.get("REPROIT_MODE") == "replay"
    if replay and skip:
        return None, 0  # Not the recorded request, which was read whole.
    refuse = 500 if replay else 0
    started = start_request(request, replay, skip)
    if started is None or not connected:
        return None, refuse
    op_id, trace, frame = started
    try:
        reply = client.start(frame, replay)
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

    def note_start(self, status: str, headers: list[tuple[str, str]], head: bool) -> None:
        self.status = int(status.split(" ", 1)[0])
        if not isinstance(headers, (list, tuple)):
            raise TypeError("reading an iterator would take the headers from the server")
        pairs = [[k.lower(), v] for k, v in headers]
        length = next((v for k, v in pairs if k == "content-length"), "")
        if length.isdecimal():
            self.left = 0 if head else int(length)
        self.op.resp_headers = pairs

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
        op, refuse = _start(client, *_read_request(environ)) if client is not None else (None, 0)
        if op is None or client is None:
            if refuse:
                start_response("500 Internal Server Error", [("Content-Type", "text/plain")])
                return [f"reproit: {NO_REPLAY_DATA}".encode()]
            return self.app(environ, start_response)
        run = _Run(client, op)

        def wrapped_start(status: str, headers: list[tuple[str, str]], *rest: Any) -> Any:
            try:
                run.note_start(status, headers, environ["REQUEST_METHOD"] == "HEAD")
            except Exception:  # A status or header of a wrong type is for the server to refuse.
                op.resp = None
            return start_response(status, headers, *rest)

        token = _op.context.set(op)
        try:
            return _Body(self.app(environ, wrapped_start), run)  # Raises on a result of None.
        except Exception as exc:
            run.error = error_identity(exc)
            run.end()
            raise
        finally:
            _op.context.reset(token)
