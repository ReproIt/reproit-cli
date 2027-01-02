"""Racing handlers that do not wait for the `start` reply, through the real `reproit proxy`."""

from __future__ import annotations

import json
import re
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from test_e2e import SDK, capture_calls, fetch, init_project, pg_sql, record_stats, run_proxy, stack
from test_e2e import reproit as reproit_cli

__all__ = ["stack"]  # A fixture.


def test_racing_requests_keep_their_own_calls(
    tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]]
) -> None:
    source = (SDK / "tests/fixtures/race_app.py").read_text()
    project, env = init_project(tmp_path, stack[0], source, dedup=False)
    count = 120

    def drive(port: int) -> None:
        with ThreadPoolExecutor(16) as pool:
            codes = list(pool.map(lambda n: fetch(port, f"/r/{n}"), range(count)))
        assert codes == [500 if n % 3 == 0 else 200 for n in range(count)], codes
        assert fetch(port, "/permit") == 200  # The handlers above did not all wait.

    stats = record_stats(run_proxy(project, env, drive))
    dropped = {k: v for k, v in stats.items() if k.startswith("dropped") and v}
    assert (stats["captures"], dropped) == (count // 3, {}), stats
    bugs = json.loads(reproit_cli(project, "bugs", "--json", env=env).stdout)["bugs"]
    assert sorted(b["target"] for b in bugs) == sorted(f"/r/{n}" for n in range(0, count, 3))
    for bug in bugs:
        n = bug["target"].rsplit("/", 1)[1]
        calls = capture_calls(project, bug["id"])
        urls = [c["http"]["url"].rsplit("/", 1)[1] for c in calls if "http" in c]
        marks = [mark for sql in pg_sql(project, bug["id"]) for mark in re.findall(r"mark\d+", sql)]
        assert (urls, marks) == ([n], [f"mark{n}"]), (bug["target"], calls)
