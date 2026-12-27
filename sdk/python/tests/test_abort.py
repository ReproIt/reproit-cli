"""A client that goes away before it has the whole response. Record ends the op with 499, which is
no failure and no success. Replay sends no `end`, because the replayed request got no answer."""

from __future__ import annotations

import asyncio
import socket
import threading
import time
from collections.abc import AsyncIterator, Callable, Iterator
from typing import Any

import pytest
import uvicorn
from starlette.responses import StreamingResponse

import reproit
from fake_control import FakeControl

OP = "0123456789abcdef"
GONE = {"type": "http.disconnect"}
START = {"type": "http.response.start", "status": 200, "headers": []}
PART = {"type": "http.response.body", "body": b"a", "more_body": True}
LAST = {"type": "http.response.body", "body": b"b"}
SIZED = {**START, "headers": [(b"content-length", b"1")]}


@pytest.fixture(params=["record", "replay"])
def engine(request: pytest.FixtureRequest, ctl: FakeControl) -> FakeControl:
    ctl.mode, ctl.capture = request.param, request.param == "record"
    return ctl


def outcome(ctl: FakeControl) -> tuple[int, str | None] | None:
    """The status and error kind of the op, or None when it sent no `end`."""
    ctl.wait_for("start")
    try:
        [end] = ctl.wait_for("end", timeout_s=0.3)
    except AssertionError:
        return None
    got, error = end["outcome"], end["outcome"]["error"]
    assert got["status"] != 499 or "response" not in got  # Never a cut-off body.
    return got["status"], error and error["kind"]


class Client:
    """The server side of one ASGI request. The client leaves after `stay` response messages, and
    with `loud` the server then raises from `send`."""

    def __init__(self, stay: int, loud: bool = False, method: str = "GET") -> None:
        self.stay, self.loud, self.method = stay, loud, method
        self.left = asyncio.Event()
        self.unread = True

    async def receive(self) -> dict[str, Any]:
        if self.unread:
            self.unread = False
            return {"type": "http.request", "body": b""}
        await self.left.wait()
        return GONE

    async def send(self, message: Any) -> None:
        if self.left.is_set() and self.loud:
            raise OSError("the client went away")
        self.stay -= 1
        if self.stay == 0:
            self.left.set()

    async def run(self, app: Any) -> None:
        if self.stay == 0:
            self.left.set()
        headers = [(b"x-reproit-op", OP.encode())]
        scope = {"type": "http", "method": self.method, "path": "/x", "headers": headers}
        await reproit.ReproItMiddleware(app)(scope, self.receive, self.send)


def sends(*messages: dict[str, Any]) -> Any:
    async def app(scope: Any, receive: Any, send: Any) -> None:
        for message in messages:
            await send(message)

    return app


async def waits_for_the_client(scope: Any, receive: Any, send: Any) -> None:
    while (await receive())["type"] != "http.disconnect":
        pass


async def hangs(scope: Any, receive: Any, send: Any) -> None:
    await asyncio.sleep(60)


async def fails_late(scope: Any, receive: Any, send: Any) -> None:
    await waits_for_the_client(scope, receive, send)
    raise KeyError("a bug")


@pytest.mark.parametrize(
    ("app", "stay", "loud"),
    [
        (waits_for_the_client, 0, False),
        (sends(START, PART), 2, False),  # Such as a streaming response that stops in silence.
        (sends(START, PART, LAST), 2, False),
        (sends(START, PART, LAST), 2, True),
        (sends(START, LAST), 0, False),  # The handler was slow and never asked for the client.
    ],
)
def test_an_asgi_request_whose_client_left_is_no_success(
    engine: FakeControl, app: Any, stay: int, loud: bool
) -> None:
    async def run() -> None:
        try:
            await Client(stay, loud).run(app)
        except OSError:
            assert loud  # The server gets its own error back.

    asyncio.run(run())
    assert outcome(engine) == ((499, None) if engine.mode == "record" else None)


@pytest.mark.parametrize("left", [True, False])
def test_a_cancelled_asgi_request(engine: FakeControl, left: bool) -> None:
    """A server that cancels for a lost client is no failure. A timeout of the app is one."""

    async def run() -> None:
        with pytest.raises(TimeoutError):
            await asyncio.wait_for(Client(0 if left else -1).run(hangs), 0.1)

    asyncio.run(run())
    gone = (499, None) if engine.mode == "record" else None
    assert outcome(engine) == (gone if left else (500, None))


@pytest.mark.parametrize(
    ("app", "stay", "method", "want"),
    [
        (fails_late, 0, "GET", (500, "KeyError")),
        (sends(SIZED, PART, {**LAST, "body": b""}), 2, "GET", (200, None)),
        (sends(START, LAST), 1, "HEAD", (200, None)),
        (sends({**START, "status": 204}, LAST), 1, "GET", (204, None)),
    ],
)
def test_a_client_that_left_hides_no_failure_and_no_whole_response(
    engine: FakeControl, app: Any, stay: int, method: str, want: Any
) -> None:
    async def run() -> None:
        try:
            await Client(stay, method=method).run(app)
        except KeyError:
            assert app is fails_late

    asyncio.run(run())
    assert outcome(engine) == want


def test_a_failure_with_a_cut_off_body_stays_a_failure(ctl: FakeControl) -> None:
    asyncio.run(Client(2).run(sends({**START, "status": 502}, PART)))
    assert outcome(ctl) == (502, None)


def test_a_stream_on_uvicorn_whose_client_left_is_no_success(engine: FakeControl) -> None:
    async def forever() -> AsyncIterator[bytes]:
        while True:
            yield b"tick"
            await asyncio.sleep(0.01)

    app = reproit.ReproItMiddleware(StreamingResponse(forever()))
    server = uvicorn.Server(uvicorn.Config(app, port=0, lifespan="off", log_level="error"))
    thread = threading.Thread(target=server.run)
    thread.start()
    while not server.started:
        time.sleep(0.01)
    with socket.create_connection(server.servers[0].sockets[0].getsockname()) as client:
        client.sendall(f"GET / HTTP/1.1\r\nhost: a\r\nx-reproit-op: {OP}\r\n\r\n".encode())
        assert client.recv(4096).startswith(b"HTTP/1.1 200")
    got = outcome(engine)
    server.should_exit = True
    thread.join(10)
    assert got == ((499, None) if engine.mode == "record" else None)


def wsgi(app: Any, read: int, method: str = "GET", close: bool = True) -> Callable[[], None]:
    """What a WSGI server does when its client leaves after `read` chunks."""

    def run() -> None:
        environ = {"REQUEST_METHOD": method, "PATH_INFO": "/x", "HTTP_X_REPROIT_OP": OP}
        body = reproit.ReproItWsgiMiddleware(app)(environ, lambda *_: None)
        for _ in range(read):
            next(iter(body))
        if close:
            body.close()  # type: ignore[attr-defined]

    return run


def answers(status: str, *headers: tuple[str, str], chunks: int = 3) -> Any:
    def app(environ: Any, start_response: Any) -> Iterator[bytes]:
        start_response(status, list(headers))
        return iter([b"a"] * chunks)

    return app


def generates(environ: Any, start_response: Any) -> Iterator[bytes]:
    start_response("200 OK", [])
    yield b"a"
    yield b"b"


@pytest.mark.parametrize(
    ("app", "read"),
    [(generates, 0), (generates, 1), (answers("200 OK"), 0), (answers("200 OK"), 2)],
)
def test_a_wsgi_response_that_the_server_closes_early_is_no_success(
    engine: FakeControl, app: Any, read: int
) -> None:
    wsgi(app, read)()
    assert outcome(engine) == ((499, None) if engine.mode == "record" else None)


@pytest.mark.parametrize(
    ("app", "read", "method", "want"),
    [
        (answers("200 OK", ("Content-Length", "2")), 2, "GET", 200),
        (answers("200 OK"), 0, "HEAD", 200),
        (answers("304 Not Modified"), 0, "GET", 304),
        (lambda e, s: s("200 OK", []) or [], 0, "GET", 200),
    ],
)
def test_a_wsgi_response_that_is_whole_keeps_its_status(
    engine: FakeControl, app: Any, read: int, method: str, want: int
) -> None:
    wsgi(app, read, method)()
    assert outcome(engine) == (want, None)


def test_a_wsgi_failure_with_a_cut_off_body_stays_a_failure(ctl: FakeControl) -> None:
    wsgi(answers("502 Bad Gateway"), 1)()
    assert outcome(ctl) == (502, None)


@pytest.mark.parametrize("streams", [False, True])
def test_a_wsgi_op_ends_when_the_worker_stops_its_thread(
    engine: FakeControl, streams: bool
) -> None:
    """Such as `gevent.Timeout`, which is no `Exception`. The op must not stay open."""

    def app(environ: Any, start_response: Any) -> Iterator[bytes]:
        if not streams:
            raise SystemExit(1)
        return (exec("raise SystemExit(1)") or b"" for _ in range(1))

    with pytest.raises(SystemExit):
        wsgi(app, 1, close=False)()
    assert outcome(engine) == (500, "SystemExit")
