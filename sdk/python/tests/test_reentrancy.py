"""Finalizers and signal handlers that run host code inside the SDK, and order across threads."""

from __future__ import annotations

import os
import subprocess
import sys
import threading
import uuid
from concurrent.futures import ThreadPoolExecutor

import pytest

from fake_control import FakeControl
from reproit._op import Op

HEAD = """
import gc, os, random, signal, sys, threading, time, uuid
import reproit
reproit.install()
ran = []

def read_all():
    ran.append(time.time())
    return uuid.uuid4(), random.random(), reproit.env("HOME"), time.time_ns()
"""


def run(ctl: FakeControl, body: str) -> None:
    env = {**os.environ, "REPROIT_CONTROL": ctl.address}
    done = subprocess.run(
        [sys.executable, "-c", HEAD + body],
        env=env, text=True, capture_output=True, timeout=20,
    )  # fmt: skip
    assert (done.returncode, done.stdout) == (0, "done\n"), done.stderr[-2000:]


def test_a_finalizer_that_reads_the_op_sources_finishes(ctl: FakeControl) -> None:
    run(
        ctl,
        """
class Cycle:
    def __init__(self):
        self.me = self
    def __del__(self):
        read_all()

real = reproit._op.real_uuid4
def collecting():  # A collection can start at any allocation. This one always starts here.
    gc.collect()
    return real()
reproit._op.real_uuid4 = collecting

def job(_):
    for _ in range(300):
        Cycle()
        uuid.uuid4()
        reproit.record_value("v", lambda: [1])

reproit.run_op("job", None, job)
assert len(ran) > 100, len(ran)
print("done")
""",
    )
    ticks = ctl.wait_for("end")[0]["ticks"]
    assert len(ticks["uuid"]) > 300 and len(ticks["values"]["v"]) == 300


@pytest.mark.skipif(sys.platform == "win32", reason="Windows has no interval timer")
def test_a_signal_handler_that_reads_the_op_sources_finishes(ctl: FakeControl) -> None:
    run(
        ctl,
        """
signal.signal(signal.SIGALRM, lambda *_: read_all())

def job(_):
    signal.setitimer(signal.ITIMER_REAL, 0.0005, 0.0005)
    for _ in range(3000):
        read_all()
        time.sleep(0.0001)
    signal.setitimer(signal.ITIMER_REAL, 0)

reproit.run_op("job", None, job)
print("done")
""",
    )
    assert len(ctl.wait_for("end")[0]["ticks"]["uuid"]) > 100


def test_an_environment_with_host_code_can_read_the_clock(ctl: FakeControl) -> None:
    run(
        ctl,
        """
class Environ(dict):
    def get(self, name, default=None):
        read_time = time.time()
        return super().get(name, default)

def job(_):
    os.environ = Environ(os.environ, KEY="v")
    assert reproit.env("KEY") == "v"

reproit.run_op("job", None, job)
print("done")
""",
    )
    ticks = ctl.wait_for("end")[0]["ticks"]
    assert ticks["env"] == {"KEY": "v"} and len(ticks["clock"]) == 1


@pytest.mark.skipif(sys.platform == "win32", reason="Windows has no interval timer")
def test_a_signal_handler_that_runs_a_job_finishes(ctl: FakeControl) -> None:
    """It can interrupt the client while its own thread holds the lock of the connection."""
    run(
        ctl,
        """
def handler(*_):
    ran.append(reproit.run_op("handler", None, lambda _: 1))
    signal.setitimer(signal.ITIMER_REAL, 0.0003)

signal.signal(signal.SIGALRM, handler)
signal.setitimer(signal.ITIMER_REAL, 0.0003)
until, slowest = time.monotonic() + 2, 0
while time.monotonic() < until:
    began = time.monotonic()
    reproit.run_op("main", None, lambda _: 1)
    slowest = max(slowest, time.monotonic() - began)
signal.signal(signal.SIGALRM, signal.SIG_IGN)
assert len(ran) > 50 and slowest < 1, (len(ran), slowest)
time.sleep(0.1)
print("done")
""",
    )
    starts = {f["op"] for f in ctl.wait_for("start")}
    assert {f["op"] for f in ctl.wait_for("end", len(starts))} == starts


def test_replay_keeps_its_order_and_gives_each_value_once_across_threads() -> None:
    count, threads = 8000, 8
    ids = [str(uuid.UUID(int=n, version=4)) for n in range(count)]
    op = Op("0123456789abcdef", {"uuid": ids, "values": {"n": list(range(count))}}, "t")
    gate = threading.Barrier(threads)

    def read() -> list[tuple[str, int]]:
        gate.wait()
        share = range(count // threads)
        return [(str(op.next_uuid()), op.record_value("n", lambda: -1)) for _ in share]

    interval = sys.getswitchinterval()
    sys.setswitchinterval(1e-6)
    try:
        with ThreadPoolExecutor(threads) as pool:
            parts = [f.result() for f in [pool.submit(read) for _ in range(threads)]]
    finally:
        sys.setswitchinterval(interval)
    order = {value: at for at, value in enumerate(ids)}
    for part in parts:  # Each thread reads forward.
        assert [order[u] for u, _ in part] == sorted(order[u] for u, _ in part)
        assert [n for _, n in part] == sorted(n for _, n in part)
    assert sorted(order[u] for part in parts for u, _ in part) == list(range(count))
    assert sorted(n for part in parts for _, n in part) == list(range(count))
    assert op.record_value("n", lambda: -1) == -1  # The list is spent.


def test_record_keeps_every_read_across_threads() -> None:
    op, threads = Op("0123456789abcdef", None, "t"), 8

    def read(name: str) -> list[str]:
        seen = [str(op.next_uuid()) for _ in range(1000)]
        for n in range(1000):
            op.record_value(name, lambda n=n: n)  # type: ignore[misc]
            op.record_value("shared", lambda: 0)
        return seen

    with ThreadPoolExecutor(threads) as pool:
        parts = [f.result() for f in [pool.submit(read, f"t{n}") for n in range(threads)]]
    recorded = op.end_frame(200, None)["ticks"]
    order = {value: at for at, value in enumerate(recorded["uuid"])}
    assert len(order) == threads * 1000
    for n, seen in enumerate(parts):
        assert [order[u] for u in seen] == sorted(order[u] for u in seen)
        assert recorded["values"][f"t{n}"] == list(range(1000))
    assert len(recorded["values"]["shared"]) == threads * 1000


def test_threads_share_one_fallback_generator() -> None:
    def spread() -> set[str]:
        op, gate = Op("0123456789abcdef", {}, "t"), threading.Barrier(8)

        def read() -> str:
            gate.wait()
            return str(op.next_uuid())

        with ThreadPoolExecutor(8) as pool:
            return {f.result() for f in [pool.submit(read) for _ in range(8)]}

    first = spread()
    assert len(first) == 8 and spread() == first
