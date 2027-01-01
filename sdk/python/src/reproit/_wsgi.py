"""WSGI middleware: one op per HTTP request. Works with Django, Flask, and others, under a
threaded server such as gunicorn `--threads`."""

from __future__ import annotations

import base64
import io
import os
from collections.abc import Buffer, Callable, Iterable, Iterator
from typing import Any
from urllib.parse import quote

from . import _op, _warm
from ._answer import Answer
from ._asgi import NO_REPLAY_DATA, start_request, started_op
from ._client import Client
from ._error import error_identity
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


class _Body:
    """The response iterable. It keeps the op current while the server pulls chunks, and it
    sends the end frame once: before the chunk that completes the response, because a signal can
    end the process as soon as the client has it. With a length that nobody knows, the end goes
    out when the chunks run out. A server that closes the iterable before that lost its client."""

    def __init__(self, result: Iterable[bytes], answer: Answer) -> None:
        self._chunks = len(result) if isinstance(result, (list, tuple)) else None
        self._iter: Iterator[bytes] = iter(result)
        self._result, self._answer = result, answer

    def __iter__(self) -> _Body:
        return self

    def __next__(self) -> bytes:
        token = _op.context.set(self._answer.op)
        try:
            chunk = next(self._iter)
        except StopIteration:
            self._answer.end()
            raise
        except BaseException as exc:  # A worker can stop a request with one that is no `Exception`.
            self._answer.end(error_identity(exc))
            raise
        finally:
            _op.context.reset(token)
        self._answer.add(chunk)
        if self._chunks is not None:
            self._chunks -= 1
        if self._chunks == 0 or self._answer.whole:
            self._answer.end()
        return chunk

    def close(self) -> None:
        # Django can send SQL here. Without a tag it would reach the other operations in flight.
        token = _op.context.set(self._answer.op)
        try:
            if (close := getattr(self._result, "close", None)) is not None:
                close()
        finally:
            _op.context.reset(token)
            self._answer.end() if self._chunks == 0 else self._answer.abort()


class ReproItWsgiMiddleware:
    def __init__(self, app: Callable[[Environ, StartResponse], Iterable[bytes]]) -> None:
        self.app = app

    def __call__(self, environ: Environ, start_response: StartResponse) -> Iterable[bytes]:
        from . import get_client

        if get_client() is None:
            return self.app(environ, start_response)
        request, skip = _read_request(environ)
        if skip is None and _warm.wanted(request):
            status, headers, body = _warm.run(lambda: self._whole(environ, request))
            start_response(status, headers)
            return [body]
        return self._serve(environ, start_response, request, skip)

    def _whole(self, environ: Environ, request: dict[str, Any]) -> tuple[str, list[Any], bytes]:
        """The whole response, for the process that talks to the client."""
        head: list[Any] = ["", []]
        chunks: list[bytes] = []

        def start_response(status: str, headers: list[Any], *_: Any) -> Callable[[bytes], None]:
            head[:] = [status, [tuple(pair) for pair in headers]]
            return chunks.append

        body = self._serve(environ, start_response, request, None)
        try:
            chunks.extend(body)
        finally:
            if (close := getattr(body, "close", None)) is not None:
                close()
        return head[0], head[1], b"".join(chunks)

    def _serve(
        self,
        environ: Environ,
        start_response: StartResponse,
        request: dict[str, Any],
        skip: str | None,
    ) -> Iterable[bytes]:
        from . import get_client

        client = get_client()
        op, refuse = _start(client, request, skip) if client is not None else (None, 0)
        if op is None or client is None:
            if refuse:
                start_response("500 Internal Server Error", [("Content-Type", "text/plain")])
                return [f"reproit: {NO_REPLAY_DATA}".encode()]
            return self.app(environ, start_response)
        answer = Answer(client.notify, op, environ["REQUEST_METHOD"] == "HEAD")

        def wrapped_start(status: str, headers: list[tuple[str, str]], *rest: Any) -> Any:
            try:
                answer.status = int(status.split(" ", 1)[0])
                if not isinstance(headers, (list, tuple)):
                    raise TypeError("reading an iterator would take the headers from the server")
                answer.start(answer.status, [[k.lower(), v] for k, v in headers])
            except Exception:  # A status or header of a wrong type is for the server to refuse.
                op.resp = None
            return start_response(status, headers, *rest)

        token = _op.context.set(op)
        try:
            return _Body(self.app(environ, wrapped_start), answer)  # Raises on a result of None.
        except BaseException as exc:
            answer.end(error_identity(exc))
            raise
        finally:
            _op.context.reset(token)
