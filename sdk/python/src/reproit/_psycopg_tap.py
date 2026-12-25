"""Records psycopg 3 round trips in process. libpq owns the socket, so the backend bytes are
built from each `PGresult`. The cold unnamed form is recorded even when psycopg used a prepared
statement, because a fresh replay process has none."""

from __future__ import annotations

import contextlib
import struct
from collections.abc import Generator
from typing import Any

from psycopg import Error, ServerCursor, pq
from psycopg._cursor_base import BaseCursor
from psycopg.types import TypeInfo
from psycopg.types.composite import CompositeInfo
from psycopg.types.enum import EnumInfo
from psycopg.types.multirange import MultirangeInfo
from psycopg.types.range import RangeInfo

from . import _tape
from ._capture import body_of
from ._pg_carry import is_plain_begin
from ._pg_record import Connection, message

_SETTINGS = [
    "server_version",
    "server_encoding",
    "client_encoding",
    "DateStyle",
    "IntervalStyle",
    "integer_datetimes",
    "standard_conforming_strings",
    "TimeZone",
]
_STATUS = {0: b"I", 2: b"T", 3: b"E"}
_TYPE_INFOS: list[Any] = [TypeInfo, RangeInfo, MultirangeInfo, EnumInfo, CompositeInfo]
_OPTED = "_reproit_pg"
_RESULTS = "_reproit_results"


def _row_description(res: Any) -> bytes:
    body = struct.pack("!H", res.nfields)
    for i in range(res.nfields):
        body += res.fname(i) + b"\0"
        body += struct.pack("!IHIhiH", res.ftable(i), res.ftablecol(i), res.ftype(i),
                            res.fsize(i), res.fmod(i), res.fformat(i))  # fmt: skip
    return message(b"T", body)


def _data_row(res: Any, row: int) -> bytes:
    body = struct.pack("!H", res.nfields)
    for column in range(res.nfields):
        value = res.get_value(row, column)
        cell = b"" if value is None else value
        body += struct.pack("!i", -1 if value is None else len(cell)) + cell
    return message(b"D", body)


def _result_wire(res: Any, extended: bool) -> bytes | None:
    """The messages of one result, or None for a kind that cannot be built."""
    status, none = res.status, message(b"n", b"") if extended else b""
    if status == pq.ExecStatus.FATAL_ERROR:
        fields = ((f, res.error_field(f)) for f in pq.DiagnosticField)
        body = b"".join(bytes([f]) + v + b"\0" for f, v in fields if v is not None)
        return message(b"E", body + b"\0")
    if status == pq.ExecStatus.EMPTY_QUERY:
        return none + message(b"I", b"")
    if status not in (pq.ExecStatus.TUPLES_OK, pq.ExecStatus.COMMAND_OK):
        return None
    done = message(b"C", (res.command_status or b"") + b"\0")
    if status == pq.ExecStatus.COMMAND_OK:
        return none + done
    rows = b"".join(_data_row(res, i) for i in range(res.ntuples))
    return _row_description(res) + rows + done


def _lookups(conn: Any) -> frozenset[str]:
    """The type queries of `TypeInfo.fetch` and its subclasses, as psycopg sends them."""
    found = set()
    for kind in _TYPE_INFOS:
        with contextlib.suppress(Exception):  # A private method. Without it none is carried on.
            query: Any = kind._get_info_query(conn)
            found.add(query.as_string(conn).replace("%(name)s", "$1"))
    return frozenset(found)


def _state(conn: Any) -> Connection:
    """The record of a connection. Its first entry is the startup, which replay gives any
    connection, so that the app sees the same server settings."""
    if (state := getattr(conn, _OPTED, None)) is None:
        state = Connection(_lookups(conn))
        read = conn.pgconn.parameter_status
        wire = b"".join(
            message(b"S", name.encode() + b"\0" + value + b"\0")
            for name in _SETTINGS
            if (value := read(name.encode())) is not None
        )
        wire += message(b"K", struct.pack("!II", 1, 1)) + message(b"Z", b"I")
        reply = {"postgres": {"wire": body_of(wire)}}
        state.remember("startup", {"call": {"postgres": {"steps": []}}, "reply": reply})
        setattr(conn, _OPTED, state)
    return state


def _record(conn: Any, sql: bytes, params: list[Any] | None, results: list[Any]) -> None:
    """Keep one round trip, or lose the capture. The query of the app already has its result."""
    try:
        _keep(conn, sql, params, results)
    except Exception:
        _lose()


def _keep(conn: Any, sql: bytes, params: list[Any] | None, results: list[Any]) -> None:
    """One round trip. `params` is None for a simple query."""
    extended = params is not None
    status = _STATUS.get(conn.pgconn.transaction_status)
    parts = [_result_wire(res, extended) for res in results]
    try:
        text = sql.decode(conn.pgconn._encoding)
    except UnicodeDecodeError:
        text = None
    if text is None or status is None or not parts or None in parts:
        _lose()
        return
    failed = results[-1].status == pq.ExecStatus.FATAL_ERROR
    head = message(b"1", b"") + message(b"2", b"") if extended and not failed else b""
    wire = head + b"".join(p for p in parts if p) + message(b"Z", status)
    if extended:
        values = [None if p is None else body_of(bytes(p)) for p in params or []]
        steps = [
            {"sql": text, "params": [], "execute": False},
            {"sql": text, "params": values, "execute": True},
        ]
    else:
        steps = [{"sql": text, "params": [], "execute": True}]
    state = _state(conn)
    effect = state.trip(steps)
    effect["reply"] = {"postgres": {"wire": body_of(wire)}}
    if is_plain_begin(text):
        state.remember("begin", effect)  # A later invocation may still be in this transaction.


def _capturing(conn: Any) -> bool:
    from ._psycopg import _Tagged

    return isinstance(conn, _Tagged) and _tape.enabled()


def _lose() -> None:
    if tape := _tape.current():
        tape.lose()


def command(conn: Any, sql: bytes, run: Generator[Any, Any, Any], text_format: bool) -> Any:
    """Wraps `_exec_command`, which sends BEGIN, COMMIT, and ROLLBACK."""
    if not _capturing(conn) or sql.startswith(b"DEALLOCATE"):  # Replay prepares nothing.
        return (yield from run)
    if conn._pipeline or not text_format:
        _lose()
        return (yield from run)
    try:
        result = yield from run
    except Error as err:
        _record(conn, sql, None, [err.pgresult] if err.pgresult else [])
        raise
    _record(conn, sql, None, [result])
    return result


def _patch_cursor() -> None:
    cursor: Any = BaseCursor
    prepare_gen, check = cursor._maybe_prepare_gen, cursor._check_results

    def _check_results(self: Any, results: list[Any]) -> None:
        # Only a query that is recorded now sets this. A result on an idle connection would hold
        # its rows until the next query.
        if (kept := getattr(self._conn, _RESULTS, None)) is not None:
            kept[:] = results
        check(self, results)

    def _maybe_prepare_gen(
        self: Any, pgq: Any, *, prepare: bool | None = None, binary: bool | None = None
    ) -> Any:
        conn = self._conn
        if _tape.runner:
            prepare = False  # The capture holds the unprepared form.
        run = prepare_gen(self, pgq, prepare=prepare, binary=binary)
        if not _capturing(conn):
            return (yield from run)
        if conn._pipeline:
            _lose()
            return (yield from run)
        results: list[Any] = []
        setattr(conn, _RESULTS, results)
        fmt = self.format if binary is None else pq.Format.BINARY if binary else pq.Format.TEXT
        extended = bool(pgq.params) or fmt == pq.Format.BINARY
        params = list(pgq.params or []) if extended else None
        try:
            yield from run
        except Error as err:
            error = [err.pgresult] if err.pgresult else []
            _record(conn, pgq.query, params, results or error)
            raise
        finally:
            setattr(conn, _RESULTS, None)
        _record(conn, pgq.query, params, results)

    def refuse(owner: Any, name: str) -> None:
        original = getattr(owner, name)

        def lost(self: Any, *args: Any, **kw: Any) -> Any:
            if _capturing(self._conn):
                _lose()
            return original(self, *args, **kw)

        setattr(owner, name, lost)

    cursor._maybe_prepare_gen, cursor._check_results = _maybe_prepare_gen, _check_results
    refuse(BaseCursor, "_start_copy_gen")
    refuse(BaseCursor, "_stream_send_gen")
    # The sync and async server cursors share this mixin. Its private module moved in psycopg 3.2.8.
    refuse(next(c for c in ServerCursor.__mro__ if "_declare_gen" in vars(c)), "_declare_gen")


_patch_cursor()
