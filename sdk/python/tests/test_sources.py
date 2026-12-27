"""The callers that keep the real clock, the random bytes tape of `secrets`, and `uuid7`."""

from __future__ import annotations

import asyncio
import datetime
import os
import random
import secrets
import string
import subprocess
import sys
import time
import uuid
from collections.abc import Callable
from typing import Any

import pytest

import reproit
from fake_control import FakeControl
from reproit import _op
from reproit._hooks import install_hooks

# The tests call `utcnow` on purpose.
pytestmark = pytest.mark.filterwarnings("ignore:datetime.datetime.utcnow:DeprecationWarning")
OP = "0123456789abcdef"
THEN_MS = 1_000_000.0  # Far from the real clock, so a read shows which clock served it.
DRIVERS = [
    "logging.handlers",
    "sqlalchemy.pool",
    "sqlalchemy.pool.base",
    "sqlalchemy.dialects",
    "sqlalchemy.dialects.postgresql.asyncpg",
    "asyncpg",
    "asyncpg.pool",
    "psycopg",
    "psycopg_pool",
    "psycopg_pool.pool",
    "pymysql.connections",
    "pymongo",
    "redis",
    "redis.asyncio.connection",
]
APP = ["__main__", "redis_helpers", "sqlalchemy", "sqlalchemy.sql.schema", "bson", "asyncpgx"]
CLOCKS = [
    "time.time()",
    "time.time_ns() / 1e9",
    "datetime.datetime.now().timestamp()",
    "datetime.datetime.utcnow().replace(tzinfo=datetime.UTC).timestamp()",
]


def as_module[T](module: str, source: str) -> T:
    """Evaluate `source` as code of the module `module`."""
    space: dict[str, Any] = {"__name__": module, "time": time, "datetime": datetime}
    space |= {"secrets": secrets, "uuid": uuid, "random": random}
    exec(f"def read():\n    return {source}", space)
    return space["read"]()  # type: ignore[no-any-return]


def in_op[T](ticks: dict[str, Any] | None, body: Callable[[], T]) -> tuple[T, dict[str, Any]]:
    """Run `body` in an op that replays `ticks`, or records when None. Gives the sent ticks."""
    op = _op.Op(OP, ticks, "t")
    token = _op.context.set(op)
    try:
        result = body()
    finally:
        _op.context.reset(token)
    return result, {} if op.replay else op.sent_ticks()


@pytest.fixture(autouse=True)
def installed() -> None:
    install_hooks()


def reads(module: str) -> list[float]:
    return [as_module(module, clock) for clock in CLOCKS]


@pytest.mark.parametrize("module", [*DRIVERS, "logging"])
def test_loggers_and_drivers_take_no_clock_tick(module: str) -> None:
    seen, sent = in_op(None, lambda: reads(module))
    assert sent["clock"] == [] and "values" not in sent
    assert all(value == pytest.approx(time.time(), abs=60) for value in seen)


@pytest.mark.parametrize("module", APP)
def test_near_miss_names_stay_on_the_op_clock(module: str) -> None:
    _, sent = in_op(None, lambda: reads(module))
    assert len(sent["clock"]) == len(CLOCKS)
    assert sent["values"]["reproit:clock"] == ["app"]
    seen, _ = in_op({"clock": [THEN_MS] * 4, "values": sent["values"]}, lambda: reads(module))
    assert seen == [THEN_MS / 1000] * 4


@pytest.mark.parametrize("module", DRIVERS)
def test_replay_skips_a_driver_only_with_the_marker_or_an_empty_clock(module: str) -> None:
    marked = {"clock": [THEN_MS], "values": {"reproit:clock": ["app"]}}
    seen, _ = in_op(marked, lambda: reads(module))
    assert min(seen) > THEN_MS
    seen, _ = in_op({"clock": []}, lambda: reads(module))
    assert min(seen) > THEN_MS
    # An older SDK recorded these reads, so they must be served as before.
    seen, _ = in_op({"clock": [THEN_MS]}, lambda: reads(module))
    assert seen == [THEN_MS / 1000] * 4


def test_logging_itself_is_skipped_also_without_the_marker() -> None:
    seen, _ = in_op({"clock": [THEN_MS]}, lambda: reads("logging"))
    assert min(seen) > THEN_MS


def app_secrets() -> list[object]:
    return [
        secrets.token_bytes(24).hex(),
        secrets.token_bytes().hex(),
        secrets.token_hex(16),
        secrets.token_urlsafe(16),
        secrets.randbelow(1000),
        secrets.choice(string.ascii_letters),
        secrets.randbits(12),
        "".join(secrets.choice("ab") for _ in range(8)),
    ]


def test_secrets_record_real_bytes_and_replay_them() -> None:
    state = random.getstate()
    first, sent = in_op(None, app_secrets)
    second, again = in_op(None, app_secrets)
    assert first != second and sent["values"] != again["values"]
    assert random.getstate() == state  # `secrets` never touches the seeded generator.
    assert sent["rand"] == [] and sent["uuid"] == []
    assert sent["values"]["reproit:random/24"] == [first[0]]
    assert sent["values"]["reproit:random/32"] == [first[1]]
    assert in_op(sent, app_secrets)[0] == first


def test_a_spent_queue_is_deterministic_and_sizes_do_not_shift_each_other() -> None:
    def pair() -> list[bytes]:
        return [secrets.token_bytes(16), secrets.token_bytes(16)]

    def mixed() -> list[bytes]:
        secrets.token_bytes(18)
        return pair()

    recorded, sent = in_op(None, pair)
    assert in_op(sent, mixed)[0] == recorded
    assert in_op({}, pair)[0] == in_op({}, mixed)[0]
    spent = {"values": {"reproit:random/16": [recorded[0].hex()]}}
    replayed = in_op(spent, pair)[0]
    assert replayed == in_op(spent, mixed)[0] and replayed[0] == recorded[0]
    assert replayed[1] != recorded[1] and len(replayed[1]) == 16


@pytest.mark.parametrize("bad", ["redacted", "zz" * 4, "ab" * 3, "ab " * 2 + "ab", 7, None])
def test_a_bad_entry_falls_back_to_the_seeded_bytes(bad: object) -> None:
    def read() -> bytes:
        return secrets.token_bytes(4)

    seeded = in_op({}, read)[0]
    assert in_op({"values": {"reproit:random/4": [bad]}}, read)[0] == seeded


@pytest.mark.parametrize(("size", "taped"), [(0, False), (4096, True), (4097, False)])
def test_only_a_bounded_request_is_taped(size: int, taped: bool) -> None:
    got, sent = in_op(None, lambda: secrets.token_bytes(size))
    assert len(got) == size and ("values" in sent) == taped
    bits, sent = in_op(None, lambda: secrets.randbits(size * 8))
    assert bits < 1 << size * 8 and ("values" in sent) == taped


def test_an_op_records_at_most_one_mebibyte_and_no_queue_gets_a_gap() -> None:
    def read() -> list[str]:
        return [secrets.token_hex(4096) for _ in range(257)] + [secrets.token_hex(8)]

    got, sent = in_op(None, read)
    assert len(set(got)) == 258  # The app always gets real bytes.
    assert sent["values"] == {"reproit:random/4096": got[:256]}


@pytest.mark.parametrize(
    "call",
    ["secrets.token_bytes(-1)", "secrets.token_hex('4')", "secrets.randbelow(0)",
     "secrets.randbits(-1)", "secrets.choice([])"],
)  # fmt: skip
def test_bad_arguments_fail_as_before(call: str) -> None:
    def error() -> type[Exception]:
        try:
            as_module("app", call)
        except Exception as err:
            return type(err)
        raise AssertionError(call)

    outside = error()
    assert in_op(None, error) == (outside, {**in_op(None, lambda: None)[1]})


@pytest.mark.parametrize("module", [*DRIVERS, "logging"])
def test_drivers_never_touch_the_tape(module: str) -> None:
    source = "secrets.token_hex(4), secrets.token_bytes(24), secrets.randbelow(9)"
    _, sent = in_op(None, lambda: as_module(module, source))
    assert "values" not in sent
    tape = {"values": {"reproit:random/4": ["00000000"]}}
    seen, _ = in_op(tape, lambda: (as_module(module, source), secrets.token_hex(4)))
    assert seen[0][0] != "00000000" and seen[1] == "00000000"


def test_a_caller_that_does_not_name_the_function_is_not_taped() -> None:
    """This is how a Cython caller looks: the frame below it names something else."""

    def run() -> None:
        def relay(make: Callable[[int], bytes]) -> bytes:
            return make(24)

        relay(secrets.token_bytes)

    assert "values" not in in_op(None, run)[1]


def test_a_local_alias_is_taped() -> None:
    def run(token_hex: Callable[[int], str] = secrets.token_hex) -> str:
        return token_hex(8)

    got, sent = in_op(None, run)
    assert sent["values"]["reproit:random/8"] == [got]


def test_a_loop_callback_is_not_taped_but_a_task_is() -> None:
    async def main() -> list[str]:
        done: asyncio.Future[str] = asyncio.get_running_loop().create_future()
        asyncio.get_running_loop().call_soon(lambda: done.set_result(secrets.token_hex(24)))
        await done
        return [secrets.token_hex(8), await asyncio.to_thread(lambda: secrets.token_hex(9))]

    got, sent = in_op(None, lambda: asyncio.run(main()))
    assert sent["values"] == {"reproit:random/8": [got[0]], "reproit:random/9": [got[1]]}


@pytest.mark.skipif(not hasattr(uuid, "uuid7"), reason="Python 3.14 added uuid7")
def test_uuid7_records_the_real_value_without_a_clock_tick() -> None:
    def read() -> list[uuid.UUID]:
        return [uuid.uuid4(), uuid.uuid7(), uuid.uuid4()]

    got, sent = in_op(None, read)
    assert sent["uuid"] == [str(u) for u in got] and sent["clock"] == []
    assert got[1].version == 7 and got[1].time == pytest.approx(time.time() * 1000, abs=60_000)
    assert in_op(sent, read)[0] == got
    spent = in_op({}, read)[0]
    assert spent == in_op({}, read)[0]
    assert (spent[1].version, spent[1].variant) == (7, uuid.RFC_4122)


@pytest.mark.skipif(not hasattr(uuid, "uuid7"), reason="Python 3.14 added uuid7")
def test_uuid7_of_an_older_capture_reads_the_clock_as_before() -> None:
    def read() -> tuple[int, float]:
        return uuid.uuid7().version, time.time()

    # The older SDK let `uuid7` take the first clock entry.
    seen, _ = in_op({"clock": [THEN_MS, 2 * THEN_MS]}, read)
    assert seen == (7, 2 * THEN_MS / 1000)


def test_reserved_names_are_not_recorded() -> None:
    def read() -> list[object]:
        return [
            reproit.record_value("reproit:clock", lambda: "live"),
            reproit.record_value("reproit:random/4", lambda: "live"),
        ]

    assert in_op(None, read) == (["live", "live"], in_op(None, lambda: None)[1])
    tape = {"values": {"reproit:clock": ["app"], "reproit:random/4": ["00000000"]}}
    assert in_op(tape, read)[0] == ["live", "live"]


def test_job_ids_do_not_come_from_the_tape_of_an_outer_op(ctl: FakeControl) -> None:
    def outer(_: object) -> None:
        reproit.run_op("inner", None, lambda _: None)

    reproit.run_op("outer", None, outer)
    ends = ctl.wait_for("end", 2)
    assert all("values" not in end["ticks"] for end in ends)
    ids = [start["op"] for start in ctl.wait_for("start", 2)]
    assert len(set(ids)) == 2 and all(len(i) == 16 for i in ids)


@pytest.mark.skipif(not hasattr(os, "fork"), reason="this system has no fork")
def test_forked_children_draw_distinct_secrets() -> None:
    code = """
import os, secrets, reproit
from reproit import _op
from reproit._hooks import install_hooks
install_hooks()
_op.context.set(_op.Op("0123456789abcdef", None, "t"))
for _ in range(3):
    if not os.fork():
        print(secrets.token_hex(16), secrets.randbits(64), flush=True)
        os._exit(0)
    os.wait()
print(secrets.token_hex(16), secrets.randbits(64))
"""
    done = subprocess.run(
        [sys.executable, "-c", code], text=True, capture_output=True, timeout=60, check=True
    )
    assert len(set(done.stdout.split())) == 8, done.stdout
