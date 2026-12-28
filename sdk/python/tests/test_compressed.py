"""Secrets inside compressed bodies: the shared cases of the Rust redactor, the limits, and what
leaves a Lambda function for a failure that quotes such a secret."""

import base64
import contextlib
import copy
import gzip
import http.client
import http.server
import importlib.util
import json
import re
import threading
import urllib.request
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import httpx
import pytest

import reproit
from fake_cloud import API_KEY, FakeCloud
from reproit import _tape
from reproit._redact import Redactor
from reproit._redact_compressed import MAX_DECODED_BYTES, UNREADABLE

SHARED = Path(__file__).parents[3] / "crates/capsule/tests/redaction_cases.json"
CASES = json.loads(SHARED.read_text(encoding="utf-8"))
SECRET = CASES["compressed_secret"]
HAS_ZSTD = importlib.util.find_spec("compression") is not None
HIDDEN = ["login failed for tok_*", "no session for tok_*"]
MASKED = [UNREADABLE, UNREADABLE]
PACKED = gzip.compress(json.dumps({"password": SECRET}).encode())


def b64(data: bytes) -> dict[str, str]:
    return {"b64": base64.b64encode(data).decode("ascii")}


def reply(headers: list[list[str]], body: dict[str, str]) -> dict[str, Any]:
    request = {"method": "GET", "url": "http://up/x", "headers": [], "body": {"text": ""}}
    response = {"status": 200, "headers": headers, "body": body}
    return {"call": {"http": request}, "reply": {"http": response}}


def capture(headers: list[list[str]], body: dict[str, str]) -> dict[str, Any]:
    error = {"kind": "E", "message": f"login failed for {SECRET}", "frame": None}
    return {
        "request": {"method": "POST", "target": "/", "headers": headers, "body": body},
        "outcome": {"status": 500, "error": error, "capture_reason": f"no session for {SECRET}"},
        "effects": [],
        "boot": [],
        "support": [],
        "ticks": {"auth": []},
    }


def redacted(made: dict[str, Any]) -> list[str]:
    """The message and the reason after redaction."""

    def bodies() -> list[Any]:
        replies = [effect["reply"]["http"]["body"] for effect in made["effects"]]
        return [made["request"]["body"], *replies]

    stored = copy.deepcopy(bodies())
    Redactor().redact(made)
    assert bodies() == stored, "the app gets the same bytes in replay"
    outcome = made["outcome"]
    texts = [outcome["error"]["message"], outcome["capture_reason"]]
    return [re.sub("tok_[0-9a-f]{16}", "tok_*", text) for text in texts]


@pytest.mark.parametrize(("name", "headers", "data"), CASES["compressed"])
def test_a_secret_of_a_compressed_request_or_reply_leaves_the_error_text(
    name: str, headers: list[list[str]], data: str
) -> None:
    # The standard library has no br, and no zstd before Python 3.14. The whole text goes then.
    readable = not re.search(r"\bbr\b", name) and (HAS_ZSTD or "zstd" not in name)
    as_reply = capture([], {"text": ""})
    as_reply["effects"].append(reply(headers, {"b64": data}))
    for made in (capture(headers, {"b64": data}), as_reply):
        assert redacted(made) == (HIDDEN if readable else MASKED)


@pytest.mark.parametrize(("name", "headers", "data"), CASES["unreadable"])
def test_a_body_that_cannot_be_read_masks_the_whole_error_text(
    name: str, headers: list[list[str]], data: str
) -> None:
    assert CASES["unreadable_mask"] == UNREADABLE
    assert redacted(capture(headers, {"b64": data})) == MASKED


def sized(length: int) -> dict[str, str]:
    start = json.dumps({"password": SECRET}).encode()
    return b64(gzip.compress(start.ljust(length), 1))


def test_the_decoded_size_is_bounded() -> None:
    assert redacted(capture([], sized(MAX_DECODED_BYTES))) == HIDDEN
    assert redacted(capture([], sized(MAX_DECODED_BYTES + 1))) == MASKED
    # Each body is within its own limit, and all of them together are not.
    many = capture([], sized(7 * 1024 * 1024))
    many["effects"] = [reply([], sized(7 * 1024 * 1024)) for _ in range(4)]
    assert redacted(many) == MASKED


def test_the_decoding_time_is_bounded(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("reproit._redact_compressed.MAX_DECODE_S", -1.0)
    assert redacted(capture([], b64(PACKED))) == MASKED


def test_text_under_an_encoding_header_is_read_as_text() -> None:
    made = capture([["content-encoding", "gzip"]], {"text": json.dumps({"password": SECRET})})
    Redactor().redact(made)
    assert re.fullmatch("login failed for tok_[0-9a-f]{16}", made["outcome"]["error"]["message"])


class Upstream(http.server.BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        self.send_response(200)
        self.send_header("content-encoding", "gzip")
        self.send_header("content-length", str(len(PACKED)))
        self.end_headers()
        self.wfile.write(PACKED)

    def do_POST(self) -> None:
        self.rfile.read(int(self.headers["content-length"]))
        self.do_GET()

    def log_message(self, format: str, *args: Any) -> None:
        pass


@pytest.fixture
def upstream() -> Iterator[http.server.ThreadingHTTPServer]:
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Upstream)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield server
    server.shutdown()
    server.server_close()


@pytest.fixture
def cloud(monkeypatch: pytest.MonkeyPatch) -> Iterator[FakeCloud]:
    fake = FakeCloud()
    monkeypatch.delenv("REPROIT_CONTROL", raising=False)
    monkeypatch.setenv("REPROIT_KEY", "ab" * 32)
    monkeypatch.setenv("REPROIT_API_KEY", API_KEY)
    monkeypatch.setenv("REPROIT_CLOUD_URL", fake.url)
    monkeypatch.setattr(_tape, "_warned", {})
    yield fake
    fake.close()


def password(data: bytes) -> str:
    return str(json.loads(gzip.decompress(data))["password"])


def via_http_client(port: int) -> str:
    connection = http.client.HTTPConnection("127.0.0.1", port)
    with contextlib.closing(connection):
        connection.request("GET", "/x")
        return password(connection.getresponse().read())


def via_urllib(port: int) -> str:
    with urllib.request.urlopen(f"http://127.0.0.1:{port}/x") as answer:
        return password(answer.read())


def via_httpx(port: int) -> str:
    return str(httpx.get(f"http://127.0.0.1:{port}/x").json()["password"])


def sends_gzip(port: int) -> str:
    headers = {"content-encoding": "gzip"}
    httpx.post(f"http://127.0.0.1:{port}/x", content=PACKED, headers=headers)
    return str(SECRET)


def assert_masked(cloud: FakeCloud, run: Callable[[Any], str], event: Any) -> None:
    def handler(given: Any, context: Any) -> None:
        raise ValueError(f"login failed for {run(given)}")

    with pytest.raises(ValueError):
        reproit.wrap_lambda(handler, cooldown_secs=0)(event, None)
    [meta] = cloud.metas
    assert re.fullmatch("login failed for tok_[0-9a-f]{16}", meta["error_message"])
    assert SECRET not in json.dumps(cloud.metas)


@pytest.mark.parametrize("client", [via_http_client, via_urllib, via_httpx, sends_gzip])
def test_lambda_hides_the_secret_of_a_compressed_call(
    cloud: FakeCloud,
    upstream: http.server.ThreadingHTTPServer,
    client: Callable[[int], str],
) -> None:
    assert_masked(cloud, lambda _: client(upstream.server_port), {"job": 1})


def test_lambda_hides_the_secret_of_a_compressed_event(cloud: FakeCloud) -> None:
    event = {
        "version": "2.0",
        "rawPath": "/x",
        "headers": {"content-encoding": "gzip"},
        "requestContext": {"http": {"method": "POST"}},
        "isBase64Encoded": True,
        "body": base64.b64encode(PACKED).decode(),
    }
    assert_masked(cloud, lambda given: password(base64.b64decode(given["body"])), event)
