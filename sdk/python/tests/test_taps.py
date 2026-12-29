"""The in-process taps and the uploader: linear parsing, untappable connections, and what a
failed upload says."""

# ruff: noqa: F811  (the `cloud` fixture of test_lambda is imported and then named)
from __future__ import annotations

import asyncio
import http.client
import io
import socket
import struct
import sys
import threading
import time
from collections.abc import Iterator
from types import SimpleNamespace
from typing import Any

import pytest

import reproit
from fake_cloud import API_KEY, FakeCloud
from reproit import _http_tap, _op, _redis_tap, _tape
from test_lambda import boom, cloud, invoke  # noqa: F401


@pytest.fixture(autouse=True)
def quiet_start() -> None:
    getattr(_tape, "_warned", {}).clear()  # Each test sees the first warning again.


@pytest.fixture
def tape() -> Iterator[_tape.Tape]:
    tape = _tape.Tape("t", frozenset())
    token = _op.context.set(tape)
    yield tape
    _op.context.reset(token)


def command(*args: str) -> bytes:
    return f"*{len(args)}\r\n".encode() + b"".join(f"${len(a)}\r\n{a}\r\n".encode() for a in args)


def replies(commands: bytes, stream: bytes, size: int) -> list[str]:
    """What the tap records when the replies arrive in pieces of `size` bytes."""
    tape = _tape.current()
    assert tape is not None
    start = len(tape.effects)
    tap = _redis_tap.Tap(SimpleNamespace())
    tap.wrote(commands)
    for at in range(0, len(stream), size):
        tap.read(stream[at : at + size])
    assert not tap.broken and not tape.lost
    return [e["reply"]["redis"]["wire"]["text"] for e in tape.effects[start:]]


def test_a_reply_cut_at_any_byte_gives_the_same_frames(tape: _tape.Tape) -> None:
    push = b">2\r\n$10\r\ninvalidate\r\n*1\r\n$1\r\nk\r\n"
    frames = [
        b"*2\r\n*2\r\n$1\r\na\r\n*0\r\n%1\r\n+k\r\n~2\r\n:1\r\n,1.5\r\n",
        b"|1\r\n+ttl\r\n:3\r\n$4\r\n\r\n\r\n\r\n",
        b"$-1\r\n",
        b"*-1\r\n",
        b"_\r\n",
        b"=7\r\ntxt:abc\r\n",
        b"(12345678901234567890\r\n",
        b"-ERR no\r\n",
        b"#t\r\n",
        b"*1\r\n*1\r\n*1\r\n$0\r\n\r\n",
    ]
    commands = command("GET", "k") * len(frames)
    stream = push + b"".join(f + push for f in frames)
    whole = replies(commands, stream, len(stream))
    assert whole == [f.decode() for f in frames]
    assert replies(commands, stream, 1) == whole
    assert replies(commands, stream, 7) == whole


def test_a_large_reply_in_pieces_is_parsed_once(
    tape: _tape.Tape, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A parse of the whole buffer on each read is quadratic."""
    items = 20_000
    stream = f"*{items}\r\n".encode() + b"$20\r\nabcdefghijklmnopqrst\r\n" * items
    lengths = []

    def counting(text: Any, *base: int) -> int:
        lengths.append(1)
        return int(text, *base)

    monkeypatch.setattr(_redis_tap, "int", counting, raising=False)
    start = time.monotonic()
    [reply] = replies(command("LRANGE", "k", "0", "-1"), stream, 1024)
    assert time.monotonic() - start < 2
    assert len(reply) == len(stream)
    assert len(lengths) < items + 20  # Each length line once, and the few of the command.


@pytest.mark.parametrize(
    ("size", "length"),
    [(b"-6", 5), (b"+5", 5), (b"0x5", 5), (b"1_0", 16), (b" 5", 5), (b"5 ", 5), (b"\t5", 5),
     (b"0" * 30 + b"5", 5), (b"f" * 30, 5), (b"", 5)],
)  # fmt: skip
def test_a_chunk_size_that_http_does_not_allow_is_refused(size: bytes, length: int) -> None:
    """A negative size must not loop on one line, and int() alone accepts too much."""
    out: list[bytes | None] = []
    raw = size + b"\r\n" + b"x" * length + b"\r\n0\r\n\r\n"
    thread = threading.Thread(target=lambda: out.append(_http_tap._dechunk(raw)), daemon=True)
    thread.start()
    thread.join(2)
    assert out == [None]


def test_chunk_sizes_that_http_allows_are_read() -> None:
    raw = b"5;name=v\r\nhello\r\n1 ;x\r\n!\r\n000A\r\n0123456789\r\n0\r\n\r\n"
    assert _http_tap._dechunk(raw) == b"hello!0123456789"


@pytest.fixture
def echo() -> Iterator[tuple[int, list[bytes]]]:
    """A server that keeps the four body bytes of each request."""
    server, got = socket.create_server(("127.0.0.1", 0)), []

    def serve() -> None:
        peer, _ = server.accept()
        with peer:
            data = b""
            while len(data.partition(b"\r\n\r\n")[2]) < 4 and (more := peer.recv(4096)):
                data += more
            got.append(data.partition(b"\r\n\r\n")[2])
            peer.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")

    threading.Thread(target=serve, daemon=True).start()
    yield server.getsockname()[1], got
    server.close()


def test_a_text_reader_is_sent_as_without_the_tap(
    cloud: FakeCloud,
    echo: tuple[int, list[bytes]],
) -> None:
    """The wrapper must not hide that the reader gives text, else the send raises TypeError."""
    port, got = echo

    def handler(event: Any, context: Any) -> Any:
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
        conn.putrequest("POST", "/")
        conn.putheader("content-length", "4")
        conn.endheaders()
        conn.send(io.StringIO("caf\u00e9"))
        conn.getresponse().read()
        raise KeyError("boom")

    with pytest.raises(KeyError):
        invoke(reproit.wrap_lambda(handler), {})
    assert got == [b"caf\xe9"]
    assert not cloud.steps  # The body is not recorded, so no capture.


INVALID = "REPROIT_API_KEY is invalid or revoked (401). Create a new key at {url}/app/settings."
NO_PLAN = (
    "this org has no Team subscription (402), so captures are not uploaded. "
    "Subscribe at {url}/app/settings."
)
CI_KEY = "a ci key cannot upload captures (403). Use an ingest key in production."


@pytest.mark.parametrize(
    ("step", "status", "line"),
    [
        ("upload-url", 401, INVALID),
        ("upload-url", 402, NO_PLAN),
        ("upload-url", 403, CI_KEY),
        ("metadata", 401, INVALID),
        ("metadata", 402, NO_PLAN),
        ("metadata", 403, CI_KEY),
        ("metadata", 500, "capture upload failed at metadata (HTTP 500)"),
        # The presigned storage URL refused, which is not about the API key.
        ("PUT", 401, "capture upload failed at PUT (HTTP 401)"),
        ("PUT", 403, "capture upload failed at PUT (HTTP 403)"),
    ],
)
def test_a_refused_upload_says_what_to_do_once(
    cloud: FakeCloud,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    step: str,
    status: int,
    line: str,
) -> None:
    monkeypatch.setenv("REPROIT_CLOUD_URL", f"{cloud.url}/")  # No double slash in the message.
    cloud.answers[step] = (status, {})
    handler = reproit.wrap_lambda(boom, cooldown_secs=0)
    for _ in range(2):
        with pytest.raises(KeyError, match="boom"):
            invoke(handler, {})
    err = capsys.readouterr().err
    assert err == f"reproit: {line.format(url=cloud.url)}\n"
    assert API_KEY not in err and "secret" not in err


@pytest.mark.parametrize("step", ["upload-url", "metadata"])
def test_a_capture_that_exists_is_success(
    cloud: FakeCloud,
    capsys: pytest.CaptureFixture[str],
    step: str,
) -> None:
    cloud.answers[step] = (409, {})
    with pytest.raises(KeyError):
        invoke(reproit.wrap_lambda(boom), {})
    assert capsys.readouterr().err == ""
    assert cloud.steps == ["upload-url"] if step == "upload-url" else len(cloud.steps) == 3


def test_a_redirect_is_not_followed(
    cloud: FakeCloud,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """A followed redirect sends the API key to the new place."""
    other = FakeCloud()
    cloud.answers["upload-url"] = (302, {"location": f"{other.url}/v1/captures"})
    seen: list[str] = []
    handler: Any = other.server.RequestHandlerClass
    handler.do_GET = lambda self: seen.append(self.path)
    try:
        with pytest.raises(KeyError):
            invoke(reproit.wrap_lambda(boom), {})
    finally:
        other.close()
    assert not seen and not other.steps
    assert "upload-url (HTTP 302)" in capsys.readouterr().err


def postgres(peer: socket.socket) -> None:
    """Accepts a login and answers each simple query with an empty result."""

    def message(tag: bytes, body: bytes) -> bytes:
        return tag + struct.pack("!I", len(body) + 4) + body

    ready = message(b"Z", b"I")
    with peer:
        peer.recv(4096)
        hello = message(b"S", b"server_version\x0016.0\x00")
        peer.sendall(message(b"R", struct.pack("!I", 0)) + hello + ready)
        while (data := peer.recv(4096)) and data[:1] == b"Q":
            peer.sendall(message(b"C", b"SET\x00") + ready)


@pytest.mark.skipif(sys.platform == "win32", reason="uvloop has no Windows build")
def test_asyncpg_on_uvloop_makes_no_capture_and_says_so(
    cloud: FakeCloud,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """A capture with no queries must not be uploaded."""
    import uvloop

    from reproit._asyncpg import AsyncpgConnection

    server = socket.create_server(("127.0.0.1", 0))
    threading.Thread(target=lambda: postgres(server.accept()[0]), daemon=True).start()
    port = server.getsockname()[1]
    loop = uvloop.new_event_loop()
    dsn = f"postgresql://u@127.0.0.1:{port}/d?sslmode=disable"
    conn: Any = None

    def handler(event: Any, context: Any) -> Any:
        nonlocal conn
        if conn is None:
            connect = asyncpg.connect(dsn, connection_class=AsyncpgConnection)
            conn = loop.run_until_complete(connect)
        loop.run_until_complete(conn.execute("SET x = 1"))
        raise KeyError("boom")

    import asyncpg

    wrapped = reproit.wrap_lambda(handler, cooldown_secs=0)
    try:
        for _ in range(2):  # The second capture uses the connection of the first.
            with pytest.raises(KeyError):
                invoke(wrapped, {})
        assert not cloud.steps
        line = "asyncpg cannot be recorded on uvloop. Use the default asyncio loop."
        assert capsys.readouterr().err == f"reproit: {line}\n"
    finally:
        loop.run_until_complete(asyncio.wait_for(conn.close(), 2))
        loop.close()
        server.close()


def test_the_https_connection_of_urllib3_is_recorded_as_https(tape: _tape.Tape) -> None:
    from urllib3.connection import HTTPConnection, HTTPSConnection

    for conn, url in (
        (HTTPSConnection("a.test"), "https://a.test/x"),
        (HTTPConnection("a.test"), "http://a.test/x"),
    ):
        request = _http_tap._Request(tape, "GET", "/x")
        request.start(conn)
        assert request.effect is not None
        assert request.effect["call"]["http"]["url"] == url
