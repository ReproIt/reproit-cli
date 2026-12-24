from __future__ import annotations

from typing import Any

import psycopg
import pytest
from psycopg import sql

import reproit
from reproit import _op

OP = "0123456789abcdef"


def test_exec_command_keeps_keywords_and_tags_a_server_cursor_command(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A server-side cursor (a Django `QuerySet.iterator()`) sends FETCH with `result_format`."""
    seen: list[tuple[Any, tuple[Any, ...], dict[str, Any]]] = []

    def fake(self: object, command: Any, *args: Any, **kw: Any) -> str:
        seen.append((command, args, kw))
        return "sent"

    monkeypatch.setattr(psycopg.Connection, "_exec_command", fake)
    conn = object.__new__(reproit.PgConnection)
    token = _op.context.set(_op.Op(OP, None, "t" * 32))
    try:
        fetch = sql.SQL("FETCH FORWARD 2 FROM {}").format(sql.Identifier("c"))
        assert conn._exec_command(fetch, result_format=1) == "sent"  # noqa: SLF001
        assert conn._exec_command(b"BEGIN") == "sent"  # noqa: SLF001
    finally:
        _op.context.reset(token)
    assert seen[0][2] == {"result_format": 1}
    assert isinstance(seen[0][0], sql.Composed)
    assert seen[1][0] == f"/*reproit:{OP}*/ ".encode() + b"BEGIN"


def test_server_cursor_execute_tags_its_declare(monkeypatch: pytest.MonkeyPatch) -> None:
    seen: list[Any] = []

    def fake(self: object, query: Any, params: Any = None, **kw: Any) -> object:
        seen.append(query)
        return self

    monkeypatch.setattr(psycopg.ServerCursor, "execute", fake)
    monkeypatch.setattr(psycopg.ServerCursor, "__del__", lambda self: None)  # Built without a conn.
    cur = object.__new__(reproit.PgServerCursor)
    cur._conn = object.__new__(reproit.PgConnection)
    token = _op.context.set(_op.Op(OP, None, "t" * 32))
    try:
        cur.execute("SELECT 1")
    finally:
        _op.context.reset(token)
    assert seen == [f"/*reproit:{OP}*/ SELECT 1"]


def test_a_query_outside_an_op_keeps_the_last_op_of_its_connection(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    seen: list[Any] = []
    monkeypatch.setattr(
        psycopg.Connection, "_exec_command", lambda self, command, *a, **kw: seen.append(command)
    )
    used, unused = (object.__new__(reproit.PgConnection) for _ in range(2))
    token = _op.context.set(_op.Op(OP, None, "t" * 32))
    try:
        used._exec_command(b"BEGIN")
    finally:
        _op.context.reset(token)
    used._exec_command(b"COMMIT")
    unused._exec_command(b"COMMIT")
    tag = f"/*reproit:{OP}*/ ".encode()
    assert seen == [tag + b"BEGIN", tag + b"COMMIT", b"COMMIT"]
