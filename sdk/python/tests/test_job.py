"""Named jobs against the fake control server."""

from __future__ import annotations

import asyncio
import inspect
import json
import os
import subprocess
import sys
import threading
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast

import pytest

import reproit
from fake_control import FakeControl

OP = "0123456789abcdef"
RECORDED = {"args": [41], "kwargs": {"unit": "eur"}}


def test_record_sends_arguments_metadata_and_result(ctl: FakeControl) -> None:
    ctl.capture = True

    @reproit.job("charge", metadata=lambda: {"id": 7, "try": "1"})
    def charge(amount: int, unit: str = "usd") -> dict[str, object]:
        """Charge."""
        return {"unit": unit, "meta": reproit.job_metadata()}

    assert charge.__name__ == "charge" and charge.__doc__ == "Charge."
    assert list(inspect.signature(charge).parameters) == ["amount", "unit"]
    result = charge(41, unit="eur")
    assert result == {"unit": "eur", "meta": {"id": "7", "try": "1"}}
    req = ctl.wait_for("start")[0]["req"]
    assert (req["method"], req["target"]) == ("JOB", "/charge")
    assert req["headers"] == [["id", "7"], ["try", "1"]]
    assert json.loads(req["body"]["text"]) == RECORDED
    outcome = ctl.wait_for("end")[0]["outcome"]
    assert outcome["status"] == 200 and json.loads(outcome["response"]["body"]["text"]) == result
    assert reproit.job_metadata() == {}


def test_metadata_failure_fails_open(ctl: FakeControl) -> None:
    def broken() -> dict[str, str]:
        raise RuntimeError("no request")

    assert reproit.wrap_job("m", lambda: 1, metadata=broken)() == 1
    assert ctl.wait_for("start")[0]["req"]["headers"] == []


@pytest.mark.parametrize("result", [object(), float("nan"), "x" * (4 * 1024 * 1024)])
def test_unsendable_result_sends_no_response(ctl: FakeControl, result: object) -> None:
    ctl.capture = True
    assert reproit.wrap_job("r", lambda: result)() is result
    outcome = ctl.wait_for("end")[0]["outcome"]
    assert outcome["status"] == 200 and "response" not in outcome


def test_no_result_is_null_and_only_on_request(ctl: FakeControl) -> None:
    reproit.wrap_job("v", lambda: 1)()
    assert "response" not in ctl.wait_for("end")[0]["outcome"]
    ctl.capture = True
    reproit.wrap_job("v", lambda: None)()
    assert ctl.wait_for("end", 2)[1]["outcome"]["response"]["body"] == {"text": "null"}


def test_failures_propagate_and_assert_marks_the_job(ctl: FakeControl) -> None:
    @reproit.job("fail")
    def fail() -> None:
        reproit.assert_invariant(False, "negative total")
        raise KeyError("price")

    with pytest.raises(KeyError, match="price"):
        fail()
    outcome = ctl.wait_for("end")[0]["outcome"]
    assert (outcome["status"], outcome["capture_reason"]) == (500, "negative total")
    assert outcome["error"]["kind"] == "KeyError" and "response" not in outcome


def test_arguments_that_are_not_json_or_too_large_run_plain(ctl: FakeControl) -> None:
    same = reproit.wrap_job("plain", lambda value: value)
    marker = object()
    assert same(marker) is marker
    assert len(same("x" * (4 * 1024 * 1024))) == 4 * 1024 * 1024
    big = reproit.wrap_job("big", lambda: 1, metadata=lambda: {"k": "x" * (4 * 1024 * 1024)})
    assert big() == 1
    assert same(1) == 1
    assert [f["req"]["target"] for f in ctl.wait_for("start")] == ["/plain"]
    skips = [(f["target"], f["reason"]) for f in ctl.wait_for("skip", 3)]
    assert skips == [("/plain", "unreadable"), ("/plain", "too_large"), ("/big", "too_large")]


def test_a_job_that_cannot_be_recorded_keeps_the_op_around_it(ctl: FakeControl) -> None:
    inner = reproit.wrap_job("inner", lambda value: reproit.current())
    outer = reproit.wrap_job("outer", lambda: inner(object()) is reproit.current())
    assert outer() is True
    assert not [f for f in ctl.frames if f["t"] == "skip"]


def test_invalid_name_is_refused() -> None:
    with pytest.raises(ValueError, match="invalid job name"):
        reproit.wrap_job("", lambda: None)


def test_async_jobs_keep_separate_ops(ctl: FakeControl) -> None:
    ctl.capture = True

    async def main() -> list[str]:
        both = asyncio.Barrier(2)

        @reproit.job("a", metadata=lambda: {"thread": threading.current_thread().name})
        async def task(tag: str) -> str:
            await both.wait()  # Both ops are open now.
            op = reproit.current()
            assert op is not None
            return f"{tag}:{op.id}:{reproit.job_metadata()['thread']}"

        assert inspect.iscoroutinefunction(task)
        return await asyncio.gather(task("one"), task("two"))

    results = [r.split(":") for r in asyncio.run(main())]
    ops = {json.loads(f["req"]["body"]["text"])["args"][0]: f for f in ctl.wait_for("start", 2)}
    assert [r[1] for r in results] == [ops["one"]["op"], ops["two"]["op"]]
    assert {r[2] for r in results} == {"MainThread"}  # Read on the calling thread.
    ends = {f["op"]: f["outcome"]["response"]["body"]["text"] for f in ctl.wait_for("end", 2)}
    assert all(json.loads(text).split(":")[1] == op for op, text in ends.items())


def test_a_job_cancelled_while_it_starts_ends_its_op(ctl: FakeControl) -> None:
    """A cancel during the start must not leave an op with `start` and no `end`."""

    async def main() -> None:
        hangs = reproit.wrap_job("hangs", asyncio.sleep)
        for step in range(60):
            with pytest.raises(TimeoutError):
                async with asyncio.timeout(step / 20_000):
                    await hangs(60)

    asyncio.run(main())
    starts = ctl.wait_for("start")
    ends = ctl.wait_for("end", len(starts))
    assert {f["op"] for f in starts} == {f["op"] for f in ends}
    assert {f["outcome"]["error"]["kind"] for f in ends} == {"CancelledError"}


def test_direct_call_in_replay_gets_the_recorded_arguments(
    ctl: FakeControl, monkeypatch: pytest.MonkeyPatch
) -> None:
    ctl.mode = "replay"
    ctl.payload = {"text": json.dumps(RECORDED)}
    ctl.metadata = [["id", "7"]]
    monkeypatch.setattr(reproit._job, "_replay_claim", threading.Lock())
    monkeypatch.setenv("REPROIT_REPLAY_JOB", "cron")
    monkeypatch.setenv("REPROIT_REPLAY_OP", OP)
    cron = reproit.wrap_job("cron", lambda n, unit: (n, unit, reproit.job_metadata()))
    assert cron(0, "usd") == (41, "eur", {"id": "7"})
    assert ctl.wait_for("end")[0]["outcome"]["response"]["status"] == 200


def test_replayed_payload_of_another_shape_fails_closed(
    ctl: FakeControl, monkeypatch: pytest.MonkeyPatch
) -> None:
    ctl.mode = "replay"
    ctl.payload = {"text": '{"n": 1}'}
    monkeypatch.setattr(reproit._job, "_replay_claim", threading.Lock())
    monkeypatch.setenv("REPROIT_REPLAY_JOB", "shape")
    monkeypatch.setenv("REPROIT_REPLAY_OP", OP)
    ran: list[int] = []
    said = "replay of job 'shape' failed: replay has no recorded data for this request"
    with pytest.raises(RuntimeError, match=said):
        reproit.wrap_job("shape", lambda: ran.append(1))()
    assert not ran


# replay_jobs ends the process, so each case runs in a new one.
SCRIPT = """
import asyncio, sys
import reproit

@reproit.job("sync", metadata=lambda: {"never": "called"})
def sync(n, unit="usd"):
    print("ran", n, unit, reproit.job_metadata())
    if "raise" in sys.argv:
        raise ValueError("bad total")
    if "exit" in sys.argv:
        sys.exit(3)
    return n

@reproit.job("async")
async def later(n, unit="usd"):
    await asyncio.sleep(0)
    print("ran", n, unit, reproit.job_metadata())
    return n

async def in_loop():
    reproit.replay_jobs()

try:
    asyncio.run(in_loop()) if "loop" in sys.argv else reproit.replay_jobs()
finally:
    print("returned")
"""


def replay_process(
    ctl: FakeControl, name: str, *args: str, mode: str = "replay"
) -> subprocess.CompletedProcess[str]:
    env = {
        **os.environ,
        "REPROIT_CONTROL": ctl.address,
        "REPROIT_MODE": mode,
        "REPROIT_REPLAY_JOB": name,
        "REPROIT_REPLAY_OP": OP,
        "PYTHONPATH": str(Path(__file__).resolve().parents[1] / "src"),
    }
    return subprocess.run(
        [sys.executable, "-c", SCRIPT, *args], env=env, text=True, capture_output=True, timeout=60
    )


@pytest.mark.parametrize(
    ("name", "args", "status"),
    [
        ("sync", [], 200),
        ("sync", ["raise"], 500),
        ("sync", ["exit"], 500),
        ("async", [], 200),
        ("async", ["loop"], 200),
    ],
)
def test_replay_jobs_runs_once_and_exits_zero(
    ctl: FakeControl, name: str, args: list[str], status: int
) -> None:
    ctl.mode = "replay"
    ctl.payload = {"text": json.dumps(RECORDED)}
    ctl.metadata = [["id", "7"]]
    done = replay_process(ctl, name, *args)
    assert done.returncode == 0, done.stderr
    assert done.stdout == "ran 41 eur {'id': '7'}\n"
    assert [f["op"] for f in ctl.wait_for("start")] == [OP]
    outcome: dict[str, Any] = ctl.wait_for("end")[0]["outcome"]
    assert outcome["status"] == status and ("response" in outcome) == (status == 200)
    assert ("Traceback" in done.stderr) == (status == 500)


@pytest.mark.parametrize(("name", "mode"), [("unknown", "replay"), ("sync", "record")])
def test_replay_jobs_does_nothing(ctl: FakeControl, name: str, mode: str) -> None:
    ctl.mode = mode
    done = replay_process(ctl, name, mode=mode)
    assert (done.returncode, done.stdout) == (0, "returned\n"), done.stderr
    assert not [f for f in ctl.frames if f["t"] == "start"]


def test_a_job_replay_without_a_control_server_says_how_to_replay(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from reproit import lambda_run

    monkeypatch.delenv("REPROIT_CONTROL", raising=False)
    monkeypatch.setattr(reproit, "_client", None)
    said = "replay of job 'j' failed: replay has no recorded data for this request"
    with pytest.raises(SystemExit, match=said):
        lambda_run._run_job("j", lambda event, context: None)


def test_replay_jobs_with_a_bad_control_address_says_how_to_replay() -> None:
    done = replay_process(cast(FakeControl, SimpleNamespace(address="bad")), "sync")
    assert (done.returncode, done.stdout) == (1, ""), done.stderr
    assert "replay of job 'sync' failed: replay has no recorded data" in done.stderr


def test_replay_jobs_without_ticks_exits_one(ctl: FakeControl) -> None:
    ctl.mode = "replay"  # No payload in the ticks reply.
    done = replay_process(ctl, "sync")
    assert (done.returncode, done.stdout) == (1, ""), done.stderr
    assert "replay of job 'sync' failed: replay has no recorded data" in done.stderr
    assert 'Run it with "reproit <id>".' in done.stderr
