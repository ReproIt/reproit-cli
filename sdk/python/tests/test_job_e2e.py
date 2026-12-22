"""A queue worker with the real `reproit` binary, real Postgres, and real Redis."""

from __future__ import annotations

import json
import os
import signal
import subprocess
import tempfile
from collections.abc import Callable
from pathlib import Path
from typing import Any

import redis

from test_e2e import (
    APP_ARGV,
    LIMIT_S,
    REPROIT,
    SDK,
    init_project,
    offline,
    record_stats,
    reproit,
    stack,  # noqa: F401  (a fixture)
)

BUGGY = (SDK / "tests/fixtures/worker_app.py").read_text()
FIXED = BUGGY.replace("price_cents - discount", "(price_cents or 0) - discount")


def run_worker(project: Path, env: dict[str, str], orders: list[int]) -> dict[str, Any]:
    """Queue a message per order, run the worker under `reproit proxy` until it did them all,
    then stop it. Returns the record stats."""
    queue = redis.Redis.from_url(env["QUEUE_URL"])
    for order_id in orders:
        queue.rpush("jobs", json.dumps({"id": f"m-{order_id}", "order_id": order_id}))
    with tempfile.TemporaryFile("w+") as err:
        proxy = subprocess.Popen(
            [REPROIT, "proxy", "--", *APP_ARGV], cwd=project, env=env, text=True,
            start_new_session=True, stdout=subprocess.DEVNULL, stderr=err,
        )  # fmt: skip
        try:
            for _ in orders:
                assert queue.blpop(["done"], timeout=60), "the worker did not finish a job"
            proxy.send_signal(signal.SIGTERM)
            proxy.wait(timeout=LIMIT_S)
        finally:
            if proxy.poll() is None:
                os.killpg(proxy.pid, signal.SIGKILL)
        err.seek(0)
        return record_stats(err.read())


def test_worker_failure_and_sampled_success_replay_offline(
    tmp_path: Path,
    stack: tuple[dict[str, str], Callable[[], None]],  # noqa: F811
) -> None:
    urls, stop_upstreams = stack
    project, env = init_project(tmp_path, urls, BUGGY)
    config = project / ".reproit/config.toml"
    config.write_text(config.read_text() + "\n[record]\nsample_success_cooldown_secs = 3600\n")
    env["QUEUE_URL"] = urls["REDIS_URL"] + "/1"
    stats = run_worker(project, env, [8, 7])
    assert stats["captures"] == 2, stats
    stop_upstreams()  # Also stops the queue.
    offline_env = offline(env)

    def run(*args: str) -> subprocess.CompletedProcess[str]:
        return reproit(project, *args, env=offline_env)

    def ids(*args: str) -> set[str]:
        return {row["id"] for row in json.loads(run("list", "--json", *args).stdout)["bugs"]}

    def replay(cid: str) -> dict[str, Any]:
        out = run(cid, "--json")
        report: dict[str, Any] = json.loads(out.stdout)
        assert report["upstream_sockets"] == 0, (report, out.stderr)
        return report

    [success] = ids("--success")
    [bug] = ids("--all") - {success}

    report = replay(bug)
    assert (report["result"], report["error"]["kind"]) == ("still_fails", "TypeError"), report
    assert replay(success)["result"] == "pass"
    (project / "app.py").write_text(FIXED)
    assert replay(bug)["result"] == "fixed"
    for cid in (bug, success):
        assert run("keep", cid).returncode == 0
    check = run("check")
    assert check.returncode == 0 and "PASS (2 checks)" in check.stdout, check.stdout

    (project / "app.py").write_text(FIXED.replace('"total": total', '"total": total + 1'))
    changed = replay(success)
    assert changed["result"] == "regression", changed
    [field] = changed["behavior"]["fields"]
    assert (field["path"], field["recorded"], field["replayed"]) == ("$.total", 4900, 4901)

    (project / "app.py").write_text(BUGGY)
    check = run("check")
    assert check.returncode == 1 and f"REGRESSION [bug] {bug}" in check.stdout, check.stdout
