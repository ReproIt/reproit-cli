"""Handlers that do not wait for the `start` reply, on each entry point."""

from __future__ import annotations

import importlib
import json
import re
import threading
import time
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

import reproit
from reproit import _nowait, _op
from reproit._client import Client
from test_breaker import BUDGET_S, FAST_S, Asgi, AsyncJob, Engine, Entry, Job, Wsgi, engine
from test_e2e import (
    SDK,
    capture_calls,
    fetch,
    init_project,
    pg_sql,
    record_stats,
    run_proxy,
    stack,
)
from test_e2e import reproit as reproit_cli

__all__ = ["engine", "stack"]  # Fixtures.

ENTRIES = [Asgi, Wsgi, Job, AsyncJob]
DELAY_S = 0.2


def starts(engine: Engine) -> list[object]:
    return [f.get("no_wait", "absent") for f in list(engine.frames) if f["t"] == "start"]


def settle(engine: Engine) -> None:
    """All frames are in, and the SDK has read the replies."""
    engine.wait_all_ended()
    time.sleep(0.05)


def wait_frames(engine: Engine, count: int) -> None:
    until = time.monotonic() + 5
    while len(engine.frames) < count:
        assert time.monotonic() < until, engine.frames
        time.sleep(0.01)


def allow(engine: Engine, entry: Entry) -> None:
    engine.grant = True
    entry.one()
    settle(engine)


@pytest.mark.parametrize("kind", ENTRIES)
def test_an_allowed_handler_runs_before_the_reply(
    engine: Engine, kind: Callable[[], Entry]
) -> None:
    entry = kind()
    try:
        allow(engine, entry)
        engine.awake = False
        assert entry.one() < FAST_S
        wait_frames(engine, 4)
        first, _, second, end = engine.frames
        assert (second["t"], end["t"], end["op"]) == ("start", "end", second["op"])
        assert starts(engine) == ["absent", True] and "no_wait" not in first
    finally:
        entry.close()


@pytest.mark.parametrize("kind", ENTRIES)
def test_a_reply_without_the_permission_takes_it_back(
    engine: Engine, kind: Callable[[], Entry]
) -> None:
    entry = kind()
    try:
        allow(engine, entry)
        engine.grant = False
        entry.one()  # Runs at once. Its reply takes the permission back.
        settle(engine)
        engine.delay_s, engine.grant = DELAY_S, True  # A later grant does not count.
        for _ in range(2):
            assert entry.one() >= DELAY_S
            settle(engine)
        assert starts(engine) == ["absent", True, False, False]
    finally:
        entry.close()


@pytest.mark.parametrize("kind", ENTRIES)
def test_a_silent_engine_is_found_after_the_lease(
    engine: Engine, monkeypatch: pytest.MonkeyPatch, kind: Callable[[], Entry]
) -> None:
    monkeypatch.setattr(_nowait, "LEASE_S", 0.1)
    entry = kind()
    try:
        allow(engine, entry)
        engine.awake = False
        time.sleep(0.15)
        assert BUDGET_S <= entry.one() < BUDGET_S * 2  # The lease is over, so it waits.
        client = reproit.get_client()
        assert client is not None and client.breaker._until > 0
        assert entry.one() < FAST_S
        assert starts(engine) == ["absent", True]
    finally:
        entry.close()


@pytest.mark.parametrize("kind", ENTRIES)
def test_a_reply_that_never_comes_opens_the_breaker(
    engine: Engine, kind: Callable[[], Entry]
) -> None:
    entry = kind()
    try:
        allow(engine, entry)
        engine.awake = False
        assert entry.one() < FAST_S
        client = reproit.get_client()
        assert client is not None and client.breaker._until == 0
        time.sleep(BUDGET_S + 0.05)
        assert entry.one() < FAST_S  # This start finds the overdue one.
        assert client.breaker._until > 0
        sent = len(starts(engine))
        assert entry.one() < FAST_S and len(starts(engine)) == sent
        conns = [*client._aconns.values()]
        permits = [client._permit, *(conn.permit for conn in conns)]
        assert not any(permit.late() for permit in permits)  # The entry is gone.
    finally:
        entry.close()


def test_replay_never_has_the_field(engine: Engine) -> None:
    engine.mode, engine.grant = "replay", True
    client = Client(engine.address)
    client.connect()
    for _ in range(2):
        assert client.start(_op.start_frame("a", {}, "t", None), True)["t"] == "ticks"
    assert starts(engine) == ["absent", "absent"]


def test_a_new_connection_and_a_skipped_start_wait(engine: Engine) -> None:
    engine.grant = True
    client = Client(engine.address)
    client.connect()
    frame = _op.start_frame("a", {"target": "/x"}, "t", None)
    client.start(frame, False)
    engine.delay_s = DELAY_S
    began = time.monotonic()
    assert client.start(frame, False) == {"t": "ok"} and time.monotonic() - began < FAST_S
    time.sleep(DELAY_S + 0.1)
    # Over 8 MiB once escaped, so it goes out as a `skip`, which always waits.
    huge = _op.start_frame("b", {"target": "/x", "body": "\0" * 2_000_000}, "t", None)
    client.start(huge, False)
    assert engine.frames[-1]["t"] == "skip" and "no_wait" not in engine.frames[-1]
    assert client._sock is not None
    client._drop(client._sock)
    engine.delay_s = 0.0
    client.connect()
    client.start(frame, False)
    assert starts(engine)[-1] == "absent"


def test_no_true_start_goes_out_after_a_false_one(
    engine: Engine, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The permission is taken back while a thread is between its `no_wait` value and its send."""
    module = importlib.import_module("reproit._client")
    encode, inside, go = module.encode_frame, threading.Event(), threading.Event()

    def held_back(frame_id: int, msg: dict[str, object]) -> bytes:
        if msg.get("op") == "b":
            inside.set()
            assert go.wait(5)
        return encode(frame_id, msg)

    engine.grant = True
    client = Client(engine.address)
    client.connect()
    client.start(_op.start_frame("first", {}, "t", None), False)
    monkeypatch.setattr(module, "encode_frame", held_back)
    first, second = (
        threading.Thread(target=client.start, args=(_op.start_frame(op, {}, "t", None), False))
        for op in ("b", "a")
    )
    first.start()
    assert inside.wait(5)
    client._permit._taken_back = True  # As the reader thread does it, which takes no lock.
    second.start()
    second.join(0.1)  # It cannot send before the first one did.
    assert second.is_alive() and len(starts(engine)) == 1
    go.set()
    first.join(5), second.join(5)
    wait_frames(engine, 3)
    assert [(f["op"], f["no_wait"]) for f in engine.frames[1:]] == [("b", True), ("a", False)]


def test_only_an_ok_reply_to_a_start_changes_the_state() -> None:
    permit = _nowait.Permit()
    start = {"t": "start"}

    def send(frame_id: int) -> bool:
        return permit.sent(frame_id, b'{"id":%d,"t":"start",}' % frame_id, time.monotonic() + 9)

    assert permit.stamp(start) == start and not send(1)
    permit.read({"id": 1, "t": "ok", "no_wait": True})
    permit.read({"id": 7, "t": "ok"})  # The reply to an `end`.
    assert permit.stamp(start)["no_wait"] is True and send(2)
    permit.read({"id": 2, "t": "error"})
    assert permit.stamp(start)["no_wait"] is True and send(3)
    permit.read({"id": 3, "t": "ok"})
    assert permit.stamp(start)["no_wait"] is False and not send(4)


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
