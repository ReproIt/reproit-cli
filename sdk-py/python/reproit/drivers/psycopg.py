"""psycopg 3, sync and async (see "Python SDK" in the design, decision 403).

The adapter hooks `Cursor.execute` and `executemany`, `Connection.commit`
and `rollback`, and `Connection.connect`, with their async forms. Each
statement is a `database` call with its SQL in the `$1` form that psycopg
sends and its parameters as JSON. A result stores what the Node.js `pg`
adapter stores: the command, the row count, the rows by column name, the
name and type OID of each field, the table and column of each field, and
the server version. A value is the text that the server sent, a JSON
number or boolean for the numeric and boolean types, and `$bytes` for
`bytea`, so replay gives psycopg's own loaders the same text again.

In plain replay each connection connects to the server in the app
(`psycopg_wire`), and each call gets its recorded answer over the wire. In
seeded replay each connection connects to the bridge of the seeded server.
Connecting is driver work (decision 251).
"""

from __future__ import annotations

import base64
import contextlib
import contextvars
import datetime
import math
import os
import re
from collections.abc import Mapping
from decimal import Decimal
from uuid import UUID

from .. import _mode, _order, hook
from . import psycopg_cells as cells
from . import psycopg_wire as wire

LIBRARIES = ("psycopg",)

_TEXT = cells.TEXT
# Types whose text holds a time zone offset that psycopg reads with the
# session's TimeZone.
_ZONED = frozenset((1184, 1185, 1266, 1270))
# What the app's connect arguments keep in replay. The others name the
# server, which replay replaces.
KEEP = frozenset(
    (
        "autocommit",
        "prepare_threshold",
        "context",
        "row_factory",
        "cursor_factory",
        "application_name",
        "client_encoding",
        "options",
    )
)
# A table OID is fixed for the life of the table, so each is looked up once.
TABLES_CACHED = 1024
CATALOG_FAILURES = 8
CATALOG_SQL = (
    "SELECT c.oid::int8, n.nspname, c.relname, a.attnum, a.attname"
    " FROM pg_catalog.pg_class c"
    " JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace"
    " JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid"
    " WHERE c.oid = ANY(%s::oid[]) AND a.attnum > 0 AND NOT a.attisdropped"
)

_tables: dict[int, tuple[str, dict[int, str]]] = {}
_catalog = {"failures": 0}
_lib: dict = {}
# The results that executemany gives, per statement (`_set_results`).
_tap: contextvars.ContextVar[tuple | None] = contextvars.ContextVar("reproit_tap", default=None)


class _Replayed:
    """A recorded result in plain replay: the server in the app gives it."""

    __slots__ = ("recorded",)

    def __init__(self, recorded) -> None:
        self.recorded = recorded


class _ReplayedError(Exception):
    """A recorded error in plain replay."""

    def __init__(self, recorded) -> None:
        super().__init__(str(recorded))
        self.recorded = recorded


class _Unrecorded(Exception):  # noqa: N818 - a reason, not a failure
    """A result that the adapter cannot store."""


# The call ----------------------------------------------------------------------

_PLACEHOLDER = re.compile(r"%(?:\(([^)]*)\))?(.?)", re.S)


def param_json(value):
    """A parameter as JSON. It is part of the call key, so its form never
    changes between runs."""
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else str(value)
    if isinstance(value, (datetime.datetime, datetime.date)):
        return {"$date": value.isoformat()}
    if isinstance(value, (bytes, bytearray, memoryview)):
        return {"$bytes": base64.b64encode(bytes(value)).decode()}
    if isinstance(value, (list, tuple)):
        return [param_json(item) for item in value]
    if isinstance(value, Mapping):
        return {str(key): param_json(item) for key, item in value.items()}
    if isinstance(value, (Decimal, UUID, datetime.time, datetime.timedelta)):
        return str(value)
    wrapped = getattr(value, "obj", None)  # psycopg's Json and Jsonb
    return param_json(wrapped) if wrapped is not None else str(value)


def numbered(text: str, params) -> tuple[str, list]:
    """The query as psycopg sends it, `%s` and `%(name)s` as `$1`, and the
    parameters in that order."""
    out, values, names, at, position = [], [], {}, 0, 0
    for match in _PLACEHOLDER.finditer(text):
        out.append(text[position : match.start()])
        position = match.end()
        name, kind = match.groups()
        if kind == "%" and name is None:
            out.append("%")
            continue
        if kind not in ("s", "b", "t"):
            raise ValueError("not a placeholder")
        if name is None:
            values.append(param_json(params[at]))
            at += 1
            out.append(f"${len(values)}")
            continue
        if name not in names:
            values.append(param_json(params[name]))
            names[name] = len(values)
        out.append(f"${names[name]}")
    out.append(text[position:])
    return "".join(out), values


def statement(cursor, query, params) -> tuple[str, list] | None:
    """The SQL and parameters of a call, or None for a query that the
    adapter does not record (a template string)."""
    if isinstance(query, str):
        text = query
    elif isinstance(query, (bytes, bytearray, memoryview)):
        text = bytes(query).decode("utf-8", "replace")
    elif hasattr(query, "as_string"):
        text = query.as_string(cursor.connection)
    else:
        return None
    if params is None:
        return text, []
    if isinstance(cursor, _lib["raw"]):
        return text, [param_json(value) for value in params]
    try:
        return numbered(text, params)
    except (KeyError, IndexError, TypeError, ValueError):
        # psycopg rejects these parameters too, and the call records its error.
        return text, [param_json(params)]


def call_of(built: tuple[str, list]) -> dict:
    return {"kind": "database", "call": {"sql": built[0], "params": built[1]}}


def seeded_params(params):
    """Seeded replay binds the stand-in of a masked parameter (decision 325)."""
    if params is None or not hook.seeded_store("postgres"):
        return params
    if isinstance(params, Mapping):
        return {key: hook.seeded_value(value) for key, value in params.items()}
    return [hook.seeded_value(value) for value in params]


# Results -----------------------------------------------------------------------


def _row_json(result, index: int, names: list[str], columns: list, encoding: str) -> dict:
    """One row by column name. A later column with an earlier column's name
    goes under `$dup` by its position, where the masking rules still see
    its name."""
    row, extra = {}, {}
    for column, name in enumerate(names):
        oid, array = columns[column]
        value = cells.cell_json(oid, result.get_value(index, column), encoding, array)
        if name in row:
            extra[str(column)] = {name: value}
        else:
            row[name] = value
    if extra:
        row["$dup"] = extra
    return row


def command_of(status: bytes | None) -> str | None:
    """The command tag without its counts, as the Node.js adapter stores it:
    `INSERT`, `SELECT`, `CREATE TABLE`. The counts are `rowCount`."""
    if not status:
        return None
    words = status.decode().split()
    while len(words) > 1 and words[-1].isdigit():
        words.pop()
    return " ".join(words)


def result_json(connection, result, catalog) -> dict:
    """One result in the record format of the Node.js `pg` adapter."""
    status = result.command_status
    out = {
        "command": command_of(status),
        "rowCount": result.command_tuples,
        "rows": [],
        "fields": None,
        "origins": None,
        "server_version_num": connection.info.server_version,
    }
    count = result.nfields
    if not count and result.status != _lib["tuples"]:
        return out
    if any(result.fformat(column) != 0 for column in range(count)):
        raise _Unrecorded("a binary result")
    encoding = connection.info.encoding
    names = [result.fname(column).decode(encoding) for column in range(count)]
    oids = [result.ftype(column) for column in range(count)]
    out["fields"] = [
        {"name": name, "dataTypeID": oid} for name, oid in zip(names, oids, strict=True)
    ]
    types = connection.adapters.types
    columns = [(oid, cells.array_of(types, oid)) for oid in oids]
    out["rows"] = [_row_json(result, i, names, columns, encoding) for i in range(result.ntuples)]
    out["origins"] = _origins(result, names, catalog)
    if _ZONED.intersection(oids):
        out["timezone"] = connection.info.parameter_status("TimeZone")
    return out


def _origins(result, names: list[str], catalog) -> list | None:
    """The table and column of each field, or nulls for a computed one."""
    if catalog is None:
        return None
    origins = []
    for column, name in enumerate(names):
        found = _tables.get(result.ftable(column)) or catalog.get(result.ftable(column))
        source = found[1].get(result.ftablecol(column)) if found else None
        table = found[0] if source is not None else None
        origins.append({"name": name, "table": table, "column": source})
    return origins


def _results(cursor) -> list:
    held = getattr(cursor, "_results", None)
    return list(held) if held else [r for r in (cursor.pgresult,) if r is not None]


def _new_tables(results) -> list[int]:
    found = set()
    for result in results:
        found.update(result.ftable(column) for column in range(result.nfields))
    return sorted(oid for oid in found if oid and oid not in _tables)


def _store(rows) -> dict:
    found: dict[int, tuple[str, dict[int, str]]] = {}
    for oid, schema, table, attnum, column in rows:
        name = table if schema == "public" else f"{schema}.{table}"
        found.setdefault(oid, (name, {}))[1][attnum] = column
    local = {}
    for oid, entry in found.items():
        if len(_tables) < TABLES_CACHED:
            _tables[oid] = entry
        else:
            local[oid] = entry
    return local


def _catalog_ready(connection, oids) -> bool | None:
    """True when the catalog query can run on this connection now, None
    when the origins stay unknown. It never opens a transaction."""
    if not oids:
        return False
    if _catalog["failures"] >= CATALOG_FAILURES or getattr(connection, "_pipeline", None):
        return None
    status = connection.info.transaction_status
    if status == _lib["idle"] and not connection.autocommit:
        return None
    return status in (_lib["idle"], _lib["intrans"]) or None


def catalog_sync(connection, results) -> dict | None:
    """Maps new table OIDs to names with one quiet query on the same
    connection, in a savepoint inside a transaction. A failure leaves the
    origins unknown and never reaches the app."""
    oids = _new_tables(results)
    ready = _catalog_ready(connection, oids)
    if ready is not True:
        return {} if ready is False else None
    try:
        with hook.driver_work():
            inside = connection.info.transaction_status == _lib["intrans"]
            with connection.transaction() if inside else contextlib.nullcontext():
                cursor = connection.cursor(row_factory=_lib["tuple_row"])
                rows = cursor.execute(CATALOG_SQL, (oids,)).fetchall()
    except Exception:  # noqa: BLE001 - the origins stay unknown
        _catalog["failures"] += 1
        return None
    return _store(rows)


async def catalog_async(connection, results) -> dict | None:
    oids = _new_tables(results)
    ready = _catalog_ready(connection, oids)
    if ready is not True:
        return {} if ready is False else None
    try:
        with hook.driver_work():
            inside = connection.info.transaction_status == _lib["intrans"]
            async with connection.transaction() if inside else contextlib.nullcontext():
                cursor = connection.cursor(row_factory=_lib["tuple_row"])
                await cursor.execute(CATALOG_SQL, (oids,))
                rows = await cursor.fetchall()
    except Exception:  # noqa: BLE001 - the origins stay unknown
        _catalog["failures"] += 1
        return None
    return _store(rows)


def recorded_of(connection, results, catalog) -> dict | None:
    """The recorded form of a call's results. A fault here never reaches
    the app: the capture is incomplete instead (fail open)."""
    try:
        first, *more = [result_json(connection, r, catalog) for r in results] or [None]
        if first is not None and more:
            first["more"] = more
        return first
    except Exception as error:  # noqa: BLE001 - the app keeps its result
        reason = str(error) if isinstance(error, _Unrecorded) else type(error).__name__
        hook.mark_incomplete(f"psycopg: a result is not recorded: {reason}")
        return None


def error_json(error: BaseException) -> dict:
    """The name, primary message, and SQLSTATE of an error, as the Node.js
    adapter stores them. The DETAIL line can hold row values, so it stays
    out."""
    diag = getattr(error, "diag", None)
    primary = getattr(diag, "message_primary", None) if diag is not None else None
    return {
        "name": type(error).__name__,
        "message": primary or str(error),
        "code": getattr(error, "sqlstate", None),
    }


def error_from(recorded) -> BaseException:
    """The library's error for a recorded error that the wire cannot give."""
    psycopg = _lib["module"]
    fields = recorded if isinstance(recorded, dict) else {"message": str(recorded)}
    message = str(fields.get("message") or "")
    code = fields.get("code")
    if isinstance(code, str):
        with contextlib.suppress(KeyError):
            return psycopg.errors.lookup(code)(message)
    found = getattr(psycopg, str(fields.get("name")), None)
    if isinstance(found, type) and issubclass(found, psycopg.Error):
        return found(message)
    return psycopg.Error(message)


# Replay ------------------------------------------------------------------------


def _cells(row, names: list[str]) -> list:
    if isinstance(row, list):
        return row
    if not isinstance(row, dict):
        return [None] * len(names)
    extra = row.get("$dup") if isinstance(row.get("$dup"), dict) else {}
    cells = []
    for column, name in enumerate(names):
        moved = extra.get(str(column))
        cells.append(moved.get(name) if isinstance(moved, dict) else row.get(name))
    return cells


def _loadable(cursor, oids: list[int], rows: list[list]) -> list[int]:
    """The type of each column, or text for a column whose recorded text
    the type's loader cannot read: a masked value in a typed column."""
    formats = _lib["module"].pq.Format
    out = list(oids)
    for column, oid in enumerate(oids):
        if oid == _TEXT:
            continue
        try:
            loader = cursor.adapters.get_loader(oid, formats.TEXT)(oid, cursor)
        except Exception:  # noqa: BLE001, S112 - psycopg then loads it as text too
            continue
        for row in rows:
            if row[column] is None:
                continue
            try:
                loader.load(row[column])
            except Exception:  # noqa: BLE001 - a mask: the app gets it as text
                out[column] = _TEXT
                break
    return out


def _tag(recorded: dict) -> str | None:
    """The command tag that the server sends again, with the row count."""
    command, count = recorded.get("command"), recorded.get("rowCount")
    if not isinstance(command, str):
        return None
    if not isinstance(count, int):
        return command
    return f"INSERT 0 {count}" if command == "INSERT" else f"{command} {count}"


def result_of(cursor, recorded: dict) -> wire.Result:
    fields = recorded.get("fields")
    rows = recorded.get("rows") if isinstance(recorded.get("rows"), list) else []
    if not isinstance(fields, list):
        if not rows:
            return wire.Result(None, [], _tag(recorded))
        fields = [{"name": name, "dataTypeID": _TEXT} for name in rows[0]]
    names = [str(field.get("name")) for field in fields]
    oids = [int(field.get("dataTypeID") or _TEXT) for field in fields]
    types = cursor.adapters.types
    arrays = [cells.array_of(types, oid) for oid in oids]
    texts = [
        [
            cells.cell_text(oid, value, array)
            for oid, array, value in zip(oids, arrays, cells_of, strict=True)
        ]
        for cells_of in (_cells(row, names) for row in rows)
    ]
    oids = _loadable(cursor, oids, texts)
    return wire.Result(
        list(zip(names, oids, strict=True)), texts, _tag(recorded) or f"SELECT {len(rows)}"
    )


def answer_of(cursor, recorded, sql: str) -> wire.Answer:
    if not isinstance(recorded, dict):
        return wire.Answer([wire.Result(None, [], "SELECT 0")], text=sql)
    more = recorded.get("more") if isinstance(recorded.get("more"), list) else []
    results = [result_of(cursor, item) for item in [recorded, *more] if isinstance(item, dict)]
    zone = recorded.get("timezone")
    return wire.Answer(results, timezone=zone if isinstance(zone, str) else None, text=sql)


def error_answer(recorded, sql: str) -> wire.Answer:
    fields = recorded if isinstance(recorded, dict) else {"message": str(recorded)}
    kept = {key: fields.get(key) for key in ("name", "code", "message")}
    return wire.Answer([], kept, None, sql)


def _target() -> dict | None:
    """Where a connection goes in replay: the bridge of the seeded server,
    as `reproit` with no password and no TLS, or the server in the app."""
    if _mode.mode() != "replay":
        return None
    if hook.seeded_store("postgres"):
        address = hook.seeded_address("postgres")
        if os.path.isabs(address):
            place = {"host": os.path.dirname(address), "port": "5432"}
        else:
            host, _, port = address.rpartition(":")
            place = {"host": host, "port": port}
        database = hook.seeded_database() or "reproit"
    else:
        folder = os.path.dirname(os.environ.get("REPROIT_REPLAY_SOCKET", "")) or "."
        place, database = dict(wire.server(folder).conninfo), "reproit"
    return {**place, "user": "reproit", "dbname": database, "password": "", "sslmode": "disable"}


def connect_args(conninfo, kwargs: dict) -> tuple[str, dict] | None:
    target = _target()
    if target is None:
        return None
    kept = {key: value for key, value in kwargs.items() if key in KEEP}
    return _lib["module"].conninfo.make_conninfo("", **target), kept


def _plain(connection) -> bool:
    """True when the connection is one of the server in the app."""
    server = wire.running()
    return server is not None and server.session(connection.info.backend_pid) is not None


def _fail_without_wire(answers: list[wire.Answer]) -> None:
    """A recorded error with no SQLSTATE (a lost connection) is raised as
    the library's error, not sent over the wire."""
    last = answers[-1] if answers else None
    if last is not None and last.error is not None and not last.error.get("code"):
        raise error_from(last.error)


def serve_sync(connection, answers: list[wire.Answer], call):
    _fail_without_wire(answers)
    server, pid = wire.running(), connection.info.backend_pid
    server.arm(pid, answers)
    # The real call only carries the answer, as live work does in record mode.
    try:
        with hook.driver_work():
            return call()
    finally:
        server.disarm(pid)


async def serve_async(connection, answers: list[wire.Answer], call):
    _fail_without_wire(answers)
    server, pid = wire.running(), connection.info.backend_pid
    server.arm(pid, answers)
    with _order.busy(), hook.driver_work():
        try:
            return await call()
        finally:
            server.disarm(pid)


def _type_name(oid: int) -> str:
    info = _lib["module"].postgres.types.get(oid)
    if info is None:
        return "text"
    return f"{info.name}[]" if info.oid != oid and info.array_oid == oid else info.name


def answered_statement(cursor, recorded: dict) -> tuple[str, list]:
    """Seeded replay of an answered read with a computed column (decision
    314): the seeded server gives the recorded rows, so the app gets them
    from psycopg with their types."""
    result = result_of(cursor, recorded)
    fields = result.fields or []
    if not fields:
        return "SELECT", []
    columns = [
        f'CAST(%s AS {_type_name(oid)}) AS "{name.replace(chr(34), chr(34) * 2)}"'
        for name, oid in fields
    ]
    select = "SELECT " + ", ".join(columns)
    if not result.rows:
        return select + " WHERE false", [None] * len(fields)
    params = [None if cell is None else cell.decode() for row in result.rows for cell in row]
    return " UNION ALL ".join([select] * len(result.rows)), params


def _built(cursor, query, params) -> tuple[str, list] | None:
    """The call of a statement, or None when the adapter does not record
    it: the capture is then incomplete, and the app's call runs as it is."""
    try:
        built = statement(cursor, query, params)
    except Exception:  # noqa: BLE001 - the app's call goes on (fail open)
        built = None
    if built is None:
        hook.mark_incomplete("psycopg: a statement is not recorded")
    return built


def _end_json(verb: str) -> dict:
    return {"command": verb, "rowCount": None, "rows": [], "fields": None}


# Sync hooks --------------------------------------------------------------------


def _give_sync(cursor, connection, answer: wire.Answer, recorded, again):
    """Gives the app a replayed result through psycopg itself."""
    if _plain(connection):
        return serve_sync(connection, [answer], again)
    if answer.error is not None:
        raise error_from(answer.error)
    with hook.driver_work():
        return again(*answered_statement(cursor, recorded))


def _hooked_execute(real):
    def execute(self, query, params=None, *, prepare=None, binary=None):
        def again(sql=query, values=params):
            return real(self, sql, values, prepare=prepare, binary=binary)

        if hook.passthrough():
            return again()
        built = _built(self, query, params)
        if built is None:
            return again()

        def live():
            again(query, seeded_params(params))
            results = _results(self)
            catalog = catalog_sync(self.connection, results)
            return recorded_of(self.connection, results, catalog), self

        try:
            value = hook.effect_sync(
                lambda: call_of(built), live, _Replayed, error_json, _ReplayedError
            )
        except _ReplayedError as replayed:
            answer = error_answer(replayed.recorded, built[0])
            return _give_sync(self, self.connection, answer, replayed.recorded, again)
        if isinstance(value, _Replayed):
            answer = answer_of(self, value.recorded, built[0])
            return _give_sync(self, self.connection, answer, value.recorded, again)
        return value

    return execute


class _Batch:
    """One real `executemany` and the result of each statement, so each
    statement is its own call, as a loop of `execute` calls would be."""

    def __init__(self, cursor) -> None:
        self.cursor = cursor
        self.results: list = []
        self.error: BaseException | None = None
        self.catalog = None

    def recorded(self, index: int):
        if index < len(self.results):
            return recorded_of(self.cursor.connection, [self.results[index]], self.catalog), None
        raise self.error or RuntimeError("psycopg gave no result for a statement")


def _batch_calls(cursor, query, params_seq):
    sets = list(params_seq)
    built = [_built(cursor, query, params) for params in sets]
    return sets, (built if sets and None not in built else None)


def _hooked_executemany(real):
    def executemany(self, query, params_seq, *, returning=False):
        if hook.passthrough():
            return real(self, query, params_seq, returning=returning)
        sets, built = _batch_calls(self, query, params_seq)
        if built is None:
            return real(self, query, sets, returning=returning)
        batch = _Batch(self)

        def run():
            token = _tap.set((self, batch.results))
            try:
                real(self, query, [seeded_params(params) for params in sets], returning=returning)
            except Exception as error:  # noqa: BLE001 - raised at its statement
                batch.error = error
            finally:
                _tap.reset(token)
            batch.catalog = catalog_sync(self.connection, batch.results)

        answers = []
        for index, each in enumerate(built):

            def live(index=index):
                if index == 0:
                    run()
                return batch.recorded(index)

            try:
                value = hook.effect_sync(
                    lambda each=each: call_of(each), live, _Replayed, error_json, _ReplayedError
                )
            except _ReplayedError as replayed:
                answers.append(error_answer(replayed.recorded, each[0]))
                break
            if isinstance(value, _Replayed):
                answers.append(answer_of(self, value.recorded, each[0]))
        if answers:
            again = lambda: real(self, query, sets, returning=returning)  # noqa: E731
            return serve_sync(self.connection, answers, again)
        return None

    return executemany


def _hooked_end(real, verb: str):
    """`commit` and `rollback`: a call when a transaction is open, because
    psycopg then sends the statement."""

    def end(self):
        if hook.passthrough() or self.info.transaction_status == _lib["idle"]:
            return real(self)

        def live():
            real(self)
            return _end_json(verb), None

        try:
            value = hook.effect_sync(
                lambda: call_of((verb, [])), live, _Replayed, error_json, _ReplayedError
            )
        except _ReplayedError as replayed:
            answer = error_answer(replayed.recorded, verb)
            return _give_sync(None, self, answer, replayed.recorded, lambda: real(self))
        if isinstance(value, _Replayed) and _plain(self):
            return serve_sync(self, [answer_of(None, value.recorded, verb)], lambda: real(self))
        return None

    return end


def _hooked_connect(real):
    def connect(cls, conninfo="", **kwargs):
        with hook.driver_work():
            replaced = connect_args(conninfo, kwargs)
            if replaced is None:
                return real(cls, conninfo, **kwargs)
            return real(cls, replaced[0], **replaced[1])

    return classmethod(connect)


# Async hooks -------------------------------------------------------------------


async def _give_async(cursor, connection, answer: wire.Answer, recorded, again):
    if _plain(connection):
        return await serve_async(connection, [answer], again)
    if answer.error is not None:
        raise error_from(answer.error)
    with hook.driver_work():
        return await again(*answered_statement(cursor, recorded))


def _hooked_execute_async(real):
    async def execute(self, query, params=None, *, prepare=None, binary=None):
        def again(sql=query, values=params):
            return real(self, sql, values, prepare=prepare, binary=binary)

        if hook.passthrough():
            return await again()
        built = _built(self, query, params)
        if built is None:
            return await again()

        async def live():
            await again(query, seeded_params(params))
            results = _results(self)
            catalog = await catalog_async(self.connection, results)
            return recorded_of(self.connection, results, catalog), self

        try:
            value = await hook.effect(
                lambda: call_of(built), live, _Replayed, error_json, _ReplayedError
            )
        except _ReplayedError as replayed:
            answer = error_answer(replayed.recorded, built[0])
            return await _give_async(self, self.connection, answer, replayed.recorded, again)
        if isinstance(value, _Replayed):
            answer = answer_of(self, value.recorded, built[0])
            return await _give_async(self, self.connection, answer, value.recorded, again)
        return value

    return execute


def _hooked_executemany_async(real):
    async def executemany(self, query, params_seq, *, returning=False):
        if hook.passthrough():
            return await real(self, query, params_seq, returning=returning)
        sets, built = _batch_calls(self, query, params_seq)
        if built is None:
            return await real(self, query, sets, returning=returning)
        batch = _Batch(self)

        async def run():
            token = _tap.set((self, batch.results))
            try:
                seeded = [seeded_params(params) for params in sets]
                await real(self, query, seeded, returning=returning)
            except Exception as error:  # noqa: BLE001 - raised at its statement
                batch.error = error
            finally:
                _tap.reset(token)
            batch.catalog = await catalog_async(self.connection, batch.results)

        answers = []
        for index, each in enumerate(built):

            async def live(index=index):
                if index == 0:
                    await run()
                return batch.recorded(index)

            try:
                value = await hook.effect(
                    lambda each=each: call_of(each), live, _Replayed, error_json, _ReplayedError
                )
            except _ReplayedError as replayed:
                answers.append(error_answer(replayed.recorded, each[0]))
                break
            if isinstance(value, _Replayed):
                answers.append(answer_of(self, value.recorded, each[0]))
        if answers:
            again = lambda: real(self, query, sets, returning=returning)  # noqa: E731
            return await serve_async(self.connection, answers, again)
        return None

    return executemany


def _hooked_end_async(real, verb: str):
    async def end(self):
        if hook.passthrough() or self.info.transaction_status == _lib["idle"]:
            return await real(self)

        async def live():
            await real(self)
            return _end_json(verb), None

        try:
            value = await hook.effect(
                lambda: call_of((verb, [])), live, _Replayed, error_json, _ReplayedError
            )
        except _ReplayedError as replayed:
            answer = error_answer(replayed.recorded, verb)
            return await _give_async(None, self, answer, replayed.recorded, lambda: real(self))
        if isinstance(value, _Replayed) and _plain(self):
            answer = answer_of(None, value.recorded, verb)
            return await serve_async(self, [answer], lambda: real(self))
        return None

    return end


def _hooked_connect_async(real):
    async def connect(cls, conninfo="", **kwargs):
        with hook.driver_work():
            replaced = connect_args(conninfo, kwargs)
            if replaced is None:
                return await real(cls, conninfo, **kwargs)
            return await real(cls, replaced[0], **replaced[1])

    return classmethod(connect)


# Install -----------------------------------------------------------------------


def _unrecorded(real, what: str):
    """A psycopg API that the adapter does not record: the capture is
    incomplete, and the call runs as it is."""

    def call(self, *args, **kwargs):
        if not hook.passthrough():
            hook.mark_incomplete(f"psycopg: {what} is not recorded")
        return real(self, *args, **kwargs)

    return call


def _tapped(real):
    def _set_results(self, results):
        tap = _tap.get()
        if tap is not None and tap[0] is self:
            tap[1].extend(results)
        return real(self, results)

    return _set_results


def _own(klass, name: str):
    """The class that defines `name` for `klass`, and its function."""
    for owner in klass.__mro__:
        if name in owner.__dict__:
            return owner, owner.__dict__[name]
    raise AttributeError(f"{klass.__name__}.{name}")


def install(psycopg) -> None:
    pq = psycopg.pq
    raw = [getattr(psycopg, name, None) for name in ("RawCursor", "AsyncRawCursor")]
    _lib.update(
        module=psycopg,
        raw=tuple(klass for klass in raw if klass is not None),
        tuples=pq.ExecStatus.TUPLES_OK,
        idle=pq.TransactionStatus.IDLE,
        intrans=pq.TransactionStatus.INTRANS,
        tuple_row=psycopg.rows.tuple_row,
    )
    sync, coro = psycopg.Connection, psycopg.AsyncConnection
    hooked = {
        (psycopg.Cursor, "execute"): _hooked_execute,
        (psycopg.Cursor, "executemany"): _hooked_executemany,
        (psycopg.AsyncCursor, "execute"): _hooked_execute_async,
        (psycopg.AsyncCursor, "executemany"): _hooked_executemany_async,
        (sync, "commit"): lambda real: _hooked_end(real, "COMMIT"),
        (sync, "rollback"): lambda real: _hooked_end(real, "ROLLBACK"),
        (coro, "commit"): lambda real: _hooked_end_async(real, "COMMIT"),
        (coro, "rollback"): lambda real: _hooked_end_async(real, "ROLLBACK"),
    }
    unrecorded = {
        (psycopg.Cursor, "stream"): "Cursor.stream",
        (psycopg.Cursor, "copy"): "Cursor.copy",
        (psycopg.AsyncCursor, "stream"): "AsyncCursor.stream",
        (psycopg.AsyncCursor, "copy"): "AsyncCursor.copy",
        (psycopg.ServerCursor, "execute"): "a server cursor",
        (psycopg.AsyncServerCursor, "execute"): "a server cursor",
    }
    # Each name is found before any is patched, so a library that changed is
    # not half hooked.
    found = {key: _own(*key)[1] for key in [*hooked, *unrecorded]}
    owner, real_set = _own(psycopg.Cursor, "_set_results")
    connects = {klass: _own(klass, "connect")[1].__func__ for klass in (sync, coro)}
    for (klass, name), wrap in hooked.items():
        setattr(klass, name, wrap(found[klass, name]))
    for (klass, name), what in unrecorded.items():
        setattr(klass, name, _unrecorded(found[klass, name], what))
    owner._set_results = _tapped(real_set)
    sync.connect = _hooked_connect(connects[sync])
    coro.connect = _hooked_connect_async(connects[coro])
    psycopg.connect = sync.connect
