"""A forked child has its own random sequence and its own control connection."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time

import pytest

from fake_control import FakeControl

pytestmark = pytest.mark.skipif(not hasattr(os, "fork"), reason="this system has no fork")

# `fork(work)` gives what `work` returns in a child. A child that hangs is ended.
HEAD = """
import asyncio, json, os, random, select, signal, sys, threading, time
import reproit
reproit.install()

def fork(work):
    read, write = os.pipe()
    if not (pid := os.fork()):
        try:
            os.write(write, json.dumps(work()).encode())
        except BaseException as err:
            os.write(write, json.dumps(repr(err)).encode())
        os._exit(0)
    os.close(write)
    ready = select.select([read], [], [], 10)[0]
    out = os.read(read, 65536) if ready else b""
    os.close(read)
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
    return json.loads(out) if out else "hung"

def draw():
    return [
        random.random(), random.getrandbits(64), random.randbytes(8).hex(),
        random.choice(range(10**9)), random.randint(0, 10**9), random.sample(range(10**9), 2),
        random.gauss(0, 1), random.uniform(0, 1), random.shuffle(cards := list(range(50))) or cards,
    ]
"""


def run(ctl: FakeControl, body: str, *args: str) -> list[object]:
    """The JSON lines that the program prints."""
    env = {**os.environ, "REPROIT_CONTROL": ctl.address}
    done = subprocess.run(
        [sys.executable, "-c", HEAD + body, *args],
        env=env, text=True, capture_output=True, timeout=60,
    )  # fmt: skip
    assert done.returncode == 0, done.stderr
    assert "Traceback" not in done.stderr, done.stderr
    return [json.loads(line) for line in done.stdout.splitlines()]


@pytest.mark.parametrize("seeded", [False, True])
@pytest.mark.parametrize("in_op", [False, True])
def test_forked_children_draw_distinct_values(ctl: FakeControl, in_op: bool, seeded: bool) -> None:
    """CPython seeds its own instance again in each child, also after `random.seed(n)`."""
    drawn = run(
        ctl,
        """
random.gauss(0, 1)  # Keeps a second value, which a child must not repeat.
if "seeded" in sys.argv:
    random.seed(7)
def spread(_=None):
    for _ in range(4):
        print(json.dumps(fork(draw)), flush=True)
    print(json.dumps(draw()))
reproit.run_op("spread", None, spread) if "in_op" in sys.argv else spread()
""",
        *["in_op"] * in_op,
        *["seeded"] * seeded,
    )
    assert len(drawn) == 5
    for values in zip(*drawn, strict=True):  # type: ignore[call-overload]
        assert len({json.dumps(v) for v in values}) == 5, values


def test_the_parent_keeps_its_seeded_sequence(ctl: FakeControl) -> None:
    [before, after] = run(
        ctl,
        """
random.seed(7); print(json.dumps(draw()))
random.seed(7); fork(draw); print(json.dumps(draw()))
""",
    )
    assert before == after


@pytest.mark.parametrize("held", [False, True])
def test_a_forked_child_records_its_own_jobs(ctl: FakeControl, held: bool) -> None:
    [child, second, parent] = run(
        ctl,
        """
def job(name):
    began = time.monotonic()
    reproit.run_op(name, None, lambda _: None)
    return time.monotonic() - began

job("before")
if "held" in sys.argv:  # Another thread sends and connects while this one forks.
    locks = [reproit.get_client()._wlock, reproit._lock]
    taken, done = threading.Event(), threading.Event()
    def hold():
        with locks[0], locks[1]:
            taken.set()
            done.wait()
    threading.Thread(target=hold).start()
    taken.wait()
print(json.dumps(fork(lambda: job("child"))), flush=True)
print(json.dumps(fork(lambda: job("child"))), flush=True)
if "held" in sys.argv:
    done.set()
print(json.dumps(job("after")))
""",
        *["held"] * held,
    )
    for took in (child, second, parent):
        assert isinstance(took, float) and took < 1, (child, second, parent)
    targets = [f["req"]["target"] for f in ctl.wait_for("start", 4)]
    assert targets == ["/before", "/child", "/child", "/after"]
    assert len(ctl.wait_for("end", 4)) == 4
    assert len(ctl.wait_for("hello")) == 3  # The parent kept its connection.


def test_a_child_does_not_end_the_op_of_its_parent(ctl: FakeControl) -> None:
    """`os.fork()` in a job, and a child that leaves the job function with an exception."""
    run(
        ctl,
        """
def job(_):
    if not os.fork():
        raise SystemExit(0)
    os.wait()
reproit.run_op("job", None, job)
""",
    )
    [start], [end] = ctl.wait_for("start"), ctl.wait_for("end")
    assert (end["op"], end["outcome"]["status"]) == (start["op"], 200)


@pytest.mark.parametrize("loop", ["asyncio", "uvloop"])
def test_a_fork_inside_a_running_loop_keeps_the_parent_connected(
    ctl: FakeControl, loop: str
) -> None:
    run(
        ctl,
        """
import importlib
async def app(scope, receive, send):
    if scope["path"] == "/fork":
        assert fork(lambda: reproit.run_op("child", None, lambda _: "ran")) == "ran"
    await send({"type": "http.response.start", "status": 200, "headers": []})
    await send({"type": "http.response.body", "body": b"ok"})

async def receive():
    return {"type": "http.request", "body": b""}

async def send(message):
    pass

async def main():
    for path in ("/fork", "/after"):
        scope = {"type": "http", "method": "GET", "path": path, "headers": []}
        await asyncio.wait_for(reproit.ReproItMiddleware(app)(scope, receive, send), 20)

asyncio.run(main(), loop_factory=importlib.import_module(sys.argv[1]).new_event_loop)
""",
        loop,
    )
    targets = [f["req"]["target"] for f in ctl.wait_for("start", 3)]
    assert targets == ["/fork", "/child", "/after"]
    assert {f["outcome"]["status"] for f in ctl.wait_for("end", 3)} == {200}
    assert len(ctl.wait_for("hello")) == 2


def test_a_living_child_does_not_hide_the_exit_of_its_parent(ctl: FakeControl) -> None:
    """The engine reads the end of the connection as the end of the app."""
    [pid] = run(
        ctl,
        """
reproit.run_op("before", None, lambda _: None)
async def connect():
    await reproit.get_client().aconn()
    if not (pid := os.fork()):
        null = os.open(os.devnull, os.O_RDWR)
        for fd in range(3):
            os.dup2(null, fd)  # Else the test waits for the output of this child.
        time.sleep(30)
        os._exit(0)
    print(json.dumps(pid), flush=True)
    os._exit(0)
asyncio.run(connect())
""",
    )
    assert isinstance(pid, int)
    try:
        for _ in range(300):
            if ctl.closed == 2:
                break
            time.sleep(0.01)
        assert ctl.closed == 2
        os.kill(pid, 0)  # The child still runs.
    finally:
        os.kill(pid, 9)
