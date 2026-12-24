from __future__ import annotations

import asyncio
import datetime
import http.server
import random
import sys
import threading
import time
import urllib.request
import uuid
from typing import Any

import httpx
import pytest
from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import JSONResponse, Response
from starlette.routing import Route

import reproit
from fake_control import FakeControl
from reproit._client import VERSION

OP = "0123456789abcdef"


def make_app(handler: Any, path: str = "/x") -> Any:
    app = Starlette(routes=[Route(path, handler, methods=["GET", "POST"])])
    app.add_middleware(reproit.ReproItMiddleware)
    return app


def call(
    app: Any, method: str = "GET", url: str = "/x", *, loop_factory: Any = None, **kw: Any
) -> httpx.Response:
    async def run() -> httpx.Response:
        transport = httpx.ASGITransport(app=app, raise_app_exceptions=False)
        async with httpx.AsyncClient(transport=transport, base_url="http://t") as client:
            return await client.request(method, url, **kw)

    return asyncio.run(run(), loop_factory=loop_factory)


def boom(request: Request) -> Response:
    raise ValueError("bad price")


def test_hello_and_failed_request_frames(ctl: FakeControl) -> None:
    resp = call(make_app(boom), "POST", "/x?a=1", content=b"hi", headers={"x-k": "v"})
    assert resp.status_code == 500
    hello = ctl.wait_for("hello")[0]
    assert (hello["sdk"], hello["version"]) == ("python", VERSION)
    start = ctl.wait_for("start")[0]
    assert len(start["op"]) == 16 and start["op"] == start["op"].lower()
    assert start["req"]["method"] == "POST" and start["req"]["target"] == "/x?a=1"
    assert start["req"]["body"] == {"text": "hi"}
    assert ["x-k", "v"] in start["req"]["headers"]
    end = ctl.wait_for("end")[0]
    assert end["op"] == start["op"]
    assert end["outcome"]["status"] == 500
    error = end["outcome"]["error"]
    assert (error["kind"], error["message"]) == ("ValueError", "bad price")
    assert error["frame"].startswith("tests/test_shim.py:")
    assert [f["id"] for f in ctl.frames] == sorted({f["id"] for f in ctl.frames})


@pytest.mark.skipif(sys.platform == "win32", reason="uvloop has no Windows build")
def test_a_request_is_recorded_on_uvloop(ctl: FakeControl) -> None:
    """The transports of uvloop are no `asyncio.Transport`, and they must be recorded too."""
    import uvloop

    assert call(make_app(boom), loop_factory=uvloop.new_event_loop).status_code == 500
    assert ctl.wait_for("end")[0]["outcome"]["status"] == 500


def test_binary_body_is_base64_and_app_gets_same_bytes(ctl: FakeControl) -> None:
    async def echo(request: Request) -> Response:
        return Response(await request.body())

    resp = call(make_app(echo), "POST", content=b"\xff\xfe")
    assert resp.content == b"\xff\xfe"
    assert ctl.wait_for("start")[0]["req"]["body"] == {"b64": "//4="}
    assert ctl.wait_for("end")[0]["outcome"] == {"status": 200, "error": None}


def read_all(request: Request) -> JSONResponse:
    stamp = time.time()
    now = datetime.datetime.now()
    return JSONResponse(
        {
            "t": stamp,
            "ns": time.time_ns(),
            "now": now.timestamp(),
            "rand": random.random(),
            "int": random.randint(0, 1000),
            "uuid": str(uuid.uuid4()),
            "env": reproit.env("HOME_X"),
        }
    )


def test_record_collects_ticks(ctl: FakeControl, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("HOME_X", "real")
    seen = call(make_app(read_all)).json()
    ticks = ctl.wait_for("end")[0]["ticks"]
    assert ticks["clock"][0] / 1000 == pytest.approx(seen["t"], abs=0.5)
    assert len(ticks["clock"]) == 3
    assert ticks["rand"][0] == seen["rand"] and len(ticks["rand"]) >= 2
    assert ticks["uuid"] == [seen["uuid"]]
    assert ticks["env"] == {"HOME_X": "real"}


def replay_ctl(ctl: FakeControl, ticks: dict[str, Any]) -> dict[str, str]:
    ctl.mode, ctl.ticks = "replay", ticks
    return {"x-reproit-op": OP}


def test_replay_serves_ticks_in_order(ctl: FakeControl) -> None:
    ticks = {
        "clock": [1_765_800_000_000.5, 1_765_800_001_000.0, 1_765_800_002_000.0],
        "rand": [0.25, 0.5],
        "uuid": ["11111111-2222-4333-8444-555555555555"],
        "env": {"HOME_X": "recorded", "GONE": None},
    }
    headers = replay_ctl(ctl, ticks)
    seen = call(make_app(read_all), headers=headers).json()
    assert ctl.wait_for("start")[0]["op"] == OP
    assert seen["t"] == 1_765_800_000.0005
    assert seen["ns"] == 1_765_800_002_000_000_000
    assert seen["now"] == 1_765_800_001.0
    assert seen["rand"] == 0.25
    assert seen["uuid"] == "11111111-2222-4333-8444-555555555555"
    assert seen["env"] == "recorded"
    assert ctl.wait_for("end")[0]["ticks"] == {}


def test_replay_exhaustion_rules(ctl: FakeControl, monkeypatch: pytest.MonkeyPatch) -> None:
    headers = replay_ctl(ctl, {"clock": [5000.0]})
    monkeypatch.setenv("HOME_X", "real")

    first = call(make_app(read_all), headers=headers).json()
    second = call(make_app(read_all), headers=headers).json()
    assert (first["t"], first["now"], first["ns"]) == (5.0, 5.0, 5_000_000_000)  # last repeats
    assert first == second  # PRNG seeded with the op id
    assert uuid.UUID(first["uuid"]).version == 4
    assert first["env"] == "real"


def test_replay_fails_closed(ctl: FakeControl) -> None:
    replay_ctl(ctl, {})
    assert call(make_app(lambda r: Response("ok"))).status_code == 500  # no op header
    ctl.garbage = True
    resp = call(make_app(lambda r: Response("ok")), headers={"x-reproit-op": OP})
    assert resp.status_code == 500  # no ticks reply


class _Echo(http.server.BaseHTTPRequestHandler):
    seen: list[str | None] = []
    traces: list[tuple[str | None, str | None]] = []

    def do_GET(self) -> None:
        _Echo.seen.append(self.headers.get("x-reproit-op"))
        _Echo.traces.append(
            (self.headers.get("x-reproit-trace"), self.headers.get("x-reproit-parent"))
        )
        self.send_response(200)
        self.send_header("content-length", "2")
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, *args: Any) -> None:
        pass


def echo_server() -> http.server.HTTPServer:
    """Start an `_Echo` server on a free loopback port."""
    srv = http.server.HTTPServer(("127.0.0.1", 0), _Echo)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def test_outbound_header_and_sql_tag_inside_op_only(ctl: FakeControl) -> None:
    srv = echo_server()
    url = f"http://127.0.0.1:{srv.server_port}/"
    _Echo.seen = []

    tagged: list[str] = []

    async def handler(request: Request) -> Response:
        tagged.append(reproit.tag_sql("SELECT 1"))
        urllib.request.urlopen(url).read()
        async with httpx.AsyncClient(trust_env=False) as client:
            await client.get(url)
        with httpx.Client(trust_env=False) as client:
            client.get(url)
        return Response("ok")

    call(make_app(handler))
    op = ctl.wait_for("start")[0]["op"]
    assert _Echo.seen == [op, op, op]
    assert tagged == [f"/*reproit:{op}*/ SELECT 1"] and reproit.tag_sql("SELECT 1") == "SELECT 1"
    _Echo.seen = []
    urllib.request.urlopen(url).read()
    assert _Echo.seen == [None]
    srv.shutdown()


def test_fail_open_without_server_and_passthrough_when_unset(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("REPROIT_CONTROL", "127.0.0.1:1")
    monkeypatch.setattr(reproit, "_client", None)
    assert call(make_app(lambda r: Response("ok"))).text == "ok"
    assert call(make_app(boom)).status_code == 500
    monkeypatch.delenv("REPROIT_CONTROL")
    monkeypatch.setattr(reproit, "_client", None)
    assert call(make_app(lambda r: Response("ok"))).text == "ok"
    assert reproit.get_client() is None


def test_fail_open_on_garbage_reply(ctl: FakeControl) -> None:
    ctl.garbage = True
    begin = time.monotonic()
    assert call(make_app(lambda r: Response("ok"))).text == "ok"
    assert time.monotonic() - begin < 1.5


def test_concurrent_ops_keep_separate_context(ctl: FakeControl) -> None:
    async def handler(request: Request) -> JSONResponse:
        await asyncio.sleep(0.05)
        op = reproit.current()
        assert op is not None
        return JSONResponse({"op": op.id, "rand": random.random()})

    async def run() -> list[httpx.Response]:
        transport = httpx.ASGITransport(app=make_app(handler))
        async with httpx.AsyncClient(transport=transport, base_url="http://t") as client:
            return await asyncio.gather(*(client.get("/x") for _ in range(5)))

    seen = {r.json()["op"]: r.json()["rand"] for r in asyncio.run(run())}
    starts = {f["op"] for f in ctl.wait_for("start", 5)}
    ends = {f["op"]: f["ticks"]["rand"] for f in ctl.wait_for("end", 5)}
    assert set(seen) == starts == set(ends)
    assert all(ends[op] == [rand] for op, rand in seen.items())


def test_run_op_record(ctl: FakeControl) -> None:
    assert reproit.run_op("charge", {"n": 1}, lambda p: p["n"] + 1) == 2
    start = ctl.wait_for("start")[0]
    body = {"text": '{"n": 1}'}
    assert start["req"] == {"method": "JOB", "target": "/charge", "headers": [], "body": body}
    assert len(start["trace"]) == 32 and "parent" not in start
    end = ctl.wait_for("end")[0]
    assert end["op"] == start["op"] and end["outcome"] == {"status": 200, "error": None}

    async def fail(payload: Any) -> None:
        raise ValueError("bad total")

    with pytest.raises(ValueError, match="bad total"):
        asyncio.run(reproit.run_op_async("charge", [1], fail))
    outcome = ctl.wait_for("end", 2)[1]["outcome"]
    assert outcome["status"] == 500 and outcome["error"]["kind"] == "ValueError"
    assert outcome["error"]["frame"].startswith("tests/test_shim.py:")
    assert reproit.run_op("charge", object(), lambda p: 5) == 5  # not JSON: runs plain
    assert len(ctl.wait_for("start")) == 2


def test_run_op_replay(ctl: FakeControl, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(reproit._job, "_replay_claim", threading.Lock())
    monkeypatch.setenv("REPROIT_REPLAY_JOB", "charge")
    monkeypatch.setenv("REPROIT_REPLAY_OP", OP)
    replay_ctl(ctl, {"rand": [0.25]})
    ctl.payload = {"text": '{"n": 41}'}

    async def job(payload: Any) -> tuple[int, float]:
        return payload["n"], random.random()

    assert asyncio.run(reproit.run_op_async("charge", {"n": 0}, job)) == (41, 0.25)
    assert reproit.run_op("charge", {"n": 0}, lambda p: p["n"]) == 0  # the first call only
    assert reproit.run_op("other", {"n": 2}, lambda p: p["n"]) == 2
    assert [f["op"] for f in ctl.wait_for("start")] == [OP]
    end = ctl.wait_for("end")[0]
    response = {"status": 200, "headers": [], "body": {"text": "[41, 0.25]"}}
    assert end["outcome"] == {"status": 200, "error": None, "response": response}
    assert end["ticks"] == {}


def test_capture_now_marks_a_2xx_request(ctl: FakeControl) -> None:
    def handler(request: Request) -> Response:
        reproit.capture_now("x" * 1001)
        reproit.capture_now("second")
        return Response("ok")

    reproit.capture_now("outside an op does nothing")
    assert call(make_app(handler)).status_code == 200
    outcome = ctl.wait_for("end")[0]["outcome"]
    assert outcome == {"status": 200, "error": None, "capture_reason": "x" * 1000}


def test_assert_invariant_and_unreachable(ctl: FakeControl) -> None:
    reproit.assert_invariant(False, "outside an op does nothing")
    reproit.unreachable("outside an op does nothing")
    checks = [
        lambda: reproit.assert_invariant(1, "holds"),
        lambda: reproit.assert_invariant(0, "negative balance"),
        lambda: reproit.unreachable("unknown state"),
    ]
    for check in checks:

        def handler(request: Request, check: Any = check) -> Response:
            check()
            return Response("ok")

        assert call(make_app(handler)).status_code == 200
    outcomes = [end["outcome"] for end in ctl.wait_for("end", 3)]
    assert [o.get("capture_reason") for o in outcomes] == [
        None,
        "negative balance",
        "unknown state",
    ]
    assert [o["status"] for o in outcomes] == [200, 200, 200]


def test_trace_headers_in_and_out(ctl: FakeControl, monkeypatch: pytest.MonkeyPatch) -> None:
    srv = echo_server()
    port = srv.server_port
    # No port matches any port. The 127.0.0.1 entry has another port, so that host is external.
    monkeypatch.setenv("REPROIT_INTERNAL_HOSTS", f"other:{port}, LOCALHOST, 127.0.0.1:1, x.test:80")
    _Echo.traces = []

    async def handler(request: Request) -> Response:
        for host in ("localhost", "127.0.0.1"):
            urllib.request.urlopen(f"http://{host}:{port}/").read()
            async with httpx.AsyncClient(trust_env=False) as client:
                await client.get(f"http://{host}:{port}/")
        # Through a proxy the target host is in the absolute URL, and port 80 is implied.
        proxy = urllib.request.ProxyHandler({"http": f"http://127.0.0.1:{port}"})
        urllib.request.build_opener(proxy).open("http://x.test/").read()
        reproit.run_op("child", {}, lambda p: None)
        return Response("ok")

    trace = "a" * 32
    headers = {"x-reproit-trace": trace, "x-reproit-parent": "upstream_op"}
    call(make_app(handler), headers=headers)
    start, child = ctl.wait_for("start", 2)
    assert (start["trace"], start["parent"]) == (trace, "upstream_op")
    assert (child["trace"], child["parent"]) == (trace, start["op"])
    internal = (trace, start["op"])
    assert _Echo.traces == [internal] * 2 + [(None, None)] * 2 + [internal]
    call(make_app(handler), headers={"x-reproit-trace": "not valid!"})
    again = ctl.wait_for("start", 3)[2]
    assert len(again["trace"]) == 32 and again["trace"] != trace and "parent" not in again
    srv.shutdown()


def test_isinstance_holds_for_patched_datetime_class(ctl: FakeControl) -> None:
    # Code that binds `datetime` after install() (python-jose does) checks
    # `isinstance(value, datetime)`. The op clock and C libraries make real datetimes, so the
    # check must accept them. Else JWT claims are not encoded, and a 201 turns into a 500.
    real = type(datetime.datetime.min)

    def check(request: Request) -> JSONResponse:
        patched = datetime.datetime
        exp = patched.now(datetime.UTC) + datetime.timedelta(minutes=5)
        return JSONResponse(
            {
                "now": isinstance(exp, patched),
                "real": isinstance(real(2026, 1, 1), patched),
                "sub": issubclass(real, patched),
                "date": isinstance(datetime.date(2026, 1, 1), patched),
            }
        )

    assert real is datetime.datetime  # install() patches the class and does not replace it.
    seen = call(make_app(check)).json()
    assert seen == {"now": True, "real": True, "sub": True, "date": False}
    assert len(ctl.wait_for("end")[0]["ticks"]["clock"]) == 1  # `now` read the op clock.


def test_verify_auth_record_stores_claims_not_token(ctl: FakeControl) -> None:
    def handler(request: Request) -> JSONResponse:
        def bad(token: str) -> dict[str, Any]:
            raise ValueError("expired")

        claims = reproit.verify_auth("secret-jwt", lambda t: {"sub": "u1", "exp": 5})
        with pytest.raises(ValueError, match="expired"):
            reproit.verify_auth("secret-jwt", bad)
        return JSONResponse(claims)

    assert call(make_app(handler)).json() == {"sub": "u1", "exp": 5}
    end = ctl.wait_for("end")[0]
    assert end["ticks"]["auth"] == [{"sub": "u1", "exp": 5}, None]
    assert "secret-jwt" not in str(end)


def test_verify_auth_replay_never_verifies(ctl: FakeControl) -> None:
    def verify(token: str) -> dict[str, Any]:
        raise AssertionError("verify must not run on replay")

    def handler(request: Request) -> JSONResponse:
        out = [reproit.verify_auth("t", verify)]
        for _ in range(2):  # a recorded failure, then an exhausted list
            with pytest.raises(reproit.AuthReplayError) as err:
                reproit.verify_auth("t", verify)
            out.append(str(err.value))
        return JSONResponse(out)

    headers = replay_ctl(ctl, {"auth": [{"sub": "u1"}, None]})
    seen = call(make_app(handler), headers=headers).json()
    assert seen[0] == {"sub": "u1"} and "failed" in seen[1] and "left" in seen[2]


def test_verify_auth_outside_op_calls_verify() -> None:
    assert reproit.verify_auth("a", lambda t: t + "!") == "a!"


def test_record_value_sends_values_in_end_frame_in_read_order(ctl: FakeControl) -> None:
    flags = iter([{"beta": True}, {"beta": False}])

    def handler(request: Request) -> JSONResponse:
        first = reproit.record_value("flags", lambda: next(flags))
        reproit.record_value("user", lambda: "ada")
        second = reproit.record_value("flags", lambda: next(flags))
        return JSONResponse([first, second])

    assert call(make_app(handler)).json() == [{"beta": True}, {"beta": False}]
    ticks = ctl.wait_for("end")[0]["ticks"]
    assert ticks["values"] == {"flags": [{"beta": True}, {"beta": False}], "user": ["ada"]}
    assert not [f for f in ctl.frames if f["t"] not in ("hello", "start", "end")]


def test_end_frame_has_no_values_key_without_reads(ctl: FakeControl) -> None:
    call(make_app(lambda request: Response("ok")))
    assert "values" not in ctl.wait_for("end")[0]["ticks"]


def test_record_value_replay_serves_then_falls_back(ctl: FakeControl) -> None:
    def live() -> str:
        return "live"

    def handler(request: Request) -> JSONResponse:
        reads = [reproit.record_value("cache", live) for _ in range(3)]
        return JSONResponse([*reads, reproit.record_value("other", live)])

    headers = replay_ctl(ctl, {"values": {"cache": [None, "ada"]}})
    assert call(make_app(handler), headers=headers).json() == [None, "ada", "live", "live"]
    assert ctl.wait_for("end")[0]["ticks"] == {}


def test_record_value_outside_op_only_calls_fn(ctl: FakeControl) -> None:
    assert reproit.record_value("flags", lambda: 7) == 7
    assert [f["t"] for f in ctl.frames] == []


def test_record_value_non_serializable_records_null(ctl: FakeControl) -> None:
    marker = object()

    def handler(request: Request) -> JSONResponse:
        seen = [reproit.record_value("v", lambda: marker), reproit.record_value("v", lambda: 1)]
        seen.append(reproit.record_value("v", lambda: float("nan")))
        return JSONResponse([seen[0] is marker, seen[1]])

    assert call(make_app(handler)).json() == [True, 1]
    assert ctl.wait_for("end")[0]["ticks"]["values"] == {"v": [None, 1, None]}


def test_record_value_bad_name_is_never_recorded(ctl: FakeControl) -> None:
    bad = ["", "x" * 257, "a\nb", "a\x00b", "\ud800"]

    def handler(request: Request) -> JSONResponse:
        out = [reproit.record_value(name, lambda: "live") for name in bad]
        return JSONResponse([*out, reproit.record_value("x" * 256, lambda: "ok")])

    assert call(make_app(handler)).json() == ["live"] * len(bad) + ["ok"]
    assert ctl.wait_for("end")[0]["ticks"]["values"] == {"x" * 256: ["ok"]}

    ctl.frames.clear()
    headers = replay_ctl(ctl, {"values": {"a\nb": ["recorded"]}})
    assert call(make_app(handler), headers=headers).json()[2] == "live"
