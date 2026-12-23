"""WSGI middleware: one op per request, the op current while the body streams, and a
passthrough without a control server."""

from __future__ import annotations

import io
from typing import Any

import pytest

import reproit
from fake_control import FakeControl
from test_shim import call, make_app


def wsgi_call(
    app: Any, method: str = "GET", url: str = "/x", body: bytes = b"", **headers: str
) -> tuple[str, bytes]:
    path, _, query = url.partition("?")
    environ = {
        "REQUEST_METHOD": method,
        "PATH_INFO": path,
        "QUERY_STRING": query,
        "CONTENT_LENGTH": str(len(body)),
        "wsgi.input": io.BytesIO(body),
        **{f"HTTP_{k.upper()}": v for k, v in headers.items()},
    }
    seen: list[str] = []
    it = app(environ, lambda status, hdrs, *_: seen.append(status))
    try:
        data = b"".join(it)  # A generator app calls start_response on its first chunk.
        return seen[0], data
    finally:
        getattr(it, "close", lambda: None)()


def test_wsgi_failed_request_is_one_op_with_its_error(ctl: FakeControl) -> None:
    def failing(environ: Any, start_response: Any) -> list[bytes]:
        assert environ["wsgi.input"].read() == b"hi"
        raise ValueError("bad price")

    app = reproit.ReproItWsgiMiddleware(failing)
    with pytest.raises(ValueError):
        wsgi_call(app, "POST", "/x?a=1", b"hi", x_k="v")
    start = ctl.wait_for("start")[0]
    assert start["req"]["method"] == "POST" and start["req"]["target"] == "/x?a=1"
    assert start["req"]["body"] == {"text": "hi"} and ["x-k", "v"] in start["req"]["headers"]
    end = ctl.wait_for("end")[0]
    assert end["op"] == start["op"] and end["outcome"]["status"] == 500
    assert end["outcome"]["error"]["kind"] == "ValueError"


def test_wsgi_op_is_current_while_the_body_streams(ctl: FakeControl) -> None:
    seen: list[str | None] = []

    def streaming(environ: Any, start_response: Any) -> Any:
        start_response("201 Created", [("Content-Type", "text/plain")])
        for chunk in (b"a", b"b"):
            op = reproit.current()
            seen.append(op.id if op else None)
            yield chunk

    status, body = wsgi_call(reproit.ReproItWsgiMiddleware(streaming))
    assert (status, body) == ("201 Created", b"ab")
    start, end = ctl.wait_for("start")[0], ctl.wait_for("end")[0]
    assert seen == [start["op"]] * 2 and end["outcome"]["status"] == 201
    assert len(ctl.wait_for("end")) == 1 and reproit.current() is None


@pytest.mark.parametrize("shape", ["list", "length", "head"])
def test_wsgi_end_is_sent_before_the_server_has_the_last_chunk(
    ctl: FakeControl, shape: str
) -> None:
    """A server that SIGTERM ends right after its answer must not lose the capture."""

    def app(environ: Any, start_response: Any) -> Any:
        headers = [] if shape == "list" else [("Content-Length", "2")]
        start_response("500 Internal Server Error", headers)
        chunks = [b""] if shape == "head" else [b"a", b"b"]
        return chunks if shape == "list" else iter(chunks)

    method = "HEAD" if shape == "head" else "GET"
    environ = {"REQUEST_METHOD": method, "PATH_INFO": "/x", "wsgi.input": io.BytesIO()}
    body = reproit.ReproItWsgiMiddleware(app)(environ, lambda *_: None)
    if shape != "head":
        assert next(iter(body)) == b"a"
        ctl.wait_for("start")
        assert not body._run.ended  # type: ignore[attr-defined]
    next(iter(body))
    assert ctl.wait_for("end")[0]["outcome"]["status"] == 500


def test_wsgi_op_is_current_while_the_response_closes(ctl: FakeControl) -> None:
    """Django sends SQL from `close`. Untagged, it would make overlapping operations ambiguous."""
    closed: list[str] = []

    class Response(list[bytes]):
        def close(self) -> None:
            closed.append(reproit.tag_sql("SELECT 1"))

    def app(environ: Any, start_response: Any) -> Response:
        start_response("500 Internal Server Error", [])
        return Response([b"no"])

    wsgi_call(reproit.ReproItWsgiMiddleware(app))
    op = ctl.wait_for("start")[0]["op"]
    assert closed == [f"/*reproit:{op}*/ SELECT 1"] and reproit.current() is None


def test_wsgi_sql_is_tagged_inside_the_app(ctl: FakeControl) -> None:
    tagged: list[str] = []

    def app(environ: Any, start_response: Any) -> list[bytes]:
        tagged.append(reproit.tag_sql("SELECT 1"))
        start_response("200 OK", [])
        return [b"ok"]

    wsgi_call(reproit.ReproItWsgiMiddleware(app))
    op = ctl.wait_for("start")[0]["op"]
    assert tagged == [f"/*reproit:{op}*/ SELECT 1"]


def test_a_refused_replay_says_how_to_replay(ctl: FakeControl) -> None:
    """A request with no recorded op, such as a manual one to the replayed app."""
    ctl.mode = "replay"
    said = 'reproit: replay has no recorded data for this request. Run it with "reproit <id>".'
    status, body = wsgi_call(reproit.ReproItWsgiMiddleware(lambda e, s: [b"ran"]))
    assert (status, body) == ("500 Internal Server Error", said.encode())
    resp = call(make_app(lambda request: None))
    assert (resp.status_code, resp.text) == (500, said)


def test_wsgi_without_control_is_a_passthrough(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("REPROIT_CONTROL", raising=False)
    monkeypatch.setattr(reproit, "_client", None)

    def app(environ: Any, start_response: Any) -> list[bytes]:
        start_response("200 OK", [])
        return [environ["wsgi.input"].read()]

    assert wsgi_call(reproit.ReproItWsgiMiddleware(app), "POST", body=b"x") == ("200 OK", b"x")
