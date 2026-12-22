"""The control client alone: frame order, fire-and-forget sends, dead or stalled servers."""

from __future__ import annotations

import asyncio
import importlib
import json
import socket
import threading
import time
from collections.abc import Callable, Iterator
from typing import Any

import pytest

from fake_control import FakeControl
from reproit._aconn import MAX_WRITE_BUFFER_BYTES, encode_frame
from reproit._client import Client
from reproit._op import Op
from test_shim import call, make_app

# `reproit._client` the attribute is the shared client, so the module needs its full name.
client_mod = importlib.import_module("reproit._client")
Handler = Callable[[dict[str, Any], socket.socket], None]


class Stub:
    """A control server that hands each frame to a callback. `read=False` never reads at all."""

    def __init__(
        self, handler: Handler | None = None, read: bool = True, mode: str = "record"
    ) -> None:
        self.mode = mode
        self.handler = handler or (lambda frame, conn: None)
        self.read = read
        self.conns: list[socket.socket] = []
        self._srv = socket.socket()
        self._srv.bind(("127.0.0.1", 0))
        self._srv.listen()
        self.address = f"127.0.0.1:{self._srv.getsockname()[1]}"
        threading.Thread(target=self._accept, daemon=True).start()

    def close(self) -> None:
        self._srv.close()
        for conn in self.conns:
            conn.close()

    def _accept(self) -> None:
        while True:
            try:
                conn, _ = self._srv.accept()
            except OSError:
                return
            self.conns.append(conn)
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _serve(self, conn: socket.socket) -> None:
        stream = conn.makefile("rb")
        try:
            for line in stream:
                frame = json.loads(line)
                if frame["t"] == "hello":
                    reply(conn, {"id": frame["id"], "t": "hello", "mode": self.mode})
                    if not self.read:
                        return  # Keeps the connection open and never reads again.
                else:
                    self.handler(frame, conn)
        except OSError:
            pass


def hang_up(frame: dict[str, Any], conn: socket.socket) -> None:
    conn.shutdown(socket.SHUT_RDWR)  # `close` alone keeps the socket open under makefile().


def reply(conn: socket.socket, body: dict[str, Any]) -> None:
    conn.sendall(json.dumps(body).encode() + b"\n")


@pytest.fixture
def stubs() -> Iterator[list[Stub]]:
    made: list[Stub] = []
    yield made
    for stub in made:
        stub.close()


def started(
    stubs: list[Stub], handler: Handler | None = None, read: bool = True, mode: str = "record"
) -> Stub:
    stubs.append(stub := Stub(handler, read, mode))
    return stub


def test_frames_arrive_in_send_order_under_concurrency() -> None:
    ctl = FakeControl()
    client = Client(ctl.address)
    client.connect()

    def worker(n: int) -> None:
        for i in range(100):
            if i % 3:
                client.notify({"t": "end", "op": f"w{n}", "seq": i})
            else:
                client.request({"t": "start", "op": f"w{n}", "seq": i}).result(5)

    threads = [threading.Thread(target=worker, args=(n,)) for n in range(8)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    ctl.wait_for("end", 8 * 66)
    ctl.wait_for("start", 8 * 34)
    ctl.close()
    ids = [f["id"] for f in ctl.frames]
    assert ids == sorted(ids) and len(set(ids)) == len(ids) == 8 * 100 + 1
    for n in range(8):  # Each thread's own frames keep their order.
        seqs = [f["seq"] for f in ctl.frames if f.get("op") == f"w{n}"]
        assert seqs == list(range(100))


def test_notify_registers_no_waiter_and_drops_the_reply() -> None:
    ctl = FakeControl()
    client = Client(ctl.address)
    client.connect()
    for _ in range(50):
        client.notify({"t": "end", "op": "a"})
    ctl.wait_for("end", 50)
    assert client._pending == {}
    assert client.request({"t": "start", "op": "a"}).result(5)["t"] == "ok"  # The reader lives.
    ctl.close()


def test_notify_never_raises_without_a_server() -> None:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    client = Client(f"127.0.0.1:{port}")
    for _ in range(3):
        client.notify({"t": "end", "op": "a"})
    with pytest.raises(OSError):
        client.request({"t": "start", "op": "a"})


def test_notify_never_raises_after_the_server_closes_mid_stream(stubs: list[Stub]) -> None:
    stub = started(stubs, hang_up)
    client = Client(stub.address)
    client.connect()
    for _ in range(20):
        client.notify({"t": "end", "op": "a"})  # The first one makes the server hang up.
        time.sleep(0.01)
    assert client._sock is None  # The dead connection was dropped, not kept.


def test_stalled_server_cannot_block_notify(
    stubs: list[Stub], monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(client_mod, "SEND_TIMEOUT_S", 0.1)
    client = Client(started(stubs, read=False).address)
    client.connect()
    blob = {"t": "end", "op": "a", "pad": "x" * (2 * 1024 * 1024)}
    worst = 0.0
    for _ in range(10):  # Far beyond the kernel buffers of the stalled connection.
        began = time.monotonic()
        client.notify(blob)
        worst = max(worst, time.monotonic() - began)
    assert worst < 2.0  # Each call is bounded by the send timeout, not by the stalled server.
    assert client._sock is None  # The half-written connection was dropped.


def test_replies_are_matched_by_id_when_they_arrive_out_of_order(stubs: list[Stub]) -> None:
    held: list[dict[str, Any]] = []

    def handler(frame: dict[str, Any], conn: socket.socket) -> None:
        held.append(frame)
        if len(held) == 2:  # Answer the second request first.
            for f in reversed(held):
                reply(conn, {"id": f["id"], "t": "ticks", "ticks": {"clock": [f["n"]]}})

    client = Client(started(stubs, handler).address)

    async def go() -> list[dict[str, Any]]:
        conn = await client.aconn()
        one = conn.request({"t": "start", "op": "a", "n": 1})
        two = conn.request({"t": "start", "op": "b", "n": 2})
        return [await asyncio.wait_for(f, 5) for f in (one, two)]

    first, second = asyncio.run(go())
    assert first["ticks"] == {"clock": [1]} and second["ticks"] == {"clock": [2]}


def test_sync_and_async_connections_work_side_by_side() -> None:
    ctl = FakeControl()
    client = Client(ctl.address)
    assert client.connect() == "record"

    async def go() -> None:
        conn = await client.aconn()
        fut = conn.request({"t": "start", "op": "a"})
        sync = await asyncio.to_thread(lambda: client.request({"t": "start", "op": "b"}).result(5))
        assert (await asyncio.wait_for(fut, 5))["t"] == sync["t"] == "ok"
        assert await client.aconn() is conn  # One connection for each loop.

    asyncio.run(go())
    assert len(ctl.wait_for("hello", 2)) == 2
    ctl.close()


def test_each_loop_has_its_own_connection() -> None:
    ctl = FakeControl()
    client = Client(ctl.address)

    async def get() -> Any:
        return await client.aconn()

    assert asyncio.run(get()) is not asyncio.run(get())
    ctl.close()


def test_start_and_end_of_an_op_keep_their_order_on_one_connection() -> None:
    ctl = FakeControl()
    client = Client(ctl.address)

    async def one(n: int) -> None:
        conn = await client.aconn()
        for i in range(50):
            await conn.request({"t": "start", "op": f"o{n}-{i}"})
            conn.notify({"t": "end", "op": f"o{n}-{i}"})

    async def go() -> None:
        await asyncio.gather(*(one(n) for n in range(6)))

    asyncio.run(go())
    ctl.wait_for("end", 300)
    ctl.close()
    ids = [f["id"] for f in ctl.frames]
    assert ids == sorted(ids) and len(set(ids)) == 601  # One connection, hello included.
    seen: set[str] = set()
    for frame in ctl.frames[1:]:
        if frame["t"] == "start":
            seen.add(frame["op"])
        else:
            assert frame["op"] in seen  # No end before its start.


def test_open_fails_fast_and_backs_off_when_the_server_is_down() -> None:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    client = Client(f"127.0.0.1:{port}")

    async def go() -> None:
        for _ in range(3):
            with pytest.raises(OSError):
                await client.aconn()
        assert client._aretry_at > time.monotonic()  # Later calls skip the connect.

    asyncio.run(go())


def test_pending_request_fails_when_the_server_hangs_up(stubs: list[Stub]) -> None:
    client = Client(started(stubs, hang_up).address)

    async def go() -> None:
        conn = await client.aconn()
        with pytest.raises(ConnectionError):
            await asyncio.wait_for(conn.request({"t": "start", "op": "a"}), 5)
        conn.notify({"t": "end", "op": "a"})  # Never raises on a closed connection.
        assert conn.closed

    asyncio.run(go())


def test_write_buffer_is_bounded_when_the_server_stops_reading(stubs: list[Stub]) -> None:
    client = Client(started(stubs, read=False).address)
    blob = {"t": "end", "op": "a", "pad": "x" * (256 * 1024)}

    async def go() -> None:
        conn = await client.aconn()
        for _ in range(200):  # Far past the kernel buffers and the 1 MiB bound.
            conn.notify(blob)
            if conn.closed:
                break
        assert conn.closed
        assert conn._transport is not None
        assert conn._transport.get_write_buffer_size() <= MAX_WRITE_BUFFER_BYTES + 512 * 1024
        with pytest.raises(OSError):
            conn.request({"t": "start", "op": "a"})

    asyncio.run(go())


def test_text_outside_ascii_is_sent_as_utf8() -> None:
    """Regression: each letter was a 6-byte escape, and the engine refused the 9 MiB line."""
    text = "\u0436" * (3 * 1024 * 1024 // 2)
    line = encode_frame(1, {"t": "start", "text": text})
    assert len(line) < 4 * 1024 * 1024 and json.loads(line)["text"] == text
    assert json.loads(encode_frame(1, {"text": "a\ud800b"}))["text"] == "a?b"


def test_a_small_frame_is_not_held_back() -> None:
    client = Client(FakeControl().address)
    client.connect()
    assert client._sock is not None
    assert client._sock.getsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY) != 0


def test_one_large_frame_does_not_abort_the_connection() -> None:
    """Regression: a body over 1 MiB closed the connection, so every open op became a crash."""
    client = Client(FakeControl().address)

    async def go() -> None:
        conn = await client.aconn()
        frames = [{"t": "start", "op": o, "pad": "x" * (4 * 1024 * 1024)} for o in ("a", "b")]
        waits = [conn.request(frame) for frame in frames]
        assert conn._transport is not None and conn._transport.get_write_buffer_size() > 0
        await conn.flushed()
        assert conn._transport.get_write_buffer_size() == 0
        assert [(await asyncio.wait_for(w, 5))["t"] for w in waits] == ["ok", "ok"]
        assert not conn.closed

    asyncio.run(go())


def test_a_late_reply_after_a_timeout_is_ignored(stubs: list[Stub]) -> None:
    release = threading.Event()

    def handler(frame: dict[str, Any], conn: socket.socket) -> None:
        release.wait(5)
        reply(conn, {"id": frame["id"], "t": "ok"})

    client = Client(started(stubs, handler).address)

    async def go() -> None:
        conn = await client.aconn()
        with pytest.raises(TimeoutError):
            async with asyncio.timeout(0.05):
                await conn.request({"t": "start", "op": "a"})
        release.set()
        await asyncio.sleep(0.1)  # The reply lands on a cancelled future without an error.
        assert not conn.closed and conn._pending == {}

    asyncio.run(go())


def test_an_idle_connection_survives_the_socket_timeout(
    stubs: list[Stub], monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(client_mod, "SEND_TIMEOUT_S", 0.05)
    client = Client(started(stubs, lambda f, c: reply(c, {"id": f["id"], "t": "ok"})).address)
    client.connect()
    time.sleep(0.3)  # Several receive timeouts pass with nothing to read.
    assert client.request({"t": "start", "op": "a"}).result(5)["t"] == "ok"


def test_op_seeds_its_prng_only_when_a_value_runs_out() -> None:
    op = Op("0123456789abcdef", {"rand": [0.5]}, "t")
    assert op.next_rand(0.1) == 0.5 and op._prng_cache is None
    fallback = op.next_rand(0.1)
    assert op._prng_cache is not None
    again = Op("0123456789abcdef", {}, "t").next_rand(0.1)
    assert fallback == again  # The same op id gives the same sequence.


def ok_app(request: Any) -> Any:
    from starlette.responses import PlainTextResponse

    return PlainTextResponse("fine")


def use_address(monkeypatch: pytest.MonkeyPatch, address: str) -> None:
    import reproit

    monkeypatch.setenv("REPROIT_CONTROL", address)
    monkeypatch.setattr(reproit, "_client", None)


def test_middleware_sends_start_and_end_on_the_same_connection(
    stubs: list[Stub], monkeypatch: pytest.MonkeyPatch
) -> None:
    seen: list[tuple[str, int]] = []

    def handler(frame: dict[str, Any], conn: socket.socket) -> None:
        seen.append((frame["t"], id(conn)))
        reply(conn, {"id": frame["id"], "t": "ok"})

    use_address(monkeypatch, started(stubs, handler).address)
    for _ in range(3):
        assert call(make_app(ok_app)).status_code == 200
    deadline = time.monotonic() + 5
    while len(seen) < 6 and time.monotonic() < deadline:
        time.sleep(0.01)
    assert [kind for kind, _ in seen].count("end") == 3
    by_conn: dict[int, list[str]] = {}
    for kind, conn_id in seen:
        by_conn.setdefault(conn_id, []).append(kind)
    assert all(kinds == ["start", "end"] for kinds in by_conn.values())


def test_middleware_fails_open_when_the_server_is_down(monkeypatch: pytest.MonkeyPatch) -> None:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        use_address(monkeypatch, f"127.0.0.1:{s.getsockname()[1]}")
    began = time.monotonic()
    for _ in range(5):
        assert call(make_app(ok_app)).status_code == 200
    assert time.monotonic() - began < 5


def test_middleware_fails_open_when_the_server_hangs_up_mid_request(
    stubs: list[Stub], monkeypatch: pytest.MonkeyPatch
) -> None:
    use_address(monkeypatch, started(stubs, hang_up).address)
    resp = call(make_app(ok_app))
    assert (resp.status_code, resp.text) == (200, "fine")


def test_replay_start_waits_for_the_ticks_reply(
    stubs: list[Stub], monkeypatch: pytest.MonkeyPatch
) -> None:
    def handler(frame: dict[str, Any], conn: socket.socket) -> None:
        time.sleep(0.4)  # Slower than any fail-open timeout would be.
        reply(conn, {"id": frame["id"], "t": "ticks", "ticks": {}})

    use_address(monkeypatch, started(stubs, handler, mode="replay").address)
    began = time.monotonic()
    resp = call(make_app(ok_app), headers={"x-reproit-op": "abc123"})
    assert resp.status_code == 200 and time.monotonic() - began >= 0.4


def test_replay_without_a_server_refuses_with_500(monkeypatch: pytest.MonkeyPatch) -> None:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        use_address(monkeypatch, f"127.0.0.1:{s.getsockname()[1]}")
    monkeypatch.setenv("REPROIT_MODE", "replay")
    assert call(make_app(ok_app), headers={"x-reproit-op": "abc123"}).status_code == 500
