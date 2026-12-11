"""redis-py: real round trips against Redis 7, strict and seeded replay with
the real CLI, masking, and fail open. Redis is REPROIT_TEST_REDIS_URL or a
Docker container of this session. Seeded replay needs Docker: the CLI starts
its own seeded Redis there."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
import threading
import uuid
from pathlib import Path

import pytest
import redis
from conftest import make_project, stop_apps, wait_until

IMAGE = "docker.io/library/redis:7-alpine"
DOCKER_S = 120
EMAIL = "alice@corp.example"
# A capture stores a JSON request body with sorted keys, so replay gives the app
# the body in that order. The app caches the body as it got it, so the keys
# are sorted here: then the cache write of replay is the recorded one.
PRODUCT = {"id": 1, "name": "Mug", "owner": EMAIL, "price_cents": 1200, "stock": None}
STOCK_FIX = ("    left = int(count)  # BUG", "    left = int(count or 0)")
LABEL_FIX = (
    '    stock = product["stock"]',
    '    stock = product["stock"]\n'
    "    if stock is None:\n"
    '        stock = int(await clients["a"].get(f"stock:{pid}") or 0)',
)
TAKE_FIX = (
    '    await a.set("lamp:stock", left - 1)  # TAKE',
    '    if await a.decr("lamp:stock") < 0:\n'
    '        return JSONResponse({"error": "sold out"}, status_code=409)',
)


def _docker(*args: str) -> str:
    done = subprocess.run(
        ["docker", *args], capture_output=True, text=True, timeout=DOCKER_S, check=False
    )
    assert done.returncode == 0, f"docker {' '.join(args)}: {done.stderr}"
    return done.stdout.strip()


@pytest.fixture(scope="session")
def redis_url():
    url = os.environ.get("REPROIT_TEST_REDIS_URL")
    if url:
        yield url
        return
    if shutil.which("docker") is None:
        pytest.skip("needs Docker or REPROIT_TEST_REDIS_URL")
    name = f"reproit-pytest-python-redis-{uuid.uuid4().hex[:8]}"
    _docker("run", "-d", "--rm", "--name", name, "-p", "127.0.0.1::6379", IMAGE)
    try:
        port = _docker("port", name, "6379/tcp").splitlines()[0].rsplit(":", 1)[1]
        url = f"redis://127.0.0.1:{port}/0"
        wait_until("Redis answers", lambda: _pings(url))
        yield url
    finally:
        subprocess.run(["docker", "rm", "-f", name], capture_output=True, timeout=DOCKER_S)


@pytest.fixture(scope="session")
def seeded_tmp():
    """The temporary folder of the CLI. Its shared seeded servers are named
    after folders here, so the session removes only its own."""
    # Short: the CLI makes its sockets here, and a socket path has a limit.
    folder = Path(tempfile.mkdtemp(prefix="r"))
    yield folder
    for found in folder.glob("reproit-seeded-s-*"):
        name = "reproit-seeded-" + found.name.removeprefix("reproit-seeded-s-")
        subprocess.run(["docker", "rm", "-f", "-v", name], capture_output=True, timeout=DOCKER_S)
    shutil.rmtree(folder, ignore_errors=True)


def _pings(url: str) -> bool:
    try:
        return redis.Redis.from_url(url, socket_timeout=1).ping()
    except redis.RedisError:
        return False


@pytest.fixture
def shop(tmp_path: Path, redis_url: str, seeded_tmp: Path):
    client = redis.Redis.from_url(redis_url)
    client.flushdb()
    made = make_project(tmp_path, "cache", {"REDIS_URL": redis_url, "TMPDIR": str(seeded_tmp)})
    made.redis = client
    yield made
    stop_apps(made)
    client.close()


def _ids(rows: list[dict], routes: tuple[str, ...]) -> list[str]:
    return [row["id"] for route in routes for row in rows if row["route"] == route]


def test_replies_keep_their_types_and_replay_the_same(shop):
    app = shop.start()
    paths = ("/types", "/pipeline", "/errors", "/sync")
    bodies = {path: app.request(path) for path in paths}
    app.stop()
    assert all(status == 200 for status, _ in bodies.values()), bodies
    types = json.loads(bodies["/types"][1])
    assert types["get"] == ["bytes", repr("héllo".encode())]
    assert types["missing"] == ["NoneType", "None"]
    assert types["hgetall"] == ["dict", [["b'b'", ["bytes", "b'2'"]], ["b'a'", ["bytes", "b'1'"]]]]
    assert types["zrange"][1][0] == ["tuple", [["bytes", "b'low'"], ["float", "1.5"]]]
    assert types["getbin"] == ["bytes", repr(b"\xff\x00\x01")]
    assert types["text"] == ["str", repr("héllo")]
    assert types["resp3set"][0] == "set" and types["resp3score"] == ["float", "1.5"]
    pipeline = json.loads(bodies["/pipeline"][1])
    assert pipeline["plain"][1][2][0] == "ResponseError", pipeline
    assert pipeline["refused"][1].startswith("Command # 2 (HGET p:k f) of pipeline"), pipeline
    errors = json.loads(bodies["/errors"][1])
    assert errors["script"][0] == "NoScriptError", errors
    rows = shop.captures(len(paths))
    verdicts = _check(shop, *_ids(rows, tuple(f"GET {path}" for path in paths)))
    assert [(v["verdict"], v["seeded"]) for v in verdicts] == [("same", False)] * 4, verdicts


def test_a_failing_request_replays_as_still_fails_and_the_fix_as_fixed(shop):
    app = shop.start()
    assert app.request("/stock/lamp")[0] == 500
    app.stop()
    failure = shop.capture_of("GET /stock/{item}")
    assert failure["error"].startswith("TypeError"), failure
    effects = _target_effects(shop, failure["id"])
    get = next(effect for effect in effects if effect["kind"] == "cache")
    assert get["call"] == {"command": "GET", "args": ["stock:lamp"]}, get
    report = shop.json(failure["id"])
    assert (report["verdict"], report["seeded"]) == ("still_fails", False), report
    shop.fix(*STOCK_FIX)
    report = shop.json(failure["id"])
    assert (report["verdict"], report["seeded"]) == ("fixed", False), report


def _check(shop, *args: str) -> list[dict]:
    """The verdicts of `reproit check`, which exits with 1 when a failure
    still fails. A check that could not run has an error, not a verdict."""
    done = shop.cli("check", "--json", *args, ok=False)
    verdicts = json.loads(done.stdout)
    assert all("verdict" in each for each in verdicts), done.stdout + done.stderr
    return verdicts


def _capture_text(shop, capture_id: str) -> str:
    kept = shop.cli("keep", capture_id)
    assert kept.returncode == 0
    return (shop.dir / "reproit" / "kept" / f"{capture_id}.json").read_text(encoding="utf-8")


def _target_effects(shop, capture_id: str) -> list[dict]:
    return json.loads(_capture_text(shop, capture_id))["target"]["effects"]


def _record_label_failure(shop) -> dict:
    app = shop.start()
    assert app.request("/products", PRODUCT)[0] == 200
    assert app.request("/products/1/label")[0] == 500
    app.stop()
    return shop.capture_of("GET /products/{pid}/label")


def test_values_are_masked_as_the_nodejs_adapter_masks_them(shop):
    config = shop.dir / "reproit.toml"
    text = config.read_text(encoding="utf-8")
    assert '\nfields = ["$.email",' in text, text
    config.write_text(text.replace('\nfields = ["$.email",', '\nfields = ["$.name", "$.email",'))
    failure = _record_label_failure(shop)
    added = next(row for row in shop.captures(2) if row["route"] == "POST /products")
    for capture_id in (failure["id"], added["id"]):
        text = _capture_text(shop, capture_id)
        assert EMAIL not in text and '"Mug' not in text, text
    effects = _target_effects(shop, failure["id"])
    get, hgetall = (e for e in effects if e["kind"] == "cache")
    cached = get["result"]["ok"]
    assert cached.startswith('{"id": 1, "name": "redacted-'), cached
    assert hgetall["call"]["command"] == "HGETALL"
    assert list(hgetall["result"]["ok"]) == ["email"], hgetall
    verdicts = _check(shop, failure["id"], added["id"])
    assert [(v["verdict"], v["seeded"]) for v in verdicts] == [
        ("still_fails", False),
        ("same", False),
    ], verdicts


@pytest.mark.parametrize("fault", ["begin", "effect", "end", "sink"])
def test_a_fault_of_the_engine_never_changes_a_redis_result(shop, fault):
    paths = ("/types", "/pipeline", "/errors", "/sync")
    expected = _bodies(shop.start(), paths)
    shop.apps[-1].stop()
    shop.redis.flushdb()
    app = shop.start({"REPROIT_FAULT": fault})
    assert _bodies(app, paths) == expected
    assert app.request("/stock/lamp")[0] == 500
    assert app.process.poll() is None, app.stderr()


def _bodies(app, paths) -> dict:
    found = {}
    for path in paths:
        status, body = app.request(path)
        found[path] = (status, json.loads(body))
    # The counters differ between runs, not their types.
    for key in ("incr",):
        found["/types"][1].pop(key, None)
    found["/sync"][1].pop("incr", None)
    return found


def test_seeded_replay_seeds_the_read_keys_and_proves_a_fix(shop):
    failure = _record_label_failure(shop)
    report = _check(shop, "--seeded", failure["id"])[0]
    assert (report["verdict"], report["seeded"]) == ("still_fails", True), report
    shop.fix(*LABEL_FIX)
    # The fix reads a key that the capture never read, so strict replay
    # cannot run it and the CLI runs seeded replay.
    report = shop.json(failure["id"])
    assert (report["verdict"], report["seeded"]) == ("fixed", True), report


def test_seeded_replay_of_a_recorded_race_still_fails_and_the_atomic_fix_passes(shop):
    shop.redis.set("lamp:stock", 3)
    app = shop.start()
    statuses: list[int] = []

    def take() -> None:
        statuses.append(app.request("/take", {})[0])

    takers = [threading.Thread(target=take) for _ in range(4)]
    for taker in takers:
        taker.start()
    for taker in takers:
        taker.join(timeout=30)
    assert sorted(statuses) == [201, 201, 201, 201], statuses
    failure = wait_until("a failure of the race", lambda: _failure_of(shop, "POST /take"))
    app.stop()
    report = _check(shop, "--seeded", failure["id"])[0]
    assert (report["verdict"], report["seeded"]) == ("still_fails", True), report
    shop.fix(*TAKE_FIX)
    report = _check(shop, "--seeded", failure["id"])[0]
    assert (report["verdict"], report["seeded"]) == ("fixed", True), report


def test_seeded_turns_do_not_use_up_the_thread_pool(shop):
    """Regression: each seeded turn waited in a thread of the default
    executor of asyncio, which has at most 32 threads, and the wait for the
    next operation holds one. Here 40 operations run at the same time, and
    the recorded order is the reverse of the start order, so 39 wait for one
    that starts last. As in trial 9 of the Node.js SDK, the turns stalled."""
    app = shop.start()
    calls = [
        threading.Thread(target=app.request, args=(f"/turn/{index}",), kwargs={"timeout": 60})
        for index in range(40)
    ]
    for call in calls:
        call.start()
    for call in calls:
        call.join(timeout=90)
    failure = wait_until("the failure of turn 0", lambda: _failure_of(shop, "GET /turn/{index}"))
    app.stop()
    report = _check(shop, "--seeded", failure["id"])[0]
    assert (report["verdict"], report["seeded"]) == ("still_fails", True), json.dumps(report)
    shop.fix("    if index == 0:  # TURN", "    if index < 0:")
    report = _check(shop, "--seeded", failure["id"])[0]
    assert (report["verdict"], report["seeded"]) == ("fixed", True), json.dumps(report)


def _failure_of(shop, route: str):
    rows = shop.json("bugs", "--captures")
    return next((r for r in rows if r["route"] == route and r["label"] == "failure"), None)
