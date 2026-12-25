"""Lambda capture units: seal, call keys, redaction, cooldown, limits, event shapes, fail open."""

from __future__ import annotations

import io
import json
import socket
import sys
import threading
import time
import urllib.request
from collections.abc import Iterator
from types import SimpleNamespace
from typing import Any

import pytest
import redis
from nacl.bindings import crypto_aead_xchacha20poly1305_ietf_decrypt as xchacha_open

import reproit
from fake_cloud import API_KEY, FakeCloud
from reproit import _asyncpg_tap, _capture, _event, _redis_tap, _tape
from reproit._redact import Redactor

KEY = bytes(range(32))


def open_capture(sealed: bytes) -> dict[str, Any]:
    assert sealed[:5] == b"RPIT1"
    plain = xchacha_open(sealed[29:], None, sealed[5:29], KEY)
    capture: dict[str, Any] = json.loads(plain)
    return capture


@pytest.fixture
def cloud(monkeypatch: pytest.MonkeyPatch) -> Iterator[FakeCloud]:
    fake = FakeCloud()
    monkeypatch.delenv("REPROIT_CONTROL", raising=False)
    monkeypatch.setenv("REPROIT_KEY", KEY.hex())
    monkeypatch.setenv("REPROIT_API_KEY", API_KEY)
    monkeypatch.setenv("REPROIT_CLOUD_URL", fake.url)
    monkeypatch.setattr(_tape, "_warned", {})  # Each test sees its own warnings.
    yield fake
    fake.close()


def boom(event: Any, context: Any) -> Any:
    raise KeyError("boom")


def invoke(handler: Any, event: Any, remaining_ms: int = 30_000) -> Any:
    context = SimpleNamespace(get_remaining_time_in_millis=lambda: remaining_ms)
    return handler(event, context)


def only(cloud: FakeCloud) -> dict[str, Any]:
    [sealed] = cloud.blobs.values()
    return open_capture(sealed)


def test_seal_opens_and_uses_a_new_nonce() -> None:
    first, second = _capture.seal(KEY, b"data"), _capture.seal(KEY, b"data")
    assert first != second
    assert xchacha_open(first[29:], None, first[5:29], KEY) == b"data"


# Printed by a program on crates/record: `Call::key` and the call as serde writes it.
RUST_KEYS = r"""
http:get:46b02038cee3 {"http":{"method":"GET","url":"http://a.test/x?b=2&&a=1","headers":[],
"body":{"text":""}}}
http:post:9dfbd172f5e9 {"http":{"method":"post","url":"https://api.test:8443/v1/\u00e9",
"headers":[],"body":{"text":"{\"k\":\"v \u2028\u001f\u007f\"}"}}}
http:put:2a04a5bda98b {"http":{"method":"PUT","url":"http://a.test/bin","headers":[],
"body":{"b64":"/wD+"}}}
pg:startup:236521ca9e5a {"postgres":{"steps":[]}}
pg:begin:9a71dc3d8d54 {"postgres":{"steps":[{"sql":"BEGIN","params":[],"execute":true}]}}
pg:select:072f74eb6ce4 {"postgres":{"steps":[
{"sql":"  SELECT *\n\tFROM\u00a0t WHERE a = $1\u001cx","params":[],"execute":false},
{"sql":"  SELECT *\n\tFROM\u00a0t WHERE a = $1\u001cx",
"params":[{"text":"7"},null,{"b64":"/wD+"}],"execute":true}]}}
pg:prepare:29275b3b0d0a {"postgres":{"steps":[{"sql":"(select 1)","params":[],"execute":false}]}}
redis:get:fcc9df3c55ca {"redis":{"args":[{"text":"GET"},{"text":"k:1"}]}}
redis:hello:ae3d4a6b4ca5 {"redis":{"args":[{"text":"HELLO"},{"text":"3"}]}}
redis:set:38ee15552050 {"redis":{"args":[{"text":"SET"},{"text":"k"},{"b64":"/wD+"}]}}
"""


def test_call_keys_equal_the_rust_keys() -> None:
    entries = RUST_KEYS.replace("\n{", "{").replace('\n"', '"').strip()
    lines = [line for line in entries.split("\n") if line]
    assert len(lines) == 10, lines
    for line in lines:
        key, call = line.split(" ", 1)
        assert _capture.call_key(json.loads(call)) == key, line


def test_redaction_of_headers_bodies_query_queue_records_and_claims() -> None:
    record = json.dumps({"password": "queue-password-1", "n": 1})
    claims = {"sub": "u1", "access_token": "claim-token-123456"}
    capture: dict[str, Any] = {
        "request": {
            "method": "JOB",
            "target": "/j?token=query-secret-123",
            "headers": [["authorization", "Bearer header-secret-123"], ["cookie", "s=cookie-1234"]],
            "body": {"text": '{"apiKey":"body-secret-123"}'},
        },
        "job": {"name": "j", "payload": {"text": json.dumps({"Records": [{"body": record}]})}},
        "outcome": {
            "status": 500,
            "error": {"kind": "E", "message": "body-secret-123", "frame": None},
        },  # fmt: skip
        "effects": [
            {
                "call": {"redis": {"args": [{"text": "SET"}, {"text": "queue-password-1"}]}},
                "reply": {"redis": {"wire": {"text": "+OK\r\n"}}},
            }
        ],
        "boot": [],
        "support": [],
        "ticks": {"auth": [], "values": {"lambda:event": [{"authorizer": {"claims": claims}}]}},
    }
    Redactor().redact(capture)
    text = json.dumps(capture)
    for secret in ("query-secret", "header-secret", "cookie-1234", "body-secret", "queue-password",
                   "claim-token"):  # fmt: skip
        assert secret not in text, secret
    # The nested body is still JSON, and the same secret got the same placeholder in the call.
    [queued] = json.loads(capture["job"]["payload"]["text"])["Records"]
    token = json.loads(queued["body"])["password"]
    [effect] = capture["effects"]
    assert effect["call"]["redis"]["args"][1]["text"] == token
    assert effect["key"] == _capture.call_key(effect["call"])


def test_an_unchanged_nested_body_keeps_its_bytes() -> None:
    body = {"text": json.dumps({"Records": [{"body": '{ "n" : 1 }'}]})}
    before = body["text"]
    Redactor()._body(body, nested=True)
    assert body["text"] == before


def test_cookies_of_a_job_event_are_masked() -> None:
    event = {
        "headers": {"Cookie": "sid=cookie-secret-1; b=cookie-secret-2"},
        "multiValueHeaders": {
            "cookie": ["sid=cookie-secret-1"],
            "Set-Cookie": ["t=cookie-3; Path=/"],
        },
        "cookies": {"sid": "cookie-secret-1"},
        "nested": json.dumps({"cookie": "bare-cookie-4"}),
        "cookieConsent": True,
    }
    redactor = Redactor()
    body = {"text": json.dumps(event)}
    redactor._body(body, nested=True)
    assert "cookie-secret" not in body["text"] and "cookie-3" not in body["text"]
    assert "bare-cookie-4" not in body["text"]
    out = json.loads(body["text"])
    sid = out["cookies"]["sid"]
    assert out["headers"]["Cookie"].startswith(f"sid={sid}; b=tok_")
    assert out["multiValueHeaders"]["cookie"] == [f"sid={sid}"]
    assert out["multiValueHeaders"]["Set-Cookie"][0].endswith("; Path=/")
    assert out["cookieConsent"] is True


def test_many_secrets_do_not_make_the_function_wait(cloud: FakeCloud) -> None:
    """A search of the whole body for each secret takes longer than the limit."""
    event = {"items": [{"token": f"token-value-{n:06d}"} for n in range(20_000)]}
    event["items"].append({"note": "see token-value-000007"})
    handler = reproit.wrap_lambda(boom, cooldown_secs=0, timeout_secs=10)
    with pytest.raises(KeyError):
        invoke(handler, event)
    text = only(cloud)["job"]["payload"]["text"]
    assert "token-value-" not in text
    items = json.loads(text)["items"]
    assert items[-1]["note"] == f"see {items[7]['token']}"
    # The limit also covers the time before the upload.
    cloud.blobs.clear()
    handler = reproit.wrap_lambda(boom, cooldown_secs=0, timeout_secs=0.02)
    start = time.monotonic()
    with pytest.raises(KeyError):
        invoke(handler, event)
    assert time.monotonic() - start < 0.5
    assert not cloud.blobs


def test_cooldown_admits_one_capture_for_each_shape(cloud: FakeCloud) -> None:
    handler = reproit.wrap_lambda(boom, job_name="nightly")
    for _ in range(3):
        with pytest.raises(KeyError):
            invoke(handler, {"n": 1})
    assert len(cloud.blobs) == 1
    capture = only(cloud)
    assert capture["request"]["target"] == "/nightly"
    assert capture["job"] == {"name": "nightly", "payload": {"text": '{"n": 1}'}}
    assert capture["outcome"]["error"]["kind"] == "KeyError"
    assert cloud.metas[0]["route"] == "job:nightly"


@pytest.mark.parametrize("extra", [0, 1])
def test_effect_and_body_limits(extra: int) -> None:
    call = {"redis": {"args": [{"text": "GET"}]}}
    effect = {"call": call, "reply": {"redis": {"wire": {"text": "+"}}}}
    capture: dict[str, Any] = {
        "request": {"method": "GET", "target": "/", "body": {"text": "x" * (4 * 1024 * 1024)}},
        "outcome": {"status": 500},
        "effects": [effect] * (_tape.MAX_EFFECTS + extra),
        "boot": [],
        "support": [],
        "ticks": {"clock": [], "rand": [], "uuid": [], "env": {}, "auth": []},
    }
    assert _capture.valid(capture) is (extra == 0)
    capture["effects"] = []
    capture["request"]["body"]["text"] += "x" * extra
    assert _capture.valid(capture) is (extra == 0)


def test_a_batch_item_failure_and_an_assert_are_captured(
    cloud: FakeCloud, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("TZ", ":UTC")  # As Lambda sets it.
    handler = reproit.wrap_lambda(lambda e, c: {"batchItemFailures": [{"itemIdentifier": "1"}]})
    invoke(handler, {"Records": []})
    assert only(cloud)["outcome"]["capture_reason"] == "the batch response reports failed items"
    assert only(cloud)["outcome"]["status"] == 200
    assert only(cloud)["timezone"] == "UTC"


def test_a_call_that_cannot_be_recorded_makes_no_capture(cloud: FakeCloud) -> None:
    def handler(event: Any, context: Any) -> Any:
        tape = _tape.current()
        assert tape is not None
        tape.lose()
        raise KeyError("boom")

    with pytest.raises(KeyError):
        invoke(reproit.wrap_lambda(handler), {})
    assert not cloud.blobs


def test_an_unread_response_makes_no_capture(cloud: FakeCloud) -> None:
    def handler(event: Any, context: Any) -> Any:
        urllib.request.urlopen(f"{cloud.url}/v1/captures", data=b"{}").close()

    with pytest.raises(Exception, match="503"):
        invoke(reproit.wrap_lambda(handler), {})
    assert not cloud.blobs


def test_http_calls_from_a_thread_are_recorded_and_the_upload_is_not(cloud: FakeCloud) -> None:
    def call() -> None:
        with pytest.raises(urllib.error.HTTPError) as err:
            urllib.request.urlopen(f"{cloud.url}/x?b=1", data=b"sent")
        err.value.read()

    def handler(event: Any, context: Any) -> Any:
        thread = threading.Thread(target=call)
        thread.start()
        thread.join()
        return {"statusCode": 502}

    event = {"httpMethod": "GET", "path": "/a b", "requestContext": {}, "headers": {}}
    assert invoke(reproit.wrap_lambda(handler), event) == {"statusCode": 502}
    capture = only(cloud)
    assert capture["request"]["target"] == "/a%20b"
    [effect] = capture["effects"]
    assert effect["call"]["http"]["url"] == f"{cloud.url}/x?b=1"
    assert effect["call"]["http"]["body"] == {"text": "sent"}
    assert effect["reply"]["http"]["status"] == 503


@pytest.mark.parametrize("why", ["refuses", "hangs", "no key", "no api key", "no pynacl"])
def test_fail_open(cloud: FakeCloud, monkeypatch: pytest.MonkeyPatch, why: str) -> None:
    cloud.refuse = why == "refuses"
    cloud.hang_s = 3.0 if why == "hangs" else 0.0
    if why == "no key":
        monkeypatch.setenv("REPROIT_KEY", "not-a-key")
    if why == "no api key":
        monkeypatch.delenv("REPROIT_API_KEY")
    if why == "no pynacl":
        monkeypatch.setitem(sys.modules, "nacl", None)
    _tape.has_crypto.cache_clear()
    try:
        handler = reproit.wrap_lambda(boom, timeout_secs=0.3)
        assert (handler is boom) is why.startswith("no ")
        start = time.monotonic()
        with pytest.raises(KeyError, match="boom"):
            invoke(handler, {})
        assert time.monotonic() - start < 1.5
        assert not cloud.blobs
    finally:
        monkeypatch.undo()
        _tape.has_crypto.cache_clear()


@pytest.mark.parametrize("value", [None, "", "not-a-key", "ab" * 31])
def test_a_bad_capture_key_is_said_once_and_never_shown(
    cloud: FakeCloud,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    value: str | None,
) -> None:
    monkeypatch.delenv("REPROIT_KEY")
    if value is not None:
        monkeypatch.setenv("REPROIT_KEY", value)
    for handler in (reproit.wrap_lambda(boom), reproit.wrap_lambda(boom)):
        for _ in range(2):
            with pytest.raises(KeyError):
                invoke(handler, {})
    assert capsys.readouterr().err == (
        "reproit: capture is OFF: REPROIT_KEY is missing or is not 64 hex characters. "
        "Copy it from .reproit/local.key.\n"
    )


@pytest.mark.parametrize(
    ("name", "value"), [("REPROIT_CONTROL", "127.0.0.1:1"), ("REPROIT_MODE", "replay")]
)
def test_no_key_warning_under_reproit(
    cloud: FakeCloud,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    name: str,
    value: str,
) -> None:
    monkeypatch.delenv("REPROIT_KEY")
    monkeypatch.setenv(name, value)
    assert reproit.wrap_lambda(boom) is boom
    assert not capsys.readouterr().err


def test_a_closed_stderr_does_not_break_the_app(
    cloud: FakeCloud, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.delenv("REPROIT_KEY")
    closed = io.StringIO()
    closed.close()
    monkeypatch.setattr(sys, "stderr", closed)
    assert reproit.wrap_lambda(boom) is boom


def test_keys_with_a_final_newline_work(
    cloud: FakeCloud, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.setenv("REPROIT_KEY", f" {KEY.hex()}\r\n")
    monkeypatch.setenv("REPROIT_API_KEY", f"{API_KEY}\n")
    with pytest.raises(KeyError):
        invoke(reproit.wrap_lambda(boom), {})
    assert only(cloud)["outcome"]["status"] == 500 and len(cloud.metas) == 1
    assert not capsys.readouterr().err


def test_the_default_limit_is_enough_for_a_cold_start(cloud: FakeCloud) -> None:
    cloud.hang_s = 1.2  # On two calls: 2.4 s. A cold start on 128 MB needs more than 2 s.
    with pytest.raises(KeyError):
        invoke(reproit.wrap_lambda(boom), {})
    assert len(cloud.metas) == 1


def test_the_remaining_time_bounds_the_upload(cloud: FakeCloud) -> None:
    cloud.hang_s = 3.0
    handler = reproit.wrap_lambda(boom, timeout_secs=10)
    start = time.monotonic()
    with pytest.raises(KeyError):
        invoke(handler, {}, remaining_ms=800)
    assert time.monotonic() - start < 1.5


def test_under_the_control_server_the_handler_is_unchanged(
    cloud: FakeCloud, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("REPROIT_CONTROL", "127.0.0.1:1")
    assert reproit.with_lambda(boom) is boom


@pytest.mark.parametrize(
    "event",
    [
        {
            "version": "2.0",
            "rawPath": "/p",
            "rawQueryString": "a=1&a=2",
            "headers": {"x-one": "1"},
            "cookies": ["a=1", "b=2"],
            "queryStringParameters": {"a": "1,2"},
            "requestContext": {"http": {"method": "POST"}},
            "body": "hi",
            "isBase64Encoded": False,
        },
        {
            "httpMethod": "POST",
            "path": "/p",
            "headers": {"X-One": "1"},
            "multiValueHeaders": {"X-One": ["1"]},
            "queryStringParameters": {"a": "2"},
            "multiValueQueryStringParameters": {"a": ["1", "2"]},
            "requestContext": {},
            "body": "/wD+",
            "isBase64Encoded": True,
        },
        {
            "httpMethod": "GET",
            "path": "/p",
            "headers": {"x-one": "1"},
            "multiValueHeaders": {"x-one": ["1"]},
            "queryStringParameters": {"a": "%20"},
            "multiValueQueryStringParameters": {"a": ["%20"]},
            "requestContext": {"elb": {}},
        },
    ],
    ids=["v2", "v1", "alb"],
)
def test_an_event_is_rebuilt_from_its_request(event: dict[str, Any]) -> None:
    assert _event.is_http(event)
    request, body = _event.request_of(event)
    rest, names = _event.scrubbed(event)
    assert "body" not in rest and "headers" not in rest
    query = request["target"].partition("?")[2]
    rebuilt = _event.rebuild(rest, names, dict(request["headers"]), query, body)
    assert rebuilt == event


def test_redis_hello_is_recorded_without_its_password() -> None:
    """The runner drops the credentials, so that its HELLO equals the recorded one."""
    tap = _redis_tap.Tap(SimpleNamespace())
    tap.wrote(b"*5\r\n$5\r\nHELLO\r\n$1\r\n3\r\n$4\r\nAUTH\r\n$1\r\nu\r\n$2\r\npw\r\n")
    call = tap._conn._reproit_hello["call"]
    assert call == {"redis": {"args": [{"text": "HELLO"}, {"text": "3"}]}}

    server = socket.create_server(("127.0.0.1", 0))
    received: list[bytes] = []

    def answer() -> None:
        peer, _ = server.accept()
        with peer:
            received.append(peer.recv(4096))
            peer.sendall(b"%1\r\n$5\r\nproto\r\n:3\r\n")

    threading.Thread(target=answer, daemon=True).start()
    _redis_tap.drop_credentials()
    port = server.getsockname()[1]
    conn = redis.Connection(port=port, password="pw", driver_info=None, socket_timeout=2)
    try:
        conn.connect()
    finally:
        conn.disconnect()
        server.close()
    assert b"HELLO" in received[0] and b"AUTH" not in received[0]


def test_a_transport_that_cannot_be_tapped_is_broken() -> None:
    class Sealed:  # Like a uvloop transport, it takes no new attributes.
        __slots__ = ()

        def write(self, data: bytes) -> None:
            pass

        def writelines(self, parts: list[bytes]) -> None:
            pass

    assert _asyncpg_tap.attach(object(), Sealed()).broken


def test_the_replay_server_decodes_a_chunked_body() -> None:
    """Replay keeps the framing of the request, and `wsgiref` alone leaves a chunked body unread."""
    from wsgiref.simple_server import make_server

    from reproit import lambda_run

    seen: list[tuple[str, bytes]] = []

    def app(environ: dict[str, Any], start_response: Any) -> list[bytes]:
        body = environ["wsgi.input"].read(int(environ["CONTENT_LENGTH"]))
        seen.append((environ["HTTP_TRANSFER_ENCODING"], body))
        start_response("200 OK", [])
        return []

    with make_server("127.0.0.1", 0, app, handler_class=lambda_run._Quiet) as server:
        threading.Thread(target=server.handle_request, daemon=True).start()
        with socket.create_connection(("127.0.0.1", server.server_port), timeout=5) as sock:
            head = b"POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n"
            sock.sendall(head + b"2\r\nhi\r\n0\r\n\r\n")
            assert b"200 OK" in sock.recv(4096)
    assert seen == [("chunked", b"hi")]
