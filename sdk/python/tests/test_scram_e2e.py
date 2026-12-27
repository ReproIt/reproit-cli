"""A request that logs in with SCRAM replays with the real `reproit` binary."""

from __future__ import annotations

import json
from collections.abc import Callable
from pathlib import Path

import psycopg

from test_e2e import SDK, fetch, init_project, offline, reproit, run_proxy, stack

__all__ = ["stack"]  # The fixture.


def test_a_scram_login_in_the_request_replays(
    tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]]
) -> None:
    urls, stop_upstreams = stack
    with psycopg.connect(urls["DATABASE_URL"], autocommit=True) as pg:
        pg.execute("CREATE TABLE seen (token bytea, hex text, a uuid, b uuid, at float8[])")
    source = (SDK / "tests/fixtures/scram_app.py").read_text()
    project, env = init_project(tmp_path, urls, source)

    def drive(port: int) -> None:
        assert fetch(port, "/orders/7") == 500

    run_proxy(project, env, drive)
    stop_upstreams()
    [bug] = json.loads(reproit(project, "bugs", "--json", env=env).stdout)["bugs"]

    def replay() -> tuple[str, int]:
        out = reproit(project, bug["id"], "--json", env=offline(env))
        report = json.loads(out.stdout)
        return report["result"], report["upstream_sockets"]

    assert replay() == ("still_fails", 0)
    (project / "app.py").write_text(source.replace("int(price) * 2", "int(price or 0) * 2"))
    assert replay() == ("fixed", 0)
