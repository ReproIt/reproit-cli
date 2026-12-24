"""What `install()` patches must not break the code that the app imports or writes later."""

from __future__ import annotations

import copy
import datetime
import logging
import os
import pickle
import random
import subprocess
import sys
import textwrap
import time

import pytest

import reproit
from fake_control import FakeControl

OP = "0123456789abcdef"
CLOCK_MS = 1_765_800_000_000.0
# The head of each child program. It replays one op, so every clock read must give CLOCK_MS.
CHILD = """
import copy, datetime, gc, pickle
from datetime import datetime as bound_before_install
import reproit
reproit.install()
RECORDED = datetime.datetime.fromtimestamp(1_765_800_000)
"""


def run_child(monkeypatch: pytest.MonkeyPatch, body: str) -> None:
    """Run `body` as a replayed op in a new interpreter, because a crash must not end pytest."""
    ctl = FakeControl("replay", {"clock": [CLOCK_MS]})
    ctl.payload = {"text": "null"}
    monkeypatch.setenv("REPROIT_CONTROL", ctl.address)
    monkeypatch.setenv("REPROIT_REPLAY_JOB", "child")
    monkeypatch.setenv("REPROIT_REPLAY_OP", OP)
    op = f"def body(_):\n{textwrap.indent(textwrap.dedent(body), '    ')}\n    print('done')"
    code = f"{CHILD}\n{op}\nreproit.run_op('child', None, body)\n"
    try:
        done = subprocess.run(
            [sys.executable, "-X", "faulthandler", "-c", code],
            env=os.environ.copy(),
            capture_output=True,
            text=True,
            timeout=60,
        )
    finally:
        ctl.close()
    assert done.returncode == 0, f"exit {done.returncode}\n{done.stderr[-3000:]}"
    assert done.stdout.strip() == "done"


def test_pandas_imports_and_runs_after_install(monkeypatch: pytest.MonkeyPatch) -> None:
    run_child(
        monkeypatch,
        """
        import pandas as pd
        now = datetime.datetime.now()
        assert now == RECORDED, now
        assert pd.Timestamp.now() == RECORDED, pd.Timestamp.now()
        assert pd.Timestamp(now) == RECORDED
        assert pd.Series([now]).iloc[0] == RECORDED
        assert not isinstance(datetime.datetime(2000, 1, 1), pd.Timestamp)
        assert isinstance(pd.Timestamp(now), datetime.datetime)
        gc.collect()
        """,
    )


def test_pendulum_and_its_subclasses_work_after_install(monkeypatch: pytest.MonkeyPatch) -> None:
    run_child(
        monkeypatch,
        """
        import pendulum

        class Settings(type):  # `pydantic_extra_types.pendulum_dt` does this.
            pass

        class Custom(pendulum.DateTime, metaclass=Settings):
            pass

        assert pendulum.now().timestamp() == RECORDED.timestamp(), pendulum.now()
        assert not isinstance(datetime.datetime(2000, 1, 1), pendulum.DateTime)
        assert not issubclass(datetime.datetime, pendulum.DateTime)
        """,
    )


def test_datetime_stays_the_real_class_and_reads_the_op_clock(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    run_child(
        monkeypatch,
        """
        class Mine(datetime.datetime):
            pass

        assert datetime.datetime is bound_before_install is type(datetime.datetime.min)
        assert not isinstance(datetime.datetime(2000, 1, 1), Mine)
        assert type(Mine.now()) is Mine and Mine.now() == RECORDED
        now = datetime.datetime.now(tz=datetime.UTC)
        assert now.timestamp() == RECORDED.timestamp()
        assert datetime.datetime.utcnow() == now.replace(tzinfo=None)
        assert pickle.loads(pickle.dumps(now)) == copy.deepcopy(now) == now
        assert pickle.loads(pickle.dumps(datetime.datetime.now))() == RECORDED
        """,
    )


def test_patched_clocks_do_not_bind_as_class_attributes(ctl: FakeControl) -> None:
    class Throttle:  # DRF keeps `timer = time.time` on the class.
        timer = time.time
        timer_ns = time.time_ns
        roll = random.random

    def job(_: object) -> None:
        assert Throttle().timer() > 0 and Throttle().timer_ns() > 0
        assert 0 <= Throttle().roll() < 1
        # `logging` reads the clock for each record. These reads must not become ticks.
        logging.getLogger(__name__).warning("a record")

    reproit.run_op("clocks", None, job)
    assert len(ctl.wait_for("end")[0]["ticks"]["clock"]) == 2
    assert pickle.loads(pickle.dumps(time.time))() > 0
    assert copy.copy(time.time_ns)() > 0


def test_an_interpreter_that_cannot_be_patched_still_starts_the_app(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("REPROIT_CONTROL", "127.0.0.1:9")
    code = "import sys; sys.modules['ctypes'] = None\nimport reproit; reproit.install()\n"
    code += "import datetime, time; assert datetime.datetime.now() and time.time()"
    done = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=60)
    assert done.returncode == 0, done.stderr
    assert "datetime.now() keeps the real clock" in done.stderr


def test_a_second_install_changes_nothing(ctl: FakeControl) -> None:
    patched = (time.time, time.time_ns, datetime.datetime.__dict__["now"])
    reproit.install()
    assert (time.time, time.time_ns, datetime.datetime.__dict__["now"]) == patched
