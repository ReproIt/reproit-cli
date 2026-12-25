"""Host values and exceptions that break a serializer must reach the app as without the SDK."""

# ruff: noqa: F811  (the `cloud` fixture of test_lambda is imported and then named)
from __future__ import annotations

import http.client
import json
import threading
from collections.abc import Callable
from pathlib import Path
from typing import Any

import pytest
from starlette.requests import Request
from starlette.responses import Response

import reproit
from fake_cloud import FakeCloud
from fake_control import FakeControl
from hostile import BUILDERS, CASES, MATRIX
from reproit._aconn import MAX_LINE_BYTES, encode_frame
from reproit._op import Op, snapshot
from test_e2e import init_project, record_stats, run_proxy
from test_lambda import boom, cloud, invoke, only  # noqa: F401
from test_shim import call, echo_server, make_app
from test_wsgi import wsgi_call

Check = Callable[[], None]


class BrokenStr(Exception):
    def __str__(self) -> str:
        raise RuntimeError("no text")


def through_asgi(check: Check) -> None:
    def handler(request: Request) -> Response:
        check()
        return Response("ok")

    response = call(make_app(handler))
    assert (response.status_code, response.text) == (200, "ok")


def through_wsgi(check: Check) -> None:
    def app(environ: Any, start_response: Any) -> list[bytes]:
        check()
        start_response("200 OK", [])
        return [b"ok"]

    assert wsgi_call(reproit.ReproItWsgiMiddleware(app)) == ("200 OK", b"ok")


def through_job(check: Check) -> None:
    assert reproit.run_op("job", None, lambda _: check()) is None


ENTRIES = [through_asgi, through_wsgi, through_job]


def read_both(value: Any, seen: list[str]) -> None:
    """The caller gets the same object from both hooks, and its later reads still work."""
    assert reproit.verify_auth("token", lambda _: value) is value
    assert reproit.record_value("state", lambda: value) is value
    assert reproit.record_value("state", lambda: "after") == "after"
    seen.append("ran")


def check_recorded(auth: list[Any], values: dict[str, Any], recorded: str) -> None:
    [claims], [state, after] = auth, values["state"]
    assert after == "after" and claims == state
    assert recorded in ("null", "json") and (recorded == "json" or claims is None)


def test_the_matrix_has_a_builder_for_each_case() -> None:
    assert MATRIX["cases"] and {name for name, _ in CASES} == set(BUILDERS)


@pytest.mark.parametrize("entry", ENTRIES)
@pytest.mark.parametrize(("name", "recorded"), CASES)
def test_a_hostile_value_reaches_the_app_and_never_breaks_the_op(
    ctl: FakeControl, name: str, recorded: str, entry: Callable[[Check], None]
) -> None:
    value, seen = BUILDERS[name](), list[str]()
    try:
        entry(lambda: read_both(value, seen))
        assert seen == ["ran"]
        [end] = ctl.wait_for("end")  # The fake engine refuses NaN and Infinity.
        assert end["outcome"]["status"] == 200
        check_recorded(end["ticks"]["auth"], end["ticks"]["values"], recorded)
        entry(lambda: None)
        assert len(ctl.wait_for("end", 2)) == 2  # The connection still works.
    finally:
        if name == "pending_async":
            value.close()


@pytest.mark.parametrize(("name", "recorded"), CASES)
def test_a_hostile_value_in_a_lambda_keeps_its_capture(
    cloud: FakeCloud, name: str, recorded: str
) -> None:
    value, seen = BUILDERS[name](), list[str]()

    def handler(event: Any, context: Any) -> Any:
        read_both(value, seen)
        raise KeyError("boom")

    try:
        with pytest.raises(KeyError, match="boom"):
            invoke(reproit.wrap_lambda(handler, cooldown_secs=0), {})
        ticks = only(cloud)["ticks"]
        # Redaction masks the claims, so only the null stays comparable.
        claims, values = ticks["auth"], ticks["values"]["state"]
        assert seen == ["ran"] and len(claims) == 1 and values[1] == "after"
        assert recorded == "json" or (claims[0] is None and values[0] is None)
    finally:
        if name == "pending_async":
            value.close()


APP = """
import os, reproit
reproit.install()
import uvicorn
from starlette.applications import Starlette
from starlette.responses import Response
from starlette.routing import Route
from hostile import BUILDERS

def hostile(request):
    name = request.path_params["name"]
    value = BUILDERS[name]()
    assert reproit.verify_auth("t", lambda _: value) is value
    assert reproit.record_value("state", lambda: value) is value
    raise ValueError(name)

app = Starlette(routes=[Route("/", lambda r: Response("ok")), Route("/v/{name}", hostile)])
app.add_middleware(reproit.ReproItMiddleware)
uvicorn.run(app, port=int(os.environ["PORT"]), log_level="critical")
"""


def test_the_real_engine_keeps_a_capture_for_each_hostile_value(tmp_path: Path) -> None:
    project, env = init_project(tmp_path, {}, APP, dedup=False)
    env["PYTHONPATH"] = str(Path(__file__).parent)

    def drive(port: int) -> None:
        for name, _ in CASES:
            connection = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
            connection.request("GET", f"/v/{name}")
            assert connection.getresponse().status == 500, name
            connection.close()

    stats = record_stats(run_proxy(project, env, drive))
    assert (stats["captures"], stats["sink_errors"], stats["crashed"]) == (len(CASES), 0, 0), stats


@pytest.mark.parametrize(
    ("value", "stored"),
    [
        ({"a": [1, 2.5, None, True, "x"]}, {"a": [1, 2.5, None, True, "x"]}),
        ({"exp": 2**64 - 1}, {"exp": 2**64 - 1}),
        (-(2**63), -(2**63)),
        (2**64, None),  # The engine would round it, and replay would give another number.
        (-(2**63) - 1, None),
        ("1" * 40, "1" * 40),
        ("a\ud800b", "a?b"),
        (float("inf"), None),
    ],
)
def test_a_snapshot_is_exact_or_null(value: Any, stored: Any) -> None:
    assert snapshot(value) == stored


@pytest.mark.parametrize(("depth", "kept"), [(100, True), (101, False)])
def test_a_snapshot_has_a_depth_limit(depth: int, kept: bool) -> None:
    value: Any = 1
    for level in range(depth):
        value = [value] if level % 2 else {"k": value}
    assert (snapshot(value) == value) is kept


def test_claims_are_copied_when_they_are_read(ctl: FakeControl) -> None:
    def job(_: Any) -> None:
        claims = reproit.verify_auth("t", lambda _: {"sub": "u1"})
        claims["sub"] = "changed later"

    reproit.run_op("job", None, job)
    assert ctl.wait_for("end")[0]["ticks"]["auth"] == [{"sub": "u1"}]


@pytest.mark.parametrize("entry", ENTRIES)
def test_an_error_with_a_broken_str_reaches_the_app(
    ctl: FakeControl, entry: Callable[[Check], None]
) -> None:
    error = BrokenStr()

    def check() -> None:
        reproit.capture_now(error)  # type: ignore[arg-type]
        raise error

    if entry is through_asgi:  # The test client turns the exception into a 500.
        assert call(make_app(lambda request: check())).status_code == 500
    else:
        with pytest.raises(BrokenStr) as caught:
            entry(check)
        assert caught.value is error
    outcome = ctl.wait_for("end")[0]["outcome"]
    assert outcome["error"]["kind"] == "BrokenStr"
    assert outcome["error"]["message"] == "<BrokenStr with a broken __str__>"
    assert outcome["error"]["frame"].startswith("tests/test_hostile_values.py:")


def test_a_job_argument_that_breaks_the_serializer_runs(ctl: FakeControl) -> None:
    class Broken(dict[str, Any]):
        def items(self) -> Any:
            raise RuntimeError("no items")

    value = Broken(a=1)
    ctl.capture = True  # The result goes through the serializer too.
    assert reproit.run_op("job", value, lambda given: given) is value
    assert ctl.wait_for("skip")[0]["reason"] == "unreadable"
    assert "response" not in ctl.wait_for("end")[0]["outcome"]


def end_of(op: Op, status: Any = 500) -> dict[str, Any]:
    error = {"kind": "E", "message": "m", "frame": None}
    frame: dict[str, Any] = json.loads(encode_frame(1, op.end_frame(status, error)))
    return frame


def test_an_end_that_cannot_be_sent_still_ends_the_op() -> None:
    op = Op("a", None, "t")
    op.resp = bytearray(b"\0" * (2 * 1024 * 1024))  # Six bytes for each one in JSON.
    op.values["kept"] = [1]
    frame = end_of(op)
    assert "response" not in frame["outcome"] and frame["ticks"]["values"] == {"kept": [1]}
    for bad in (object(), float("nan"), "x" * MAX_LINE_BYTES):
        op.values["bad"] = [bad]
        frame = end_of(op)
        # The engine refuses an empty name, so no capture has wrong values.
        assert (frame["op"], frame["ticks"]) == ("a", {"values": {"": []}})
        assert frame["outcome"]["status"] == 500
    assert end_of(Op("a", None, "t"), "200 OK")["outcome"]["status"] == 500


def test_a_replay_verdict_survives_a_response_that_is_too_large() -> None:
    op = Op("a", {}, "t")
    op.resp = bytearray(b"\0" * (2 * 1024 * 1024))
    frame = end_of(op, 200)
    assert (frame["outcome"]["status"], frame["outcome"]["error"]["kind"]) == (200, "E")
    assert frame["ticks"] == {}


@pytest.mark.parametrize("target", ["//[", "http://h:port/x"])
def test_a_target_that_http_client_takes_is_sent(ctl: FakeControl, target: str) -> None:
    server = echo_server()

    def send(_: Any) -> int:
        connection = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
        connection.request("GET", target)
        status = connection.getresponse().status
        connection.close()
        return status

    assert send(None) == 200  # Without an op.
    assert reproit.run_op("job", None, send) == 200
    server.shutdown()


def test_an_app_that_returns_none_ends_its_op(ctl: FakeControl) -> None:
    app = reproit.ReproItWsgiMiddleware(lambda environ, start_response: None)  # type: ignore
    with pytest.raises(TypeError, match="not iterable"):
        wsgi_call(app)
    assert ctl.wait_for("end")[0]["outcome"]["error"]["kind"] == "TypeError"


def test_a_header_iterator_reaches_the_server_whole(ctl: FakeControl) -> None:
    ctl.capture = True
    got: list[Any] = []

    def app(environ: Any, start_response: Any) -> list[bytes]:
        start_response("200 OK", iter([("x-a", "1")]))
        return [b"ok"]

    environ = {"REQUEST_METHOD": "GET", "PATH_INFO": "/x"}
    body = reproit.ReproItWsgiMiddleware(app)(environ, lambda _, headers: got.extend(headers))
    assert b"".join(body) == b"ok" and got == [("x-a", "1")]


def test_the_working_directory_can_be_gone(
    ctl: FakeControl, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    def gone() -> str:
        raise FileNotFoundError("no working directory")

    def fail(_: Any) -> None:
        raise ValueError("bad")

    monkeypatch.setattr("os.getcwd", gone)
    with pytest.raises(ValueError, match="bad"):
        reproit.run_op("job", None, fail)
    assert ctl.wait_for("end")[0]["outcome"]["error"]["message"] == "bad"


def test_a_thread_that_outlives_its_op_does_not_break_the_end(ctl: FakeControl) -> None:
    op, stop = Op("a", None, "t"), threading.Event()

    def read() -> None:
        n = 0
        while not stop.is_set():
            op.record_value(f"n{n % 5000}", lambda: 1)
            n += 1

    thread = threading.Thread(target=read)
    thread.start()
    try:
        for _ in range(200):
            assert "" not in end_of(op)["ticks"]["values"]
    finally:
        stop.set()
        thread.join()
