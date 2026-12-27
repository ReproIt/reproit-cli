"""Real SCRAM-SHA-256 logins in an op: the nonce of the driver must stay off the tapes."""

from __future__ import annotations

import asyncio
import datetime
import importlib
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import uuid
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import asyncpg
import psycopg
import psycopg_pool
import pytest
from sqlalchemy import create_engine, text
from sqlalchemy.ext.asyncio import create_async_engine

from reproit import _op
from reproit._hooks import install_hooks

LOOPS = ["asyncio"] if sys.platform == "win32" else ["asyncio", "uvloop"]


@pytest.fixture(scope="module")
def dsn() -> Iterator[str]:
    """A throwaway Postgres that only takes SCRAM password logins."""
    if not (shutil.which("initdb") and shutil.which("pg_ctl")):
        pytest.skip("postgres binaries are not installed")
    # Short path: the Unix socket goes here, and macOS caps its path at 103 bytes.
    root = Path(tempfile.mkdtemp(prefix="rpscram", dir="/tmp"))
    (root / "pw").write_text("secret\n")
    init = ["initdb", "-D", root / "pg", "-U", "app", "--auth=scram-sha-256"]
    subprocess.run([*init, f"--pwfile={root / 'pw'}"], check=True, capture_output=True)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    ctl = ["pg_ctl", "-D", root / "pg", "-l", root / "log", "-w"]
    options = f"-p {port} -k {root} -c listen_addresses=127.0.0.1"
    subprocess.run([*ctl, "-o", options, "start"], check=True, capture_output=True)
    url = f"postgresql://app:secret@127.0.0.1:{port}/postgres"
    try:
        with psycopg.connect(url, autocommit=True) as pg:
            pg.execute("CREATE TABLE seen (token bytea, hex text, a uuid, b uuid, at float8[])")
        yield url
    finally:
        subprocess.run([*ctl, "-m", "immediate", "stop"], check=False, capture_output=True)
        shutil.rmtree(root, ignore_errors=True)


def app_reads() -> tuple[bytes, str, uuid.UUID, uuid.UUID, list[float]]:
    token, hexed = secrets.token_bytes(24), secrets.token_hex(16)
    a, b = uuid.uuid4(), getattr(uuid, "uuid7", uuid.uuid4)()  # Read after the install.
    at = [time.time(), datetime.datetime.now().timestamp()]
    return token, hexed, a, b, at


INSERT = "INSERT INTO seen VALUES ($1, $2, $3, $4, $5)"
INSERT_PY = "INSERT INTO seen VALUES (%s, %s, %s, %s, %s)"
INSERT_SQL = text("INSERT INTO seen VALUES (:t, :h, :a, :b, :at)")


def named(row: tuple[Any, ...]) -> dict[str, Any]:
    return dict(zip(("t", "h", "a", "b", "at"), row, strict=True))


def with_asyncpg(dsn: str, loop: str, connect: bool) -> Any:
    async def run() -> Any:
        pg = await asyncpg.connect(dsn) if connect else None
        row = app_reads()
        if pg is not None:
            await pg.execute(INSERT, *row)
            await pg.close()
        return row

    return asyncio.run(run(), loop_factory=importlib.import_module(loop).new_event_loop)


def with_bare_loop(dsn: str, loop: str, connect: bool) -> Any:
    """The function that drives the loop names `token_bytes` and has no `asyncio` runner below
    the callbacks of the driver. With uvloop it is the Python frame nearest to the nonce."""
    events = importlib.import_module(loop).new_event_loop()
    try:
        row = app_reads()
        extra = secrets.token_bytes(24)
        if connect:
            pg = events.run_until_complete(asyncpg.connect(dsn))
            events.run_until_complete(pg.execute(INSERT, *row))
            events.run_until_complete(pg.close())
        return (*row, extra)
    finally:
        events.close()


def with_psycopg(dsn: str, loop: str, connect: bool) -> Any:
    if not connect:
        return app_reads()
    with psycopg.connect(dsn) as pg:
        row = app_reads()
        pg.execute(INSERT_PY, row)
    return row


def with_psycopg_pool(dsn: str, loop: str, connect: bool) -> Any:
    if not connect:
        return app_reads()
    pool = psycopg_pool.ConnectionPool(dsn, min_size=1, max_size=1)
    with pool, pool.connection() as pg:
        row = app_reads()
        pg.execute(INSERT_PY, row)
    return row


def with_sqlalchemy(dsn: str, loop: str, connect: bool) -> Any:
    if not connect:
        return app_reads()
    engine = create_engine(dsn.replace("postgresql:", "postgresql+psycopg:"))
    with engine.begin() as pg:
        row = app_reads()
        pg.execute(INSERT_SQL, named(row))
    engine.dispose()
    return row


def with_sqlalchemy_asyncpg(dsn: str, loop: str, connect: bool) -> Any:
    async def run() -> Any:
        if not connect:
            return app_reads()
        engine = create_async_engine(dsn.replace("postgresql:", "postgresql+asyncpg:"))
        async with engine.begin() as pg:
            row = app_reads()
            await pg.execute(INSERT_SQL, named(row))
        await engine.dispose()
        return row

    return asyncio.run(run(), loop_factory=importlib.import_module(loop).new_event_loop)


DRIVERS = [with_asyncpg, with_bare_loop, with_sqlalchemy_asyncpg]
CASES = [(driver, loop) for driver in DRIVERS for loop in LOOPS]
CASES += [(d, "asyncio") for d in (with_psycopg, with_psycopg_pool, with_sqlalchemy)]


@pytest.mark.parametrize(("driver", "loop"), CASES, ids=lambda v: getattr(v, "__name__", v))
def test_a_login_adds_nothing_to_the_tapes(
    dsn: str, driver: Callable[[str, str, bool], Any], loop: str
) -> None:
    install_hooks()

    def run(ticks: dict[str, Any] | None, connect: bool) -> tuple[Any, _op.Op]:
        op = _op.Op("0123456789abcdef", ticks, "t")
        token = _op.context.set(op)
        try:
            return driver(dsn, loop, connect), op
        finally:
            _op.context.reset(token)

    row, op = run(None, True)
    sent = op.sent_ticks()
    stored_sql = "SELECT token, hex FROM seen WHERE a = %s"
    with psycopg.connect(dsn) as pg:
        assert pg.execute(stored_sql, [row[2]]).fetchone() == (row[0], row[1])
    extra = [row[5].hex()] if driver is with_bare_loop else []
    assert sent["values"] == {
        "reproit:random/24": [row[0].hex(), *extra],
        "reproit:random/16": [row[1]],
        "reproit:clock": ["app"],
    }
    assert sent["uuid"] == [str(row[2]), str(row[3])]
    assert len(sent["clock"]) == 2
    # A replay serves the same values with a login in the middle and without one.
    for connect in (True, False):
        replayed = run(sent, connect)[0]
        assert replayed[:4] == row[:4] and replayed[5:] == row[5:]
        assert replayed[4] == pytest.approx([ms / 1000 for ms in sent["clock"]], abs=0.001)
