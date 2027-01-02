"""The circuit breaker: an engine that says hello and then hangs costs one budget, not one for
each request."""

from __future__ import annotations

import asyncio
import importlib
import json
import socket
import threading
import time
from collections.abc import Callable, Iterator
from concurrent.futures import ThreadPoolExecutor
from typing import Any

import httpx
import pytest

import reproit
from reproit import _breaker
from reproit._client import Client
from test_client import ok_app, use_address
from test_shim import make_app
from test_wsgi import wsgi_call

client_mod = importlib.import_module("reproit._client")
BUDGET_S, COOLDOWN_S = 0.3, 0.8
FAST_S = 0.15  # Far under the budget, with room for a loaded machine.


class Engine:
    """Answers `hello`, and any other frame only while `awake`."""

    def __init__(self, mode: str = "record") -> None:
        self.mode, self.awake = mode, True
        self.grant = False  # Puts `no_wait` on the reply to `start`.
        self.delay_s = 0.0  # Before the reply to `start`.
        self.frames: list[dict[str, Any]] = []
        self.hellos = 0
        self._srv = socket.create_server(("127.0.0.1", 0))
        self.address = f"127.0.0.1:{self._srv.getsockname()[1]}"
        threading.Thread(target=self._accept, daemon=True).start()

    def close(self) -> None:
        self._srv.close()

    def _accept(self) -> None:
        while True:
            try:
                conn, _ = self._srv.accept()
            except OSError:
                return
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _serve(self, conn: socket.socket) -> None:
        try:
            for line in conn.makefile("rb"):
                frame = json.loads(line)
                reply = {"id": frame["id"], "t": "ok"}
                if frame["t"] == "hello":
                    self.hellos += 1
                    reply = {**reply, "t": "hello", "mode": self.mode}
                else:
                    self.frames.append(frame)
                    if not self.awake:
                        continue
                    if frame["t"] == "start":
                        time.sleep(self.delay_s)
                        if self.grant:
                            reply["no_wait"] = True
                        if self.mode == "replay":
                            reply = {**reply, "t": "ticks", "ticks": {}}  # type: ignore[dict-item]
                conn.sendall(json.dumps(reply).encode() + b"\n")
        except OSError:
            pass

    def ops(self, kind: str) -> list[str]:
        return [f["op"] for f in list(self.frames) if f["t"] == kind]

    def wait_all_ended(self) -> None:
        until = time.monotonic() + 5
        while sorted(self.ops("start")) != sorted(self.ops("end")):
            assert time.monotonic() < until, (self.ops("start"), self.ops("end"))
            time.sleep(0.01)


@pytest.fixture
def engine(monkeypatch: pytest.MonkeyPatch) -> Iterator[Engine]:
    monkeypatch.setattr(client_mod, "RECORD_START_TIMEOUT_S", BUDGET_S)
    monkeypatch.setattr(client_mod, "CONNECT_TIMEOUT_S", BUDGET_S)
    monkeypatch.setattr(_breaker, "COOLDOWN_S", COOLDOWN_S)
    engine = Engine()
    use_address(monkeypatch, engine.address)
    yield engine
    engine.close()


def timed(run: Callable[[], Any]) -> float:
    began = time.monotonic()
    assert run() == "fine"
    return time.monotonic() - began


class Entry:
    """Sends requests or jobs through one entry point. Each must give "fine"."""

    def one(self) -> float:
        raise NotImplementedError

    def many(self, count: int) -> list[float]:
        with ThreadPoolExecutor(count) as pool:
            return [f.result() for f in [pool.submit(self.one) for _ in range(count)]]

    def close(self) -> None:
        pass


class Asgi(Entry):
    """All requests on one running loop, as a server has it."""

    def __init__(self) -> None:
        self.loop = asyncio.new_event_loop()
        threading.Thread(target=self.loop.run_forever, daemon=True).start()
        self.app = make_app(ok_app)

    async def _get(self) -> float:
        began = time.monotonic()
        transport = httpx.ASGITransport(app=self.app)
        async with httpx.AsyncClient(transport=transport, base_url="http://t") as http:
            assert (await http.get("/x")).text == "fine"
        return time.monotonic() - began

    def many(self, count: int) -> list[float]:
        async def run() -> list[float]:
            return await asyncio.gather(*(self._get() for _ in range(count)))

        return asyncio.run_coroutine_threadsafe(run(), self.loop).result(30)

    def one(self) -> float:
        return self.many(1)[0]

    def close(self) -> None:
        self.loop.call_soon_threadsafe(self.loop.stop)


class Wsgi(Entry):
    def one(self) -> float:
        def app(environ: Any, start_response: Any) -> list[bytes]:
            start_response("200 OK", [])
            return [b"fine"]

        return timed(lambda: wsgi_call(reproit.ReproItWsgiMiddleware(app))[1].decode())


class Job(Entry):
    def one(self) -> float:
        return timed(lambda: reproit.wrap_job("j", lambda: "fine")())


class AsyncJob(Entry):
    def one(self) -> float:
        async def work(payload: Any) -> str:
            return "fine"

        return timed(lambda: asyncio.run(reproit.run_op_async("j", None, work)))


@pytest.mark.parametrize("kind", [Asgi, Wsgi, Job, AsyncJob])
def test_a_hung_engine_costs_one_budget_and_recording_resumes(
    engine: Engine, kind: Callable[[], Entry]
) -> None:
    entry = kind()
    try:
        entry.one()  # Connects, and imports what the first request needs.
        engine.wait_all_ended()
        engine.awake = False
        tripped = time.monotonic()
        assert BUDGET_S <= entry.one() < BUDGET_S * 2
        assert max(entry.one() for _ in range(5)) < FAST_S
        assert len(engine.ops("start")) == 2

        time.sleep(max(tripped + BUDGET_S + COOLDOWN_S + 0.1 - time.monotonic(), 0))
        took = sorted(entry.many(6))  # One of them is the probe.
        assert BUDGET_S <= took[-1] < BUDGET_S * 2 and took[-2] < BUDGET_S
        assert len(engine.ops("start")) == 3
        assert entry.one() < FAST_S  # The probe failed, so the breaker is open again.

        engine.awake = True
        time.sleep(COOLDOWN_S + 0.1)
        for _ in range(3):
            assert entry.one() < FAST_S
        assert len(engine.ops("start")) == 6
        engine.wait_all_ended()  # Also the ops whose `start` had no reply.
        abandoned = [f["outcome"]["status"] for f in engine.frames if f["t"] == "end"]
        assert abandoned.count(499) == 2
        assert engine.hellos == 1  # The engine reads a closed connection as a crash.
    finally:
        entry.close()


@pytest.mark.parametrize("kind", [Asgi, Wsgi, Job, AsyncJob])
def test_an_engine_that_never_says_hello_costs_one_budget(
    engine: Engine, monkeypatch: pytest.MonkeyPatch, kind: Callable[[], Entry]
) -> None:
    monkeypatch.setattr(client_mod, "RETRY_AFTER_S", 0.0)  # Only the breaker can stop the waits.
    silent = socket.create_server(("127.0.0.1", 0))
    use_address(monkeypatch, f"127.0.0.1:{silent.getsockname()[1]}")
    entry = kind()
    try:
        assert entry.one() >= BUDGET_S
        assert max(entry.one() for _ in range(5)) < FAST_S
    finally:
        entry.close()
        silent.close()


def test_a_refused_connection_does_not_open_the_breaker(
    engine: Engine, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(client_mod, "RETRY_AFTER_S", 0.05)
    client = Client(engine.address)
    client._addr = ("127.0.0.1", 1)
    for connect in (client.connect, lambda: asyncio.run(client.aconn())):
        with pytest.raises(OSError):
            connect()
    assert client.breaker._until == 0
    client._addr = Client(engine.address)._addr
    time.sleep(0.1)  # The present short retry rule.
    assert client.connect() == "record"


def test_replay_waits_for_each_request_and_never_skips(
    engine: Engine, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(client_mod, "REPLAY_START_TIMEOUT_S", 0.2)
    engine.mode, engine.awake = "replay", False
    app = make_app(ok_app)

    async def get() -> int:
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport, base_url="http://t") as http:
            return (await http.get("/x", headers={"x-reproit-op": "abc"})).status_code

    wsgi = reproit.ReproItWsgiMiddleware(lambda environ, start_response: [b"live"])
    for _ in range(2):
        for run in (
            lambda: asyncio.run(get()) == 500,
            lambda: wsgi_call(wsgi, reproit_op="abc", x_reproit_op="abc")[0].startswith("500"),
        ):
            began = time.monotonic()
            assert run() and time.monotonic() - began >= 0.2
    assert engine.ops("start") == ["abc"] * 4
    assert engine.ops("end") == []  # An `end` would give the replay a verdict.
    engine.awake = True
    assert asyncio.run(get()) == 200


def test_requests_that_the_app_cancels_early_still_open_the_breaker(engine: Engine) -> None:
    """A server timeout below the budget must not make each request pay for the hung engine."""
    engine.awake = False
    client = reproit.get_client()
    assert client is not None

    async def main() -> None:
        app, scope = make_app(ok_app), {"type": "http", "method": "GET", "path": "/x"}
        scope |= {"headers": [], "query_string": b""}

        async def receive() -> dict[str, Any]:
            return {"type": "http.request", "body": b""}

        async def send(message: Any) -> None:
            pass

        with pytest.raises(TimeoutError):
            async with asyncio.timeout(0.05):
                await app(scope, receive, send)
        assert client.breaker._until == 0
        await asyncio.sleep(BUDGET_S)
        assert client.breaker._until > 0
        began = time.monotonic()
        await app(scope, receive, send)
        assert time.monotonic() - began < FAST_S

    asyncio.run(main())
    engine.wait_all_ended()


def test_one_thread_gets_the_probe(monkeypatch: pytest.MonkeyPatch) -> None:
    breaker = _breaker.Breaker()
    assert breaker.admit()
    for _ in range(50):
        monkeypatch.setattr(_breaker, "COOLDOWN_S", 0.0)
        breaker.trip()
        monkeypatch.setattr(_breaker, "COOLDOWN_S", 60.0)
        gate = threading.Barrier(8)

        def ask(gate: threading.Barrier = gate) -> bool:
            gate.wait()
            return breaker.admit()

        with ThreadPoolExecutor(8) as pool:
            asked = [f.result() for f in [pool.submit(ask) for _ in range(8)]]
        assert asked.count(True) == 1
    breaker.close()
    assert breaker.admit()
