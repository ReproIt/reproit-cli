"""Records the HTTP calls of an in process capture: `http.client` (urllib, requests, urllib3,
botocore) and the `httpx` transports. Bytes are copied as the app reads them, never before."""

from __future__ import annotations

import http.client
import io
import re
from collections.abc import AsyncIterator, Iterator
from typing import Any

from . import _tape
from ._capture import body_of
from ._op import MAX_BODY_BYTES

_HOP = {"connection", "keep-alive", "proxy-connection", "proxy-authenticate", "te", "trailer"}
_HOP |= {"proxy-authorization", "transfer-encoding", "upgrade", "content-length"}
# Only what HTTP allows: int() also takes a sign, `0x`, `_`, and spaces.
_CHUNK_SIZE = re.compile(rb"([0-9a-fA-F]{1,8})(?:[ \t]*;[^\r\n]*)?\r?")


def _kept(headers: Any) -> list[list[str]]:
    pairs = [[str(k), str(v)] for k, v in headers]
    named = {t.strip().lower() for k, v in pairs if k.lower() == "connection" for t in v.split(",")}
    drop = _HOP | named
    return [p for p in pairs if (n := p[0].lower()) not in drop and not n.startswith("x-reproit-")]


class _Buffer:
    """A bounded copy of a stream. One that passes the cap loses the capture."""

    def __init__(self, tape: _tape.Tape) -> None:
        self.tape, self.data, self.eof = tape, bytearray(), False

    def add(self, chunk: Any) -> None:
        if len(self.data) + len(chunk) > MAX_BODY_BYTES * 2:  # Chunk framing has its own bytes.
            self.tape.lose()
        else:
            self.data += chunk


def _dechunk(raw: bytes) -> bytes | None:
    """The body of a chunked message, or None when it is not complete."""
    out, at = bytearray(), 0
    while (end := raw.find(b"\n", at)) >= 0:
        if not (line := _CHUNK_SIZE.fullmatch(raw, at, end)):
            return None
        size = int(line[1], 16)
        if size == 0:
            return bytes(out) if raw.endswith((b"\n\r\n", b"\n\n"), at) else None
        start = end + 1
        out += raw[start : start + size]
        at = start + size + 2
        if at > len(raw):
            return None
    return None


class _Request:
    """One `http.client` request, from `putrequest` to the end of the op."""

    def __init__(self, tape: _tape.Tape, method: str, url: str) -> None:
        self.tape, self.method, self.url = tape, method, url
        self.headers: list[tuple[str, str]] = []
        self.sent = _Buffer(tape)
        self.effect: dict[str, Any] | None = None

    def start(self, conn: Any) -> None:
        # urllib3 has an HTTPS connection of its own, with the same `default_port`.
        scheme = "https" if conn.default_port == http.client.HTTPS_PORT else "http"
        url = self.url or "/"
        if not url.lower().startswith(("http://", "https://")):
            tunnel = getattr(conn, "_tunnel_host", None)
            host = str(tunnel or conn.host).lower()
            port = conn._tunnel_port if tunnel else conn.port
            host = f"[{host}]" if ":" in host else host
            if port != (443 if scheme == "https" else 80):
                host = f"{host}:{port}"
            url = f"{scheme}://{host}{url}"
        call = {"method": self.method, "url": url, "headers": [], "body": {"text": ""}}
        self.effect = self.tape.add({"http": call})

    def complete(self) -> None:
        assert self.effect is not None
        head, mark, body = bytes(self.sent.data).partition(b"\r\n\r\n")
        chunked = any(
            k.lower() == "transfer-encoding" and "chunked" in v.lower() for k, v in self.headers
        )
        decoded = _dechunk(body) if chunked else body
        if not mark or decoded is None or len(decoded) > MAX_BODY_BYTES:
            self.tape.lose()
            return
        self.effect["call"]["http"].update(headers=_kept(self.headers), body=body_of(decoded))


class _Reader:
    """Stands in for the file of a response body and copies what the app takes from it."""

    def __init__(self, fp: Any, copy: _Buffer) -> None:
        self._fp, self._copy = fp, copy

    def _took(self, data: Any, wanted: bool = True) -> Any:
        self._copy.add(data)
        self._copy.eof |= wanted and not data
        return data

    def read(self, size: int | None = -1) -> Any:
        data = self._took(self._fp.read(size), size != 0)
        self._copy.eof |= size is None or size < 0
        return data

    def read1(self, size: int = -1) -> Any:
        return self._took(self._fp.read1(size), size != 0)

    def readline(self, size: int | None = -1) -> Any:
        return self._took(self._fp.readline(size), size != 0)

    def readinto(self, buffer: Any) -> Any:
        return self._into(self._fp.readinto, buffer)

    def readinto1(self, buffer: Any) -> Any:
        return self._into(self._fp.readinto1, buffer)

    def _into(self, read: Any, buffer: Any) -> Any:
        count = read(buffer)
        if count is not None:
            self._took(memoryview(buffer).cast("B")[:count].tobytes(), len(buffer) > 0)
        return count

    def __getattr__(self, name: str) -> Any:
        return getattr(self._fp, name)


def _watch(response: Any, request: _Request) -> None:
    copy = _Buffer(request.tape)
    if response.fp is not None:
        response.fp = _Reader(response.fp, copy)
    status, chunked = response.status, response.chunked
    headers = list(response.msg.items())
    length = response.msg.get("content-length", "").strip()
    bodiless = request.method == "HEAD" or status < 200 or status in (204, 304)

    def finish() -> None:
        raw = bytes(copy.data)
        body: bytes | None
        if bodiless:
            body = b""
        elif chunked:
            body = _dechunk(raw)
        elif length.isdigit():
            body = raw[: int(length)] if len(raw) >= int(length) else None
        else:
            body = raw if copy.eof else None
        if body is None or len(body) > MAX_BODY_BYTES or request.effect is None:
            request.tape.lose()
            return
        reply = {"status": status, "headers": _kept(headers), "body": body_of(body)}
        request.effect["reply"] = {"http": reply}

    request.tape.finishers.append(finish)


class _Source:
    """A file body of a request, copied as `http.client` reads it."""

    def __init__(self, data: Any, copy: _Buffer) -> None:
        self._data, self._copy = data, copy

    def read(self, *args: Any) -> Any:
        chunk = self._data.read(*args)
        self._copy.add(chunk)
        return chunk


def _patch_http_client() -> None:
    cls: Any = http.client.HTTPConnection
    putrequest, putheader = cls.putrequest, cls.putheader
    send, getresponse = cls.send, cls.getresponse

    def new_putrequest(self: Any, method: str, url: str, *args: Any, **kw: Any) -> None:
        tape = _tape.current()
        self._reproit = _Request(tape, method, url) if tape else None
        putrequest(self, method, url, *args, **kw)

    def new_putheader(self: Any, header: Any, *values: Any) -> None:
        putheader(self, header, *values)
        if request := getattr(self, "_reproit", None):
            texts = [v.decode("latin-1") if isinstance(v, bytes) else str(v) for v in values]
            name = header.decode("ascii") if isinstance(header, bytes) else header
            request.headers.append((name, "\r\n\t".join(texts)))

    def new_send(self: Any, data: Any) -> None:
        request = getattr(self, "_reproit", None)
        if request and not (isinstance(data, bytes) and data.startswith(b"CONNECT ")):
            if request.effect is None:
                request.start(self)
            if isinstance(data, io.TextIOBase):
                # http.client encodes its text only when it sees the reader itself.
                request.tape.lose()
            elif hasattr(data, "read"):
                data = _Source(data, request.sent)
            elif isinstance(data, (bytes, bytearray, memoryview)):
                request.sent.add(data)
            else:
                request.tape.lose()
        send(self, data)

    def new_getresponse(self: Any) -> Any:
        request = self.__dict__.pop("_reproit", None)
        response = getresponse(self)  # A failure leaves the call without a reply.
        if request and request.effect is not None:
            request.complete()
            _watch(response, request)
        return response

    cls.putrequest, cls.putheader = new_putrequest, new_putheader
    cls.send, cls.getresponse = new_send, new_getresponse


def _copying_stream(httpx: Any) -> Any:
    """A sync and async byte stream that copies what is taken from another one."""

    class Copy(httpx.SyncByteStream, httpx.AsyncByteStream):  # type: ignore[misc]
        def __init__(self, stream: Any, copy: _Buffer) -> None:
            self._stream, self._copy = stream, copy

        def __iter__(self) -> Iterator[bytes]:
            for chunk in self._stream:
                self._copy.add(chunk)
                yield chunk
            self._copy.eof = True

        async def __aiter__(self) -> AsyncIterator[bytes]:
            async for chunk in self._stream:
                self._copy.add(chunk)
                yield chunk
            self._copy.eof = True

        def close(self) -> None:
            self._stream.close()

        async def aclose(self) -> None:
            await self._stream.aclose()

    return Copy


def _pairs(raw: Any) -> list[tuple[str, str]]:
    return [(k.decode("latin-1"), v.decode("latin-1")) for k, v in raw]


class _Exchange:
    """One `httpx` transport request, from the send to the end of the op."""

    def __init__(self, tape: _tape.Tape, request: Any, stream: Any) -> None:
        self.tape, self.method, self.stream = tape, request.method, stream
        url = request.url
        target = f"{url.scheme}://{url.netloc.decode('ascii')}{url.raw_path.decode('ascii')}"
        headers = _kept(_pairs(request.headers.raw))
        call = {"method": self.method, "url": target, "headers": headers, "body": {}}
        self.sent, self.got = _Buffer(tape), _Buffer(tape)
        request.stream = stream(request.stream, self.sent)
        self.effect = tape.add({"http": call})

    def watch(self, response: Any) -> None:
        response.stream = self.stream(response.stream, self.got)
        status = response.status_code
        headers = _kept(_pairs(response.headers.raw))
        length = response.headers.get("content-length")
        empty = self.method == "HEAD" or status in (204, 304) or length == "0"

        def finish() -> None:
            sent, got = self.sent, self.got
            done = (sent.eof or not sent.data) and (got.eof or empty)
            if not done or max(len(sent.data), len(got.data)) > MAX_BODY_BYTES:
                self.tape.lose()
                return
            self.effect["call"]["http"]["body"] = body_of(bytes(sent.data))
            body = body_of(bytes(got.data))
            self.effect["reply"] = {"http": {"status": status, "headers": headers, "body": body}}

        self.tape.finishers.append(finish)


def _patch_httpx() -> None:
    try:
        import httpx
    except ImportError:
        return
    stream = _copying_stream(httpx)
    handle = httpx.HTTPTransport.handle_request
    handle_async = httpx.AsyncHTTPTransport.handle_async_request

    def handle_request(self: Any, request: Any) -> Any:
        if (tape := _tape.current()) is None:
            return handle(self, request)
        exchange = _Exchange(tape, request, stream)
        response = handle(self, request)
        exchange.watch(response)
        return response

    async def handle_async_request(self: Any, request: Any) -> Any:
        if (tape := _tape.current()) is None:
            return await handle_async(self, request)
        exchange = _Exchange(tape, request, stream)
        response = await handle_async(self, request)
        exchange.watch(response)
        return response

    httpx.HTTPTransport.handle_request = handle_request  # type: ignore[method-assign]
    httpx.AsyncHTTPTransport.handle_async_request = handle_async_request  # type: ignore[method-assign]


_installed = False


def install() -> None:
    global _installed
    if not _installed:
        _installed = True
        _patch_http_client()
        _patch_httpx()
