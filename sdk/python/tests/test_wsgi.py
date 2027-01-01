"""WSGI middleware: one op per request, the op current while the body streams, and a
passthrough without a control server."""

from __future__ import annotations

import io
from typing import Any

import pytest

import reproit
from fake_control import FakeControl
from reproit._op import MAX_BODY_BYTES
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
        assert not body._answer.ended  # type: ignore[attr-defined]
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


class Unreadable(io.RawIOBase):
    """A raw socket that has no more bytes: a read would block, so it fails the test."""

    def read(self, size: int = -1) -> bytes:
        pytest.fail("the middleware read wsgi.input")


class Pieces:
    """A server stream that ends at the end of the body and returns short reads."""

    def __init__(self, body: bytes, error: Exception | None = None) -> None:
        self._body, self._error = io.BytesIO(body), error
        self.served = 0

    def read(self, size: int) -> bytes:
        assert size > 0, "an unbounded read buffers the whole body"
        piece = self._body.read(min(size, 70_000))
        if not piece and self._error:
            raise self._error
        self.served += len(piece)
        return piece


def chunked_call(app: Any, stream: Any, **extra: Any) -> None:
    """A POST as a server passes a chunked request: no `CONTENT_LENGTH`."""
    environ = {"REQUEST_METHOD": "POST", "PATH_INFO": "/x", "wsgi.input": stream}
    environ |= {"HTTP_TRANSFER_ENCODING": "Chunked", **extra}
    list(reproit.ReproItWsgiMiddleware(app)(environ, lambda *_: None))


def skipped(ctl: FakeControl) -> str:
    """The reason of the only op, which opened with `skip`, ended, and was never a capture."""
    skip, end = ctl.wait_for("skip")[0], ctl.wait_for("end")[0]
    assert (skip["target"], end["op"]) == ("/x", skip["op"])
    assert not [f for f in ctl.frames if f["t"] == "start"]
    return str(skip["reason"])


def test_wsgi_declared_length_over_the_cap_tags_the_calls_of_the_app(ctl: FakeControl) -> None:
    tagged: list[str] = []

    def app(environ: Any, start_response: Any) -> list[bytes]:
        tagged.append(reproit.tag_sql("SELECT 1"))
        start_response("200 OK", [])
        return [str(len(environ["wsgi.input"].read())).encode()]

    size = MAX_BODY_BYTES + 1
    got = wsgi_call(reproit.ReproItWsgiMiddleware(app), "POST", body=b"x" * size)
    assert got == ("200 OK", str(size).encode())
    assert skipped(ctl) == "too_large"
    assert tagged == [f"/*reproit:{ctl.wait_for('skip')[0]['op']}*/ SELECT 1"]


def test_wsgi_chunked_body_reaches_the_app_and_is_recorded(ctl: FakeControl) -> None:
    body = b"x" * 200_000
    got: list[bytes] = []

    def app(environ: Any, start_response: Any) -> list[bytes]:
        got.append(environ["wsgi.input"].read())
        start_response("200 OK", [])
        return [b"ok"]

    chunked_call(app, Pieces(body), **{"wsgi.input_terminated": True})
    assert got == [body]
    assert ctl.wait_for("start")[0]["req"]["body"] == {"text": body.decode()}


def test_wsgi_binary_bodies_are_base64(ctl: FakeControl) -> None:
    def app(environ: Any, start_response: Any) -> list[bytes]:
        start_response("500 Internal Server Error", [])
        return [environ["wsgi.input"].read()]

    ctl.capture = True
    _, sent = wsgi_call(reproit.ReproItWsgiMiddleware(app), "POST", body=b"\xff\xfe")
    assert sent == b"\xff\xfe"
    assert ctl.wait_for("start")[0]["req"]["body"] == {"b64": "//4="}
    assert ctl.wait_for("end")[0]["outcome"]["response"]["body"] == {"b64": "//4="}


@pytest.mark.parametrize("how", ["read", "sized", "readline", "readlines", "iter"])
def test_wsgi_body_over_the_cap_reaches_the_app_whole_and_unrecorded(
    ctl: FakeControl, how: str
) -> None:
    body = b"line\n" * (MAX_BODY_BYTES // 5) + b"tail" * 100_000
    stream = Pieces(body)
    got: list[bytes] = []

    def app(environ: Any, start_response: Any) -> list[bytes]:
        assert stream.served == MAX_BODY_BYTES + 1  # The rest is still on the server's side.
        source = environ["wsgi.input"]
        match how:
            case "read":
                got.append(source.read())
            case "sized":
                got.extend(iter(lambda: source.read(65_537), b""))
            case "readline":
                got.extend(iter(source.readline, b""))
            case "readlines":
                got.extend(source.readlines())
            case "iter":
                got.extend(source)
        return []

    chunked_call(app, stream, **{"wsgi.input_terminated": True})
    assert b"".join(got) == body
    assert skipped(ctl) == "too_large"


def test_wsgi_read_error_reaches_the_app_after_the_bytes_already_read(ctl: FakeControl) -> None:
    gone = OSError("client disconnected")
    got: list[bytes] = []

    def app(environ: Any, start_response: Any) -> list[bytes]:
        got.append(environ["wsgi.input"].read(150_000))
        for _ in range(2):  # A later read must not report a clean end of the body.
            with pytest.raises(OSError) as raised:
                environ["wsgi.input"].read()
            assert raised.value is gone
        return []

    chunked_call(app, Pieces(b"x" * 150_000, gone), **{"wsgi.input_terminated": True})
    assert got == [b"x" * 150_000]
    assert skipped(ctl) == "unreadable"


def test_wsgi_chunked_body_on_a_raw_socket_is_left_to_the_app(ctl: FakeControl) -> None:
    stream = Unreadable()
    seen: list[Any] = []

    def app(environ: Any, start_response: Any) -> list[bytes]:
        seen.append(environ["wsgi.input"])
        return []

    chunked_call(app, stream)
    assert seen == [stream]
    assert skipped(ctl) == "unreadable"


def test_wsgi_request_without_a_body_is_never_read(ctl: FakeControl) -> None:
    def app(environ: Any, start_response: Any) -> list[bytes]:
        assert environ["wsgi.input"].read() == b""
        start_response("200 OK", [])
        return [b"ok"]

    environ = {"REQUEST_METHOD": "GET", "PATH_INFO": "/x", "wsgi.input": Unreadable()}
    list(reproit.ReproItWsgiMiddleware(app)(environ, lambda *_: None))
    assert ctl.wait_for("start")[0]["req"]["body"] == {"text": ""}
