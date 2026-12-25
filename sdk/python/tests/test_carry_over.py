"""One warm connection, two invocations: the capture of the second holds the setup of the driver
and no value of the first."""

# ruff: noqa: F811  (the `server` and `cloud` fixtures are imported and then named)
from __future__ import annotations

import asyncio
import base64
from collections.abc import Callable
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import psycopg
import pytest
from psycopg.types import TypeInfo

import reproit
from fake_cloud import FakeCloud
from reproit import _redis_tap
from reproit._pg_carry import carries, is_plain_begin
from test_django_db import configure, server  # noqa: F401
from test_lambda import cloud, invoke, open_capture  # noqa: F401

Server = tuple[str, Path]
MARKER = "alice@secret.example"
WORD = "plainmarker"  # A value that no character gives away.


@pytest.fixture(autouse=True, scope="module")
def django_settings() -> None:
    configure()  # The `server` fixture closes the Django connections.


def readable(value: Any) -> str:
    """All of a capture as text, with each base64 body decoded too."""
    if isinstance(value, dict):
        decoded = ""
        if isinstance(value.get("b64"), str):
            decoded = base64.b64decode(value["b64"]).decode("latin-1")
        return " ".join([decoded, *(f"{k} {readable(v)}" for k, v in value.items())])
    if isinstance(value, list):
        return " ".join(readable(v) for v in value)
    return str(value)


def two_captures(cloud: FakeCloud, first: Any, second: Any) -> tuple[str, str, dict[str, Any]]:
    """Runs both as failed invocations of one function. Gives each capture as text, and the
    second one."""

    def handler(event: Any, context: Any) -> None:
        (first if event["n"] == 1 else second)()
        raise KeyError("boom")

    wrapped = reproit.wrap_lambda(handler, cooldown_secs=0)
    for n in (1, 2):
        with pytest.raises(KeyError):
            invoke(wrapped, {"n": n})
    a, b = (open_capture(sealed) for sealed in cloud.blobs.values())
    return readable(a), readable(b), b


def sqls(capture: dict[str, Any]) -> list[str]:
    steps = [e["call"]["postgres"]["steps"] for e in capture["support"]]
    return [" ".join(s["sql"].split()) for each in steps for s in each]


LITERAL = [
    f"SET app.user_email = '{MARKER}'",
    f"SELECT set_config('app.user_email', '{MARKER}', false)",
    f"SET application_name = '{WORD}'",
    f"SET search_path = {WORD}, public",
    f"SELECT version() /* {MARKER} */",
    f"SELECT version(), '{MARKER}'",
    f"SELECT '{WORD}' AS x, oid FROM pg_type LIMIT 1",
    "SHOW search_path",
    "SELECT current_setting('app.user_email')",
]


def check(a: str, b: str) -> None:
    assert MARKER in a and WORD in a  # The first invocation keeps its own calls.
    assert MARKER not in b and WORD not in b


def test_psycopg_carries_setup_and_no_value(server: Server, cloud: FakeCloud) -> None:
    pg: Any = reproit.PgConnection  # type: ignore[attr-defined]
    with pg.connect(server[0], autocommit=True) as conn:

        def first() -> None:
            conn.execute("SET statement_timeout = '30s'")
            assert TypeInfo.fetch(conn, "int4range") is not None
            for sql in LITERAL:
                conn.execute(sql)
            conn.execute("SELECT set_config('app.user_email', %s, false)", [MARKER])
            conn.execute("SELECT set_config(%s, %s, false)", ["application_name", WORD])
            with pytest.raises(psycopg.Error):
                conn.execute(f"SET statement_timeout = '{WORD}'")
            conn.execute(f"BEGIN; SET LOCAL app.user_email = '{MARKER}'; COMMIT")
            conn.execute(f"BEGIN /* {MARKER} */")
            conn.execute("COMMIT")

        a, b, capture = two_captures(cloud, first, lambda: conn.execute("SELECT 1"))
    check(a, b)
    kept = sqls(capture)
    assert "SET statement_timeout = '30s'" in kept
    assert any("pg_type" in sql for sql in kept) and "int4range" in b
    assert capture["support"][0]["call"] == {"postgres": {"steps": []}}  # The startup.


def test_asyncpg_carries_setup_and_no_value(server: Server, cloud: FakeCloud) -> None:
    import asyncpg

    loop = asyncio.new_event_loop()
    run: Callable[[Any], Any] = loop.run_until_complete
    kind = reproit.AsyncpgConnection  # type: ignore[attr-defined]
    conn = run(asyncpg.connect(server[0], connection_class=kind))
    literal = f"SELECT '{WORD}' || $1::text"

    async def first() -> None:
        await conn.execute("SET statement_timeout = '30s'")
        await conn.fetchval("SELECT array_agg(oid) FROM pg_class")
        await conn.fetchval("SELECT array[int4range(1, 2)]")  # Makes asyncpg look up a type.
        for sql in LITERAL:
            await conn.execute(sql)
        await conn.fetchval("SELECT set_config('app.user_email', $1, false)", MARKER)
        await conn.fetchval("SELECT set_config($1, $2, false)", "application_name", WORD)
        await conn.fetchval(literal, MARKER)
        await conn.fetch(f"SET search_path = {WORD}")  # A prepare, and no quote.
        await conn.execute("RESET search_path")
        with pytest.raises(asyncpg.PostgresError):
            await conn.execute(f"SET statement_timeout = '{WORD}'")
        await conn.fetchval("SELECT relname FROM pg_class WHERE relname = $1", MARKER)

    async def second() -> None:
        await conn.fetchval("SELECT 1")

    try:
        a, b, capture = two_captures(cloud, lambda: run(first()), lambda: run(second()))
        check(a, b)
        kept = sqls(capture)
        assert "SET statement_timeout = '30s'" in kept
        assert any("typeinfo_tree" in sql for sql in kept)
        # A prepare without a literal needs no use in the second invocation.
        assert "SELECT relname FROM pg_class WHERE relname = $1" in kept
        jit = [sql for sql in kept if "'jit'" in sql]
        assert not jit or any("$1" in sql for sql in jit)  # Both halves, or a server without it.
    finally:
        run(conn.close())
        loop.close()


def test_a_warm_statement_with_a_literal_keeps_its_prepare(
    server: Server, cloud: FakeCloud
) -> None:
    """A fresh replay process prepares it again, and the capture has this SQL anyway."""
    import asyncpg

    loop = asyncio.new_event_loop()
    kind = reproit.AsyncpgConnection  # type: ignore[attr-defined]
    conn = loop.run_until_complete(asyncpg.connect(server[0], connection_class=kind))
    sql = "SELECT 'own' || $1::text"
    values = iter([MARKER, "b"])

    def use() -> None:
        assert loop.run_until_complete(conn.fetchval(sql, next(values)))

    try:
        a, b, capture = two_captures(cloud, use, use)
    finally:
        loop.run_until_complete(conn.close())
        loop.close()
    assert MARKER in a and MARKER not in b
    assert sqls(capture).count(sql) >= 1


def test_a_cursor_does_not_carry_its_parameters(server: Server, cloud: FakeCloud) -> None:
    """A cursor binds in a call of its own, which runs nothing but has the parameters."""
    import asyncpg

    loop = asyncio.new_event_loop()
    kind = reproit.AsyncpgConnection  # type: ignore[attr-defined]
    conn = loop.run_until_complete(asyncpg.connect(server[0], connection_class=kind))
    values = iter([MARKER, "b"])

    async def use() -> None:
        async with conn.transaction():
            cursor = await conn.cursor("SELECT 'own' || $1::text", next(values))
            assert await cursor.fetchrow()

    try:
        a, b, _ = two_captures(
            cloud, lambda: loop.run_until_complete(use()), lambda: loop.run_until_complete(use())
        )
    finally:
        loop.run_until_complete(conn.close())
        loop.close()
    assert MARKER in a and MARKER not in b


def test_an_idle_notification_stays_out_of_the_next_capture(
    server: Server, cloud: FakeCloud
) -> None:
    import asyncpg

    loop = asyncio.new_event_loop()
    run: Callable[[Any], Any] = loop.run_until_complete
    kind = reproit.AsyncpgConnection  # type: ignore[attr-defined]
    conn = run(asyncpg.connect(server[0], connection_class=kind))
    got: list[str] = []

    async def first() -> None:
        await conn.add_listener("c", lambda *args: got.append(args[-1]))

    async def notify() -> None:
        other = await asyncpg.connect(server[0])
        await other.execute(f"NOTIFY c, '{MARKER}'")
        await other.close()
        while not got:
            await asyncio.sleep(0.01)

    def second() -> None:
        run(asyncio.wait_for(notify(), 10))  # Arrives while no call of this connection waits.
        run(conn.fetchval("SELECT 1"))

    try:
        _, b, _ = two_captures(cloud, lambda: run(first()), second)
    finally:
        run(conn.close())
        loop.close()
    assert got == [MARKER] and MARKER not in b


def test_a_redis_hello_with_a_client_name_is_not_carried(cloud: FakeCloud) -> None:
    def packed(*args: str) -> bytes:
        parts = "".join(f"${len(a)}\r\n{a}\r\n" for a in args)
        return f"*{len(args)}\r\n{parts}".encode()

    tap = _redis_tap.Tap(SimpleNamespace())

    def send(*args: str) -> None:
        tap.wrote(packed(*args))
        tap.read(b"+OK\r\n")

    def first() -> None:
        send("HELLO", "3")
        send("HELLO", "3", "AUTH", "u", "password-of-a", "SETNAME", MARKER)
        send("GET", "k")

    a, b, capture = two_captures(cloud, first, lambda: send("GET", "k"))
    assert MARKER in a and MARKER not in b and "password-of-a" not in a + b
    [hello] = capture["support"]
    assert hello["call"] == {"redis": {"args": [{"text": "HELLO"}, {"text": "3"}]}}


def step(sql: str, *params: str, execute: bool = True) -> list[dict[str, Any]]:
    return [{"sql": sql, "params": [{"text": p} for p in params], "execute": execute}]


@pytest.mark.parametrize(
    "sql",
    [
        "SET client_encoding TO 'UTF8'",
        "set session TimeZone='America/New_York';",
        "SET TIME ZONE 'UTC'",
        "SET DateStyle = ISO, MDY",
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
        "select pg_catalog.version()",
        "show standard_conforming_strings",
        "SHOW TRANSACTION ISOLATION LEVEL",
        "SELECT current_setting('jit') AS cur, set_config('jit', 'off', false) AS new",
        "SELECT pg_advisory_unlock_all();\nCLOSE ALL;\nUNLISTEN *;\nRESET ALL;",
        "DISCARD ALL",
    ],
)
def test_driver_setup_is_carried(sql: str) -> None:
    assert carries(step(sql), frozenset())


@pytest.mark.parametrize(
    "sql",
    [
        "SET app.user_id = '7'",
        'SET "app.user_id" = 7',
        "SET role alice",
        "SET SESSION AUTHORIZATION alice",
        "SET LOCAL statement_timeout = 5",
        "SET timezone = 'a@b'",
        "SET timezone = $$UTC$$",
        "SET timezone = E'UTC'",
        "SET timezone = 'UTC' -- alice",
        "SET timezone = 'UTC'; SET app.user_id = 7",
        "SET statement_timeout = 5; SELECT 1",
        "SELECT set_config('app.user_id', '', false)",
        "SELECT set_config('app.' || 'user_id', 'x', false)",
        "SELECT set_config('timezone', $1, false)",
        "SELECT set_config($1, 'UTC', false)",
        "SELECT version() AS alice",
        "SELECT version() FROM users",
        "SELECT current_schema()",
        "SELECT current_user",
        "SHOW ALL",
        "SHOW application_name",
        "SHOW search_path",
        "SHOW role",
        "SHOW app.user_id",
        "RESET app.user_id",
        "DEALLOCATE alice",
        "SELECT oid FROM pg_type",
        "/* x */ DISCARD ALL",
        "",
    ],
)
def test_sql_that_can_hold_a_value_is_not_carried(sql: str) -> None:
    assert not carries(step(sql), frozenset())


def test_parameters_and_prepares() -> None:
    lookup = "SELECT oid FROM pg_type WHERE typname = $1"
    lookups = frozenset([lookup])
    assert carries(step(lookup, "public.vector"), lookups)
    assert not carries(step(lookup, MARKER), lookups)
    assert carries(step("SELECT set_config('jit', $1, false)", "on"), lookups)
    assert not carries(step("SELECT set_config('jit', $1, false)", WORD), lookups)
    assert not carries(step("SHOW timezone", WORD), lookups)
    for sql, carried in [
        ("SELECT a1 FROM t2 WHERE b = $1", True),
        ("SELECT a FROM t WHERE b = 'x'", False),
        ("SELECT a FROM t WHERE b = 7", False),
        ('SELECT a AS "x" FROM t', False),
        ("SELECT a FROM t -- x", False),
        ("SELECT $x$a$x$", False),
        ("SET search_path = alice", False),
        ("SELECT set_config('jit', $1, false)", True),
        ("SELECT current_setting('jit') AS cur, set_config('jit', 'off', false) AS new", True),
    ]:
        assert carries(step(sql, execute=False), lookups) is carried, sql
    assert is_plain_begin("BEGIN ISOLATION LEVEL SERIALIZABLE, READ ONLY")
    assert not is_plain_begin("BEGIN; SELECT 1") and not is_plain_begin("BEGIN -- x")
