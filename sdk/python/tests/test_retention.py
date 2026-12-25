"""A connection keeps rows only while an operation is recorded."""

# ruff: noqa: F811  (the `server` and `cloud` fixtures are imported and then named)
from __future__ import annotations

import asyncio
import struct
from collections import deque
from collections.abc import Iterator
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import psycopg
import pytest
from psycopg.pq import PGresult

import reproit
from fake_cloud import FakeCloud
from reproit import _asyncpg_tap, _op, _redis_tap, _tape
from test_django_db import configure, server  # noqa: F401
from test_lambda import cloud  # noqa: F401

Server = tuple[str, Path]
ROW_BYTES = 200_000
SQL = f"SELECT n, repeat('x', {ROW_BYTES}) FROM generate_series(1, 5) n"
SMALL = 20_000


def held(value: Any, seen: set[int] | None = None) -> int:
    """The bytes of all data under `value`: attributes, containers, and libpq results."""
    seen = set() if seen is None else seen
    if id(value) in seen or isinstance(value, type):
        return 0
    seen.add(id(value))
    if isinstance(value, (bytes, bytearray, str)):
        return len(value)
    if isinstance(value, PGresult):
        cells = ((r, c) for r in range(value.ntuples) for c in range(value.nfields))
        return sum(len(value.get_value(r, c) or b"") for r, c in cells)
    if isinstance(value, dict):
        return sum(held(v, seen) for pair in value.items() for v in pair)
    if isinstance(value, (list, tuple, set, deque)):
        return sum(held(v, seen) for v in value)
    return held(getattr(value, "__dict__", None) or [], seen)


@pytest.fixture(autouse=True, scope="module")
def django_settings() -> None:
    configure()  # The `server` fixture closes the Django connections.


@pytest.fixture
def tape() -> Iterator[_tape.Tape]:
    tape = _tape.Tape("t", frozenset())
    token = _op.context.set(tape)
    yield tape
    _op.context.reset(token)


@pytest.mark.parametrize("kind", ["plain", "tagged"])
def test_a_psycopg_connection_without_a_capture_holds_no_rows(
    server: Server, monkeypatch: pytest.MonkeyPatch, kind: str
) -> None:
    monkeypatch.delenv("REPROIT_CONTROL", raising=False)
    monkeypatch.delenv("REPROIT_KEY", raising=False)
    tagged: Any = reproit.PgConnection  # The import alone installs the tap.
    with (psycopg.Connection if kind == "plain" else tagged).connect(server[0]) as conn:
        for _ in range(2):
            assert len(conn.execute(SQL).fetchall()) == 5
        assert held(conn) < SMALL


def test_a_psycopg_connection_holds_rows_only_in_an_op(server: Server, cloud: FakeCloud) -> None:
    pg: Any = reproit.PgConnection
    with pg.connect(server[0], autocommit=True) as conn:
        assert len(conn.execute(SQL).fetchall()) == 5
        assert held(conn) < SMALL  # Outside an op.
        tape = _tape.Tape("t", frozenset())
        token = _op.context.set(tape)
        try:
            assert len(conn.execute(SQL, binary=True).fetchall()) == 5
            with pytest.raises(psycopg.errors.DivisionByZero):
                conn.execute("SELECT 1 / 0")
        finally:
            _op.context.reset(token)
        assert len(tape.effects) == 2 and not tape.lost
        assert held(tape) > ROW_BYTES * 5
        tape.close()
        assert held(conn) < SMALL and held(tape) < SMALL


def test_an_asyncpg_connection_holds_rows_only_in_an_op(server: Server, cloud: FakeCloud) -> None:
    import asyncpg

    async def main() -> None:
        kind = reproit.AsyncpgConnection  # type: ignore[attr-defined]
        conn = await asyncpg.connect(server[0], connection_class=kind)
        tap = conn._reproit_tap
        assert tap is not None and not tap.broken
        big = "p" * ROW_BYTES
        assert len(await conn.fetch(SQL)) == 5
        assert await conn.fetchval("SELECT length($1::text)", big) == ROW_BYTES
        assert held(tap) < SMALL
        tape = _tape.Tape("t", frozenset())
        token = _op.context.set(tape)
        try:
            assert len(await conn.fetch(SQL)) == 5
            async with conn.transaction():
                rows = [row async for row in conn.cursor(SQL, prefetch=2)]
            assert len(rows) == 5
        finally:
            _op.context.reset(token)
        assert held(tape) > ROW_BYTES * 10 and not tape.lost
        tape.close()
        assert held(tap) < SMALL
        await conn.close()

    asyncio.run(main())


def test_a_lambda_releases_its_tape(cloud: FakeCloud) -> None:
    kept: list[_tape.Tape] = []

    def handler(event: Any, context: Any) -> None:
        tape = _tape.current()
        assert tape is not None
        kept.append(tape)  # As a background thread or a pooled connection does.
        tape.add({"redis": {"args": []}}, {"redis": {"wire": {"text": "x" * ROW_BYTES}}})

    reproit.wrap_lambda(handler)({}, SimpleNamespace())  # type: ignore[attr-defined]
    assert held([kept[0].effects, kept[0].support]) == 0
    kept[0].add({"redis": {"args": []}})
    assert kept[0].effects == []


def test_a_broken_tap_drops_its_bytes(tape: _tape.Tape) -> None:
    pg, cache = _asyncpg_tap.Tap(), _redis_tap.Tap(SimpleNamespace())
    row = b"D" + struct.pack("!I", ROW_BYTES + 4) + b"x" * ROW_BYTES
    pg.read(row + row[:-1])
    assert held(pg) > ROW_BYTES
    pg.read(b"x?" + b"\0" * 8)
    cache.read(b"$300000\r\n" + b"x" * ROW_BYTES)
    assert held(cache) > ROW_BYTES
    cache.read(b"x" * 100_000 + b"\r\n?\r\n")
    for tap in (pg, cache):
        assert tap.broken and held(tap) < SMALL
    assert tape.lost
