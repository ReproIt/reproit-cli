"""The httpx adapter against a real upstream server (go-httpbin in Docker):
record outbound requests, then replay them with the real CLI while the
upstream is paused, so a replay that reached the network would hang. Needs
Docker."""

from __future__ import annotations

import contextlib
import json
import os
import shutil
import signal
import subprocess
import threading
import time
import urllib.request
from pathlib import Path

import pytest

HERE = Path(__file__).parent
IMAGE = "docker.io/mccutchen/go-httpbin:2.26.0"
TOKEN = "pay-live-7f3c9e1a5b2d8f4e6a0c"
EMAIL = "alice@corp.example"
BUG = '    total = base * 100 // echoed["discount"]  # BUG'
FIX = '    total = base * (100 - echoed["discount"]) // 100'
# The fix asks a new upstream endpoint, which the capture does not hold.
FIX_WITH_CALL = (
    '    extra = httpx.get(f"{_upstream()}/anything/fee").json()["fee"]\n'
    '    total = base * (100 - echoed["discount"]) // 100 + extra'
)


def _docker(*args: str, check: bool = True) -> str:
    done = subprocess.run(
        ["docker", *args], capture_output=True, text=True, timeout=300, check=False
    )
    if check and done.returncode != 0:
        raise AssertionError(f"docker {' '.join(args)}: {done.stderr}")
    return done.stdout.strip()


@pytest.fixture(scope="module")
def upstream():
    """The go-httpbin server on a port that Docker picks."""
    if (
        shutil.which("docker") is None
        or subprocess.run(["docker", "info"], capture_output=True, check=False).returncode
    ):
        pytest.skip("Docker is not running")
    name = f"reproit-pytest-python-httpx-upstream-{os.getpid()}"
    _docker("run", "-d", "--rm", "--name", name, "-p", "127.0.0.1::8080", IMAGE)
    try:
        port = _docker("port", name, "8080/tcp").splitlines()[0].rsplit(":", 1)[1]
        url = f"http://127.0.0.1:{port}"
        deadline = time.monotonic() + 60
        while True:
            try:
                with urllib.request.urlopen(f"{url}/status/200", timeout=2) as reply:
                    if reply.status == 200:
                        break
            except OSError:
                if time.monotonic() > deadline:
                    raise
                time.sleep(0.2)
        yield Upstream(name, url)
    finally:
        _docker("rm", "-f", name, check=False)


class Upstream:
    def __init__(self, name: str, url: str) -> None:
        self.name = name
        self.url = url

    @contextlib.contextmanager
    def paused(self):
        """No request reaches the server: a connection waits until the end."""
        _docker("pause", self.name)
        try:
            yield
        finally:
            _docker("unpause", self.name)


@pytest.fixture
def outbound(project, upstream):
    shutil.copy(HERE / "fixtures" / "outbound" / "main.py", project.dir / "main.py")
    project.env.update(UPSTREAM_URL=upstream.url, PAY_TOKEN=TOKEN)
    project.upstream = upstream
    return project


def _edit(project, old: str, new: str) -> None:
    path = project.dir / "main.py"
    text = path.read_text(encoding="utf-8")
    assert old in text
    path.write_text(text.replace(old, new), encoding="utf-8")


def _rows(project, routes: list[str]) -> dict[str, list[dict]]:
    """The captures of each route, once each route has its count of them."""
    deadline = time.monotonic() + 30
    while True:
        rows = project.json("bugs", "--captures")
        found = {route: [row for row in rows if row["route"] == route] for route in set(routes)}
        if all(len(found[route]) >= routes.count(route) for route in routes):
            return found
        assert time.monotonic() < deadline, f"timed out: captures of {routes}: {rows}"
        time.sleep(0.1)


def _failure(project) -> dict:
    rows = project.captures(1, "failure")
    return next(row for row in rows if row["route"] == "GET /quote/{item}")


def test_a_failing_outbound_reply_replays_as_still_fails_and_the_fix_as_fixed(outbound):
    app = outbound.start()
    assert app.request("/quote/pen?discount=0")[0] == 500
    status, body = app.request("/quote/mug?discount=10")
    assert (status, json.loads(body)) == (200, {"item": "mug", "total": 9000})
    app.stop()
    failure = _failure(outbound)
    assert failure["error"].startswith("ZeroDivisionError"), failure
    rows = _rows(outbound, ["GET /quote/{item}"] * 2)["GET /quote/{item}"]
    success = next(row for row in rows if row["id"] != failure["id"])
    with outbound.upstream.paused():
        report = outbound.json(failure["id"])
        assert report["verdict"] == "still_fails", report
        verdicts = outbound.json("check", success["id"])
        assert verdicts[0]["verdict"] == "same", verdicts
        _edit(outbound, BUG, FIX)
        report = outbound.json(failure["id"])
        assert report["verdict"] == "fixed", report


def test_responses_and_errors_keep_their_httpx_types_in_replay(outbound):
    app = outbound.start()
    seen = {}
    for path in ("/shapes", "/sync-shapes", "/down", "/sync-down"):
        status, body = app.request(path)
        assert status == 200, body
        seen[path] = json.loads(body)
    app.stop()
    gzip = seen["/shapes"]["gzip"]
    assert (gzip["gzipped"], gzip["content_encoding"], gzip["type"]) == (True, "gzip", "Response")
    assert seen["/shapes"]["moved"]["history"] == [302, 302]
    assert len(seen["/shapes"]["streamed"]["hex"]) == 128
    assert seen["/sync-shapes"]["put"]["data"] == "plain words"
    assert seen["/down"]["error"] == "ConnectError"
    assert seen["/sync-down"]["error"] == "ConnectError"
    routes = ["GET /shapes", "GET /sync-shapes", "GET /down", "GET /sync-down"]
    found = _rows(outbound, routes)
    ids = [found[route][0]["id"] for route in routes]
    with outbound.upstream.paused():
        verdicts = outbound.json("check", *ids)
    assert [each["verdict"] for each in verdicts] == ["same"] * 4, verdicts


def test_the_secret_header_and_the_email_are_masked_in_the_capture(outbound):
    app = outbound.start()
    assert app.request("/quote/mug?discount=10")[0] == 200
    app.stop()
    row = outbound.capture_of("GET /quote/{item}")
    kept = outbound.cli("keep", row["id"])
    text = (outbound.dir / "reproit" / "kept" / f"{row['id']}.json").read_text()
    for raw in (TOKEN, EMAIL, "alice"):
        assert raw not in text, f"{raw} is in the kept check"
        assert raw not in kept.stdout + kept.stderr
    # The call and the reply that echoes it are in the check.
    assert "/anything/quote" in text
    with outbound.upstream.paused():
        verdicts = outbound.json("check", row["id"])
    assert verdicts[0]["verdict"] == "same", verdicts


def test_a_request_pending_at_a_kill_waits_in_replay_and_its_read_timeout_fixes_it(outbound):
    app = outbound.start()
    waiting = threading.Thread(target=_ignore, args=(app.request, "/wait", None, 5), daemon=True)
    waiting.start()
    # The request now waits for the upstream, which answers after 10 s.
    time.sleep(1)
    app.stop(signal.SIGKILL)
    outbound.start()
    crash = outbound.capture_of("GET /wait")
    assert crash["error"].startswith("crashed"), crash
    with outbound.upstream.paused():
        report = outbound.json(crash["id"])
        assert report["verdict"] == "still_fails", report
        _edit(outbound, "    limit = None  # NO LIMIT", "    limit = 0.3")
        report = outbound.json(crash["id"])
        assert report["verdict"] == "fixed", report


def _ignore(work, *args) -> None:
    with contextlib.suppress(OSError):
        work(*args)


@pytest.mark.parametrize("fault", ["begin", "effect", "end", "sink"])
def test_a_fault_of_the_engine_never_changes_an_outbound_result(outbound, fault):
    app = outbound.start({"REPROIT_FAULT": fault})
    status, body = app.request("/quote/mug?discount=10")
    assert (status, json.loads(body)) == (200, {"item": "mug", "total": 9000})
    assert app.request("/quote/pen?discount=0")[0] == 500
    status, body = app.request("/sync-shapes")
    assert status == 200 and json.loads(body)["put"]["data"] == "plain words", body
    status, body = app.request("/down")
    assert (status, json.loads(body)) == (200, {"error": "ConnectError", "port": 1})
    assert app.process.poll() is None, app.stderr()


def test_seeded_replay_serves_outbound_calls_from_the_capture_and_takes_an_answer(outbound):
    app = outbound.start()
    assert app.request("/quote/pen?discount=0")[0] == 500
    app.stop()
    failure = _failure(outbound)
    with outbound.upstream.paused():
        before = outbound.cli("check", "--seeded", failure["id"], ok=False)
        assert "still_fails (seeded)" in before.stdout + before.stderr, before
        _edit(outbound, BUG, FIX)
        after = outbound.cli("check", "--seeded", failure["id"], ok=False)
        assert "fixed (seeded)" in after.stdout + after.stderr, after
        # A fix that makes a new outbound call stops at it, and an answer
        # for that call proves the fix.
        _edit(outbound, FIX, FIX_WITH_CALL)
        stopped = outbound.cli("check", "--json", failure["id"], ok=False)
        [verdict] = json.loads(stopped.stdout or "[]")
        assert verdict["verdict"] == "diverged", stopped
        assert verdict["stopped_at"]["kind"] == "http", verdict
        answer = outbound.dir / "fee.json"
        fee = {"status": 200, "headers": [["content-type", "application/json"]]}
        fee["body"] = {"encoding": "json", "value": {"fee": 5}}
        answer.write_text(json.dumps({"ok": fee}), encoding="utf-8")
        key = verdict["stopped_at"]["call_key"]
        ported = outbound.cli("keep", failure["id"], "--answer", key, str(answer), ok=False)
        shown = ported.stdout + ported.stderr
        assert ported.returncode == 0, shown
        # The capture uses no store, so the answer replays strict.
        assert "fixed (1 answered call: GET" in shown and "/anything/fee" in shown, shown
        kept = outbound.cli("check", ok=False)
        assert kept.returncode == 0, kept.stdout + kept.stderr
