"""Golden flow with the real `reproit` binary, real Postgres, Redis, and a mock HTTP upstream."""

from __future__ import annotations

import http.server
import json
import os
import random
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
import uuid
from collections.abc import Callable, Iterator
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

import psycopg
import pytest
import redis
from nacl.bindings import crypto_aead_xchacha20poly1305_ietf_decrypt as xchacha_open

SDK = Path(__file__).resolve().parents[1]
REPO = SDK.parents[1]
REPROIT = os.environ.get("REPROIT_BIN") or str(REPO / "target/debug/reproit")
SERVICES = REPO / "scripts/e2e-services.sh"
BUGGY = (SDK / "tests/fixtures/app.py").read_text()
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


def fetch(port: int, path: str, body: bytes | None = None) -> int:
    """The status of a GET, or a POST of `body`, to the app, bypassing any proxy in the test
    environment."""
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        return opener.open(f"http://127.0.0.1:{port}{path}", body, timeout=30).status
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


def run_proxy(project: Path, env: dict[str, str], drive: Callable[[int], None]) -> str:
    """Run `reproit proxy` and `drive(port)` once the app answers, then stop it with SIGTERM.
    Returns the proxy's stderr, which holds the record stats line."""
    # A file, not a pipe: 100 app tracebacks fill a pipe that nobody reads until the end.
    with tempfile.TemporaryFile("w+") as err:
        proxy = subprocess.Popen(
            [REPROIT, "proxy", "--", *APP_ARGV], cwd=project, env=env, text=True,
            start_new_session=True, stdout=subprocess.DEVNULL, stderr=err,
        )  # fmt: skip
        try:
            port = int(env["PORT"])
            for _ in range(600):
                if proxy.poll() is not None:
                    err.seek(0)
                    pytest.fail(f"reproit proxy exited early: {err.read()[-4000:]}")
                try:
                    fetch(port, "/")
                    break
                except OSError:
                    time.sleep(0.1)
            drive(port)
            proxy.send_signal(signal.SIGTERM)
            proxy.wait(timeout=LIMIT_S)
        finally:
            if proxy.poll() is None:
                os.killpg(proxy.pid, signal.SIGKILL)
        err.seek(0)
        return err.read()


def record_stats(log: str) -> dict[str, Any]:
    stats = next(ln for ln in log.splitlines() if ln.startswith("{") and '"record"' in ln)
    record: dict[str, Any] = json.loads(stats)["record"]
    return record


def offline(env: dict[str, str]) -> dict[str, str]:
    """`env` without the upstream URLs, so a replay that reaches for one fails to connect."""
    return {k: v for k, v in env.items() if k not in ("DATABASE_URL", "REDIS_URL")}


def record(project: Path, env: dict[str, str]) -> None:
    """Hit the buggy and the good order through `reproit proxy`."""

    def drive(port: int) -> None:
        assert fetch(port, "/orders/7") == 500
        assert fetch(port, "/orders/8") == 200

    run_proxy(project, env, drive)


def free_port() -> int:
    """A port for the app, from the range of `free_port` in scripts/e2e-services.sh: the OS never
    gives it to a `listen(0)` of the proxy or to a connection before the app binds it."""
    for port in random.sample(range(2000, 10000), 200):
        with socket.socket() as sock:
            try:
                sock.bind(("127.0.0.1", port))
            except OSError:
                continue
            return port
    pytest.fail("no free port from 2000 to 9999")


def init_project(
    tmp_path: Path, urls: dict[str, str], source: str, dedup: bool = True
) -> tuple[Path, dict[str, str]]:
    """A project that runs `source` as app.py, with `reproit init` done and a free app port.
    Without `dedup`, failures on routes that differ only by ID (/o/1, /o/2) are all captured."""
    project = tmp_path / "project"
    project.mkdir()
    (project / "app.py").write_text(source)
    base = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy")}
    assert reproit(project, "init", "--", *APP_ARGV, env=base).returncode == 0
    config = project / ".reproit/config.toml"
    pattern = r'(control|http|postgres|redis) = "127\.0\.0\.1:\d+"'
    toml = re.sub(pattern, r'\1 = "127.0.0.1:0"', config.read_text())
    config.write_text(toml if dedup else toml + "\n[record]\ncooldown_secs = 0\n")
    return project, {**base, **urls, "PORT": str(free_port())}


def test_golden_flow(tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]]) -> None:
    urls, stop_upstreams = stack
    project, env = init_project(tmp_path, urls, BUGGY)
    record(project, env)
    stop_upstreams()  # zero upstreams from here on
    bugs = json.loads(reproit(project, "bugs", "--json", env=env).stdout)["bugs"]
    assert len(bugs) == 1
    cid = bugs[0]["id"]
    no_upstreams = offline(env)

    def replay() -> dict[str, Any]:
        report: dict[str, Any] = json.loads(
            reproit(project, cid, "--json", env=no_upstreams).stdout
        )
        assert report["upstream_sockets"] == 0
        return report

    report = replay()
    assert report["result"] == "still_fails"
    assert report["error"]["kind"] == "TypeError"
    (project / "app.py").write_text(FIXED)
    assert replay()["result"] == "fixed"
    assert reproit(project, "keep", cid, env=no_upstreams).returncode == 0
    check = reproit(project, "check", env=no_upstreams)
    assert check.returncode == 0 and "PASS" in check.stdout
    (project / "app.py").write_text(BUGGY)
    check = reproit(project, "check", env=no_upstreams)
    assert check.returncode == 1 and "REGRESSION" in check.stdout


def run_overlap(project: Path, env: dict[str, str]) -> int:
    """Run the app, send two requests at once, stop the proxy. Returns `dropped_ambiguous`."""

    def drive(port: int) -> None:
        with ThreadPoolExecutor(2) as pool:
            codes = list(pool.map(lambda n: fetch(port, f"/o/{n}"), [1, 2]))
        assert codes == [500, 500]

    dropped: int = record_stats(run_proxy(project, env, drive))["dropped_ambiguous"]
    return dropped


def capture_calls(project: Path, cid: str) -> list[dict[str, Any]]:
    """The calls of a sealed capture (RPIT1, nonce, XChaCha20)."""
    key = bytes.fromhex((project / ".reproit/local.key").read_text().strip())
    sealed = (project / f".reproit/captures/{cid}.cap").read_bytes()
    plain = xchacha_open(sealed[29:], None, sealed[5:29], key)
    return [effect["call"] for effect in json.loads(plain)["effects"]]


def pg_sql(project: Path, cid: str) -> list[str]:
    """The SQL of the executed Postgres steps in a sealed capture."""
    calls = capture_calls(project, cid)
    steps = [step for call in calls for step in call.get("postgres", {}).get("steps", [])]
    return [step["sql"] for step in steps if step["execute"]]


def test_concurrent_requests_need_the_tagger(
    tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]]
) -> None:
    project, env = init_project(
        tmp_path, stack[0], (SDK / "tests/fixtures/overlap_app.py").read_text(), dedup=False
    )
    assert run_overlap(project, {**env, "NO_TAG": "1"}) == 2  # The negative control.
    shutil.rmtree(project / ".reproit/captures", ignore_errors=True)
    assert run_overlap(project, env) == 0
    bugs = json.loads(reproit(project, "bugs", "--json", env=env).stdout)["bugs"]
    assert sorted(b["target"] for b in bugs) == ["/o/1", "/o/2"]
    for bug in bugs:
        mark, other = (f"mark{n}" for n in (bug["target"][-1], 3 - int(bug["target"][-1])))
        sql = pg_sql(project, bug["id"])
        assert len([q for q in sql if mark in q]) == 2, sql
        assert not any(other in q for q in sql), sql


def test_an_oversized_upload_never_leaks_into_another_capture(
    tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]]
) -> None:
    project, env = init_project(
        tmp_path, stack[0], (SDK / "tests/fixtures/upload_app.py").read_text(), dedup=False
    )
    rounds = 5

    def drive(port: int) -> None:
        big = b"x" * (4 * 1024 * 1024 + 1)
        with ThreadPoolExecutor(2) as pool:
            for n in range(rounds):
                failed = pool.submit(fetch, port, f"/fail/{n}")
                assert fetch(port, f"/upload/{n}", big) == 200
                assert failed.result() == 500
        assert fetch(port, "/upload/9?error=1", big) == 500

    stats = record_stats(run_proxy(project, env, drive))
    bugs = json.loads(reproit(project, "bugs", "--json", env=env).stdout)["bugs"]
    held = {b["target"]: json.dumps(capture_calls(project, b["id"])) for b in bugs}
    assert sorted(held) == [f"/fail/{n}" for n in range(rounds)]
    for n in range(rounds):
        text = held[f"/fail/{n}"]
        assert len(set(re.findall(rf"fail{n}", text))) == 1 and "upload" not in text, text
    # Each capture survives, and the failed upload is counted.
    assert (stats["captures"], stats["dropped_ambiguous"]) == (rounds, 0), stats
    assert stats["dropped_too_large"] == 1, stats


def run_checkouts(project: Path, env: dict[str, str]) -> dict[str, Any]:
    """Health checks every 15 ms and 10 checkouts in overlapping pairs. Returns the record stats."""

    def drive(port: int) -> None:
        stop, health = threading.Event(), []

        def ping() -> None:
            while not stop.wait(0.015):
                health.append(fetch(port, "/health"))

        pinger = threading.Thread(target=ping)
        pinger.start()
        try:
            with ThreadPoolExecutor(2) as pool:
                paths = [f"/checkout/{n}" for n in range(1, 11)]
                codes = list(pool.map(lambda p: fetch(port, p), paths))
        finally:
            stop.set()
            pinger.join()
        assert codes == [500] * 10
        assert len(health) > 5 and set(health) == {200}, health

    return record_stats(run_proxy(project, env, drive))


def test_checkouts_under_health_traffic_keep_every_capture(
    tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]]
) -> None:
    project, env = init_project(
        tmp_path, stack[0], (SDK / "tests/fixtures/checkout_app.py").read_text(), dedup=False
    )
    untagged = run_checkouts(project, {**env, "NO_REDIS_TAG": "1"})  # The negative control.
    assert untagged["dropped_ambiguous"] > 0 and list(untagged["ambiguous_by_protocol"]) == [
        "redis"
    ]
    shutil.rmtree(project / ".reproit/captures", ignore_errors=True)
    tagged = run_checkouts(project, env)
    print(f"without the Redis tagger: {untagged}\nwith the Redis tagger: {tagged}")
    assert (tagged["dropped_ambiguous"], tagged["captures"]) == (0, 10), tagged
    bugs = json.loads(reproit(project, "bugs", "--json", env=env).stdout)["bugs"]
    assert sorted(b["target"] for b in bugs) == sorted(f"/checkout/{n}" for n in range(1, 11))
    for bug in bugs:
        n = bug["target"].rsplit("/", 1)[1]
        calls = capture_calls(project, bug["id"])
        keys = [
            c["redis"]["args"][1]["text"]
            for c in calls
            if len(c.get("redis", {}).get("args", [])) > 1
        ]
        assert sorted(keys) == [f"cart:{n}", f"cart:{n}", f"rl:{n}"], (bug["target"], keys)


def run_paths(project: Path, env: dict[str, str], paths: list[str], workers: int) -> dict[str, Any]:
    """Run the app, GET `paths` with `workers` at once, stop the proxy. Returns the record stats."""

    def drive(port: int) -> None:
        with ThreadPoolExecutor(workers) as pool:
            codes = list(pool.map(lambda p: fetch(port, p), paths))
        assert codes == [500 if "fail" in p else 200 for p in paths], codes

    return record_stats(run_proxy(project, env, drive))


def test_int_array_pool_keeps_captures_and_replays_warm_offline(
    tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]]
) -> None:
    # asyncpg's untagged `int[]` type lookup on each new pool connection must not make concurrent
    # ops ambiguous. A request on a warm connection must also not replay as diverged in a fresh
    # process, where the driver looks the type up again.
    urls, stop_upstreams = stack
    project, env = init_project(tmp_path, urls, (SDK / "tests/fixtures/pool_app.py").read_text())
    paths = [f"/{'fail' if n % 2 else 'sum'}/{n}" for n in range(200)]
    busy = run_paths(project, {**env, "POOL_SIZE": "10"}, paths, workers=32)
    assert busy["dropped_ambiguous"] == 0, busy
    shutil.rmtree(project / ".reproit/captures", ignore_errors=True)
    env = {**env, "POOL_SIZE": "1"}
    warm = run_paths(project, env, ["/sum/1", "/fail/2"], workers=1)
    assert warm["captures"] == 1, warm
    stop_upstreams()
    [bug] = json.loads(reproit(project, "bugs", "--json", env=env).stdout)["bugs"]
    report = json.loads(reproit(project, bug["id"], "--json", env=offline(env)).stdout)
    assert (report["result"], report["upstream_sockets"]) == ("still_fails", 0), report
    assert report["error"]["kind"] == "IndexError", report


def test_pool_reset_callback_keeps_every_capture(
    tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]]
) -> None:
    # The pool runs `reset=` in a worker with no op, while other requests are in flight.
    source = (SDK / "tests/fixtures/reset_app.py").read_text()
    project, env = init_project(tmp_path, stack[0], source, dedup=False)
    paths = [f"/{'fail' if n % 2 else 'ok'}/{n}" for n in range(80)]
    stats = run_paths(project, env, paths, workers=8)
    assert (stats["dropped_ambiguous"], stats["captures"]) == (0, 40), stats
    bugs = json.loads(reproit(project, "bugs", "--json", env=env).stdout)["bugs"]
    for bug in bugs:
        calls = json.dumps(capture_calls(project, bug["id"]))
        assert re.findall(r"mark\d+", calls) == [f"mark{bug['target'].rsplit('/', 1)[1]}"], calls


@pytest.mark.parametrize("driver", ["asyncpg", "psycopg"])
def test_sqlalchemy_reused_statements_take_the_current_op(
    tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]], driver: str
) -> None:
    # The SQLAlchemy asyncpg dialect caches each prepared statement per connection. A reused
    # statement must take the tag of the current op. With the tag of an earlier op, its Bind
    # and Execute go to that old op or to none (`dropped_unattributed`). With psycopg, SQLAlchemy
    # looks up `hstore` inside a savepoint on each new connection, so a fresh replay process sends
    # SAVEPOINT and RELEASE calls that the capture of a warm connection does not hold.
    urls, stop_upstreams = stack
    urls = {**urls, "DRIVER": driver}
    project, env = init_project(
        tmp_path, urls, (SDK / "tests/fixtures/sqla_app.py").read_text(), dedup=False
    )
    routes = ["item", "stream"]
    paths = [f"/{routes[n % 2]}/{7 if n % 4 < 2 else 8}" for n in range(120)]

    def drive(port: int) -> None:
        with ThreadPoolExecutor(8) as pool:
            codes = list(pool.map(lambda p: fetch(port, p), paths))
        assert codes == [500 if p.endswith("/7") else 200 for p in paths], codes

    stats = record_stats(run_proxy(project, env, drive))
    assert (stats["dropped_unattributed"], stats["dropped_ambiguous"]) == (0, 0), stats
    assert stats["captures"] == 60, stats
    bugs = json.loads(reproit(project, "bugs", "--json", env=env).stdout)["bugs"]
    for bug in bugs:
        sql = [q for q in pg_sql(project, bug["id"]) if "orders" in q]
        assert len(sql) == 1, sql
    stop_upstreams()
    # SQLAlchemy names a psycopg server-side cursor after a memory address, so `/stream` diverges.
    for bug in [b for b in bugs if driver == "asyncpg" or "/item/" in b["target"]][:3]:
        report = json.loads(reproit(project, bug["id"], "--json", env=offline(env)).stdout)
        assert (report["result"], report["upstream_sockets"]) == ("still_fails", 0), report


def test_an_asyncpg_cursor_replays(
    tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]]
) -> None:
    source = (SDK / "tests/fixtures/cursor_app.py").read_text()
    project, env = init_project(tmp_path, stack[0], source)
    stats = run_paths(project, env, ["/fail"], workers=1)
    assert stats["captures"] == 1, stats
    stack[1]()
    [bug] = json.loads(reproit(project, "bugs", "--json", env=env).stdout)["bugs"]
    out = reproit(project, bug["id"], "--json", env=offline(env))
    report = json.loads(out.stdout)
    assert (report["result"], report["error"]["message"]) == (
        "still_fails",
        "no stock of lamp",
    ), report


def create_answering(project: Path, env: dict[str, str], spec: dict[str, Any]) -> Any:
    """`reproit create`, with the suggested reply for each call that diverges."""
    for _ in range(8):
        (project / "spec.json").write_text(json.dumps(spec))
        out = reproit(project, "create", "spec.json", "--json", env=env)
        if out.returncode != 3:
            return out
        spec["calls"].update(json.loads(out.stdout)["snippet"])
    raise AssertionError(f"create still diverges: {spec}")


def test_create_refuses_a_failure_from_guessed_parameter_types(
    tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]]
) -> None:
    # asyncpg declares no parameter types. If replay describes the UUID parameter as text,
    # asyncpg cannot encode the UUID. `create` must not seal that 500 as the bug.
    urls, stop_upstreams = stack
    project, env = init_project(tmp_path, urls, (SDK / "tests/fixtures/pool_app.py").read_text())
    stop_upstreams()
    env = {
        **offline(env),
        "DATABASE_URL": "postgres://app:secret@127.0.0.1:1/shop",
        "POOL_SIZE": "1",
    }
    spec = {"request": {"method": "GET", "path": f"/orders/{uuid.uuid4()}"}, "calls": {}}
    refused = create_answering(project, env, spec)
    assert refused.returncode == 2 and "replay guessed text" in refused.stderr, refused
    # The control: a text parameter binds, so its failure is the authored one.
    spec = {"request": {"method": "GET", "path": "/named/lamp"}, "calls": {}}
    created = create_answering(project, env, spec)
    assert created.returncode == 0 and json.loads(created.stdout)["result"] == "created", created
