"""Overlapping asyncpg requests on shared statements, through the real `reproit proxy`."""

from __future__ import annotations

import json
import re
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

import pytest
from nacl.bindings import crypto_aead_xchacha20poly1305_ietf_decrypt as xchacha_open

from test_carry_over import readable
from test_e2e import SDK, fetch, init_project, offline, record_stats, run_proxy, stack
from test_e2e import reproit as reproit_cli

__all__ = ["stack"]  # A fixture.


def capture_text(project: Path, cid: str) -> tuple[str, list[dict[str, Any]]]:
    """All of a capture as readable text, and its effects."""
    key = bytes.fromhex((project / ".reproit/local.key").read_text().strip())
    sealed = (project / f".reproit/captures/{cid}.cap").read_bytes()
    capture = json.loads(xchacha_open(sealed[29:], None, sealed[5:29], key))
    return readable(capture), capture["effects"]


@pytest.mark.parametrize("tls", ["disable", "require"])
def test_shared_statements_keep_the_rows_of_their_own_request(
    tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]], tls: str
) -> None:
    urls, stop_upstreams = stack
    source = (SDK / "tests/fixtures/hold_app.py").read_text()
    project, env = init_project(tmp_path, urls, source, dedup=False)
    env = {**env, "PG_SSL": tls}
    if tls == "require":
        # The test Postgres has no TLS. The proxy then offers it to the app only with this.
        config = project / ".reproit/config.toml"
        config.write_text(config.read_text().replace("[proxy]", '[proxy]\npostgres_tls = "off"'))
    count = 120

    def drive(port: int) -> None:
        with ThreadPoolExecutor(16) as pool:
            codes = list(pool.map(lambda n: fetch(port, f"/r/{n}"), range(count)))
        assert codes == [500 if n % 3 == 0 else 200 for n in range(count)], codes

    stats = record_stats(run_proxy(project, env, drive))
    dropped = {k: v for k, v in stats.items() if k.startswith("dropped") and v}
    assert (stats["captures"], dropped) == (count // 3, {}), stats
    bugs = json.loads(reproit_cli(project, "bugs", "--json", env=env).stdout)["bugs"]
    runs: list[bool] = []  # For each run of the pooled statement, whether it had a prepare.
    for bug in bugs:
        n = bug["target"].rsplit("/", 1)[1]
        text, effects = capture_text(project, bug["id"])
        assert set(re.findall(r"m\d+x", text)) == {f"m{n}x"}, bug["target"]
        for row in ("pooled", "cursor1", "cursor3", "shared"):
            assert f"m{n}x:{row}" in text, (bug["target"], row)
        for effect in effects:
            steps = effect["call"]["postgres"]["steps"]
            if any(s["execute"] and ":pooled" in s["sql"] for s in steps):
                runs.append(any(not s["execute"] for s in steps))
    # Three runs in each request. Only a new connection or a schema reload prepares.
    assert len(runs) == count and sum(runs) < len(runs) // 4, (sum(runs), len(runs))
    stop_upstreams()
    offline_env = {**offline(env), "PG_SSL": "disable"}  # Replay offers no TLS.
    for bug in bugs[:3]:
        out = reproit_cli(project, bug["id"], "--json", env=offline_env)
        report = json.loads(out.stdout)
        assert (report["result"], report["upstream_sockets"]) == ("still_fails", 0), report
