"""Golden flow with the real `reproit` binary, real Postgres, Redis, and a mock HTTP upstream."""

from __future__ import annotations

import http.server
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import psycopg
import pytest
import redis

SDK = Path(__file__).resolve().parents[1]
REPO = SDK.parents[1]
REPROIT = os.environ.get("REPROIT_BIN") or str(REPO / "target/debug/reproit")
SERVICES = REPO / "scripts/e2e-services.sh"
BUGGY = (SDK / "examples/app.py").read_text()
FIXED = BUGGY.replace("row[2] * rate", "(row[2] or 0) * rate")
APP_ARGV = [sys.executable, "app.py"]
LIMIT_S = 120


class Mock(http.server.BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        self.send_response(200)
        self.send_header("content-length", "13")
        self.end_headers()
        self.wfile.write(b'{"rate": 1.5}')

    def log_message(self, *args: Any) -> None:
        pass


def fetch(port: int, path: str) -> int:
    """The status of a GET to the app, bypassing any proxy in the test environment."""
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        return opener.open(f"http://127.0.0.1:{port}{path}", timeout=30).status
    except urllib.error.HTTPError as err:
        return err.code


def reproit(project: Path, *args: str, env: dict[str, str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [REPROIT, *args], cwd=project, env=env, text=True, capture_output=True, timeout=LIMIT_S
    )


@pytest.fixture
def stack() -> Iterator[tuple[dict[str, str], Callable[[], None]]]:
    """Real Postgres and Redis (seeded) plus the mock. Yields their URLs and a stop function."""
    if not Path(REPROIT).exists():
        pytest.fail(f"reproit binary missing at {REPROIT}: run `cargo build -p reproit-cli`")
    if not (shutil.which("initdb") and shutil.which("redis-server")):
        pytest.skip("postgres or redis binaries are not installed")
    # Short path: Postgres puts its Unix socket in this directory, and macOS caps that at 103 bytes.
    svc = Path(tempfile.mkdtemp(prefix="rpe2e", dir="/tmp")) / "svc"
    out = subprocess.run([SERVICES, "start", str(svc)], text=True, capture_output=True, check=True)
    urls = dict(line.split("=", 1) for line in out.stdout.splitlines() if "=" in line)
    mock = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Mock)
    threading.Thread(target=mock.serve_forever, daemon=True).start()

    def stop() -> None:
        mock.shutdown()
        subprocess.run([SERVICES, "stop", str(svc)], check=False)
        shutil.rmtree(svc.parent, ignore_errors=True)

    try:
        with psycopg.connect(urls["DATABASE_URL"], autocommit=True) as pg:
            pg.execute(
                "CREATE TABLE orders (id int primary key, item text not null, price_cents int)"
            )
            pg.execute("INSERT INTO orders VALUES (7,'lamp',NULL),(8,'desk',4900)")
        redis.Redis.from_url(urls["REDIS_URL"]).set("discount:7", "10")
        yield {**urls, "MOCK_URL": f"http://127.0.0.1:{mock.server_port}"}, stop
    finally:
        stop()


def record(project: Path, env: dict[str, str]) -> None:
    """Run `reproit proxy`, hit the buggy and the good order, then stop it with SIGTERM."""
    proxy = subprocess.Popen(
        [REPROIT, "proxy", "--", *APP_ARGV], cwd=project, env=env, text=True,
        start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )  # fmt: skip
    try:
        port = int(env["PORT"])
        for _ in range(600):
            assert proxy.poll() is None, "reproit proxy exited early"
            try:
                fetch(port, "/")
                break
            except OSError:
                time.sleep(0.1)
        assert fetch(port, "/orders/7") == 500
        assert fetch(port, "/orders/8") == 200
        proxy.send_signal(signal.SIGTERM)
        proxy.wait(timeout=LIMIT_S)
    finally:
        if proxy.poll() is None:
            os.killpg(proxy.pid, signal.SIGKILL)


def test_golden_flow(tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]]) -> None:
    urls, stop_upstreams = stack
    project = tmp_path / "project"
    project.mkdir()
    (project / "app.py").write_text(BUGGY)
    base = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy")}
    assert reproit(project, "init", "--", *APP_ARGV, env=base).returncode == 0
    config = project / ".reproit/config.toml"
    pattern = r'(control|http|postgres|redis) = "127\.0\.0\.1:\d+"'
    config.write_text(re.sub(pattern, r'\1 = "127.0.0.1:0"', config.read_text()))
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    env = {**base, **urls, "PORT": str(port)}
    record(project, env)
    stop_upstreams()  # zero upstreams from here on
    bugs = json.loads(reproit(project, "bugs", "--json", env=env).stdout)["bugs"]
    assert len(bugs) == 1
    cid = bugs[0]["id"]
    offline = {k: v for k, v in env.items() if k not in ("DATABASE_URL", "REDIS_URL")}

    def replay() -> dict[str, Any]:
        report: dict[str, Any] = json.loads(reproit(project, cid, "--json", env=offline).stdout)
        assert report["upstream_sockets"] == 0
        return report

    report = replay()
    assert report["result"] == "still_fails"
    assert report["error"]["kind"] == "TypeError"
    (project / "app.py").write_text(FIXED)
    assert replay()["result"] == "fixed"
    assert reproit(project, "keep", cid, env=offline).returncode == 0
    check = reproit(project, "check", env=offline)
    assert check.returncode == 0 and "PASS" in check.stdout
    (project / "app.py").write_text(BUGGY)
    check = reproit(project, "check", env=offline)
    assert check.returncode == 1 and "REGRESSION" in check.stdout
