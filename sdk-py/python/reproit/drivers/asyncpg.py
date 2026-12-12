"""asyncpg (Postgres), the model of `hooks/pg.ts` in the Node.js SDK.

The adapter hooks `fetch`, `fetchrow`, `fetchval`, `fetchmany`, `execute`,
and `executemany` of `Connection`, which a pool and its connection proxy also
call. `prepare` gives a statement whose runs record the same way
(`asyncpg_prepared`, decision 432). Each call records its SQL, its
parameters, and its result: the rows, the name and type OID of each column,
the table and column that each column came from (`origins`), and the server
version. A value that JSON has no type for is text in the form Postgres
reads, and `fields` keeps its Python type, so replay gives the same `Record`
values. Bytes are `{"$bytes": base64}`.

Connecting, a pool's new connection with its `init`, a pool's reset, and a
type codec are driver work. In strict replay a connection has no server: the
startup and the driver's own simple queries get an answer in this process.
In seeded replay each connection goes to the bridge of the seeded Postgres
as `reproit` with no TLS, whatever the app configured (decision 338).
"""

from __future__ import annotations

import asyncio
import base64
import builtins
import contextlib
import contextvars
import ipaddress
import json
import math
import os
import re
import struct
from datetime import date, datetime, time, timedelta
from decimal import Decimal
from uuid import UUID

from .. import _mode, hook

LIBRARIES = ("asyncpg",)

# The statement of the call that runs in this context, as `_do_execute` gives it.
_STATEMENT: contextvars.ContextVar[list | None] = contextvars.ContextVar(
    "reproit_asyncpg_statement", default=None
)
# The parts of a connect call that name the server. Replay replaces them.
_ENDPOINT = (
    "dsn", "host", "port", "user", "password", "passfile", "database", "ssl", "direct_tls",
    "ssl_negotiation", "target_session_attrs", "krbsrvname", "gsslib",
)  # fmt: skip
# A host that no resolver knows: strict replay answers it in this process.
REPLAY_HOST = "reproit-replay.invalid"
# Origins of each statement text, at most this many. A failed lookup is not
# cached, and after this many failures the server is not asked again.
ORIGINS_CACHED = 1024
ORIGIN_FAILURES = 8
PLAN_DEPTH = 64
_EXPLAINABLE = ("select", "with", "insert", "update", "delete", "values", "table", "merge")
_IDENT = r'(?:[A-Za-z_][A-Za-z0-9_$]*|"(?:[^"]|"")+")'
_COLUMN = re.compile(rf"^({_IDENT})\.({_IDENT})$")
_BARE = re.compile(rf"^{_IDENT}$")

_state: dict = {"origins": {}, "failures": 0, "record": None}


class _UnkeptError(TypeError):
    """A value whose type the capture cannot hold."""


# Values ----------------------------------------------------------------------


# An interval is its seconds as a decimal number: Postgres reads a bare number
# as seconds, and default masking keeps a number raw, as for any duration.
def _seconds(value: timedelta) -> str:
    return str(Decimal(value // timedelta(microseconds=1)).scaleb(-6))


def _interval(text: str) -> timedelta:
    return timedelta(microseconds=int(Decimal(text).scaleb(6)))


# The types whose values are text in a capture, and how replay reads them back.
_TEXT = {
    "datetime": datetime.fromisoformat,
    "date": date.fromisoformat,
    "time": time.fromisoformat,
    "Decimal": Decimal,
    "UUID": UUID,
    "float": float,
    "timedelta": _interval,
    "IPv4Address": ipaddress.ip_address,
    "IPv6Address": ipaddress.ip_address,
    "IPv4Interface": ipaddress.ip_interface,
    "IPv6Interface": ipaddress.ip_interface,
    "IPv4Network": ipaddress.ip_network,
    "IPv6Network": ipaddress.ip_network,
}


def encode(value):
    """A value in the JSON form of a capture. Raises `_UnkeptError`."""
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else repr(value)
    if isinstance(value, (bytes, bytearray, memoryview)):
        return {"$bytes": base64.b64encode(bytes(value)).decode()}
    # Only plain sequences: asyncpg's Point, Box, and Line are tuples too.
    if type(value) in (list, tuple):
        return [encode(item) for item in value]
    if isinstance(value, dict) and all(isinstance(key, str) for key in value):
        return {key: encode(item) for key, item in value.items()}
    if isinstance(value, timedelta):
        return _seconds(value)
    if isinstance(value, (date, time)):
        return value.isoformat()
    if type(value).__name__ in _TEXT:
        return str(value)
    raise _UnkeptError(type(value).__name__)


def kind_of(value) -> str | None:
    """The Python type of the first value that is text in a capture."""
    if isinstance(value, (list, tuple)):
        return next((kind for item in value if (kind := kind_of(item))), None)
    name = type(value).__name__
    return name if name in _TEXT else None


def decode(value, kind: str | None):
    """A value from its JSON form. A mask stays text, as in the other SDKs."""
    if isinstance(value, list):
        return [decode(item, kind) for item in value]
    if isinstance(value, dict):
        if set(value) == {"$bytes"} and isinstance(value["$bytes"], str):
            return base64.b64decode(value["$bytes"])
        return {key: decode(item, None) for key, item in value.items()}
    if kind == "float" and isinstance(value, int) and not isinstance(value, bool):
        return float(value)
    if isinstance(value, str) and kind in _TEXT:
        with contextlib.suppress(ValueError, ArithmeticError):
            return _TEXT[kind](value)
    return value


def _params(args, many: bool):
    try:
        return [encode(list(each)) for each in args] if many else encode(list(args))
    except Exception as error:  # noqa: BLE001 - the call still runs
        hook.mark_incomplete(f"asyncpg cannot record a parameter of type {error}")
        return [repr(arg) for arg in args]


def _seeded_args(args, many: bool):
    """The app's arguments with each mask as its stand-in (decision 325)."""
    if not hook.seeded_store("postgres"):
        return args
    if many:
        return [tuple(hook.seeded_value(arg) for arg in each) for each in args]
    return tuple(hook.seeded_value(arg) for arg in args)


# Results ---------------------------------------------------------------------


def _version(connection) -> int | None:
    version = connection.get_server_version()
    return version.major * 10_000 + version.minor if version.major >= 10 else None


def _column_kind(rows, index: int) -> str | None:
    return next((kind for row in rows if (kind := kind_of(row[index])) is not None), None)


async def _result(connection, query: str, rows, count: int) -> dict:
    """The recorded form of rows: values by column name, and the columns."""
    stmt = (_STATEMENT.get() or [None])[-1]
    attributes = stmt._get_attributes() if stmt is not None else ()
    names = [attribute.name for attribute in attributes] or (list(rows[0].keys()) if rows else [])
    if len(set(names)) < len(names):
        hook.mark_incomplete("asyncpg: two result columns share a name")
    kinds = [_column_kind(rows, index) for index in range(len(names))]
    fields = []
    for index, name in enumerate(names):
        field = {"name": name, "dataTypeID": attributes[index].type.oid if attributes else None}
        fields.append({**field, "python": kinds[index]} if kinds[index] else field)
    encoded = [{name: encode(row[i]) for i, name in enumerate(names)} for row in rows]
    return {
        "rows": encoded,
        "rowCount": len(rows),
        "fields": fields,
        "origins": await _origins(connection, query, names, count),
        "server_version_num": _version(connection),
    }


def _records(recorded) -> list:
    """The `Record` of each recorded row, with the columns in their order."""
    if not isinstance(recorded, dict):
        return []
    fields = [field for field in recorded.get("fields") or [] if isinstance(field, dict)]
    names = [field.get("name") for field in fields]
    kinds = [field.get("python") for field in fields]
    mapping: dict = {}
    for index, name in enumerate(names):
        mapping.setdefault(name, index)
    rows = [row for row in recorded.get("rows") or [] if isinstance(row, dict)]
    make = _state["record"]
    columns = list(zip(names, kinds, strict=True))
    return [make(mapping, tuple(decode(row.get(n), k) for n, k in columns)) for row in rows]


# Origins ---------------------------------------------------------------------


def _unquote(name: str) -> str:
    return name[1:-1].replace('""', '"') if name.startswith('"') else name


def plan_origins(explained) -> list:
    """`(table, column)` or None for each output column of a plan, from
    `EXPLAIN (VERBOSE, FORMAT JSON)`. A column of a plan with one table has
    no alias. An alias that names two tables, a subquery, and an expression
    give None: the column is computed."""
    plan = explained[0]["Plan"]
    tables: dict = {}

    def walk(node: dict, depth: int) -> None:
        if depth > PLAN_DEPTH:
            raise ValueError("the plan is too deep")
        if "Relation Name" in node and "Alias" in node:
            schema, table = node.get("Schema", "public"), node["Relation Name"]
            name = table if schema == "public" else f"{schema}.{table}"
            alias = node["Alias"]
            tables[alias] = name if tables.get(alias, name) == name else None
        for child in node.get("Plans", ()):
            walk(child, depth + 1)

    walk(plan, 0)
    only = next(iter(tables.values())) if len(tables) == 1 else None
    origins = []
    for expression in plan.get("Output", ()):
        found = _COLUMN.match(expression)
        if found:
            table, column = tables.get(_unquote(found[1])), found[2]
        else:
            bare = _BARE.match(expression)
            table, column = (only, bare[0]) if bare else (None, "")
        origins.append((table, _unquote(column)) if table else None)
    return origins


_IN_TRANSACTION = (
    "SAVEPOINT reproit_origins",
    "ROLLBACK TO SAVEPOINT reproit_origins; RELEASE SAVEPOINT reproit_origins",
)


async def _explain(connection, query: str, count: int):
    """The generic plan of a statement, from the server, as driver work. A
    plan for the app's own values can fold a filter away: `id = NULL` reads
    no table. The lookup runs in its own transaction, or in a savepoint of
    the app's, so its setting and a failure end with it."""
    run = _state["real"]
    inside = connection.is_in_transaction()
    start, undo = _IN_TRANSACTION if inside else ("BEGIN", "ROLLBACK")
    prepared = False
    try:
        await run["execute"](connection, f"{start}; SET LOCAL plan_cache_mode = force_generic_plan")
        await run["execute"](connection, f"PREPARE reproit_origins AS {query}")
        prepared = True
        nulls = f"({', '.join(['NULL'] * count)})" if count else ""
        sql = f"EXPLAIN (VERBOSE, FORMAT JSON) EXECUTE reproit_origins{nulls}"
        text = await run["fetchval"](connection, sql)
    finally:
        await run["execute"](connection, undo)
        if prepared:
            await run["execute"](connection, "DEALLOCATE reproit_origins")
    return json.loads(text) if isinstance(text, str) else text


async def _origins(connection, query: str, names: list, count: int) -> list | None:
    """One origin per column: the table and column it came from, or nulls
    for a computed one (decision 93). None when the plan is not known."""
    words = query.lstrip().split(None, 1)
    if not names or not words or words[0].lower().rstrip("(") not in _EXPLAINABLE:
        return [] if not names else None
    found = _state["origins"].get(query)
    if found is None:
        if _state["failures"] >= ORIGIN_FAILURES:
            return None
        try:
            found = plan_origins(await _explain(connection, query, count))
        except Exception:  # noqa: BLE001 - a lookup that fails leaves the origins unknown
            _state["failures"] += 1
            return None
        if len(_state["origins"]) < ORIGINS_CACHED:
            _state["origins"][query] = found
    origins = []
    for index, name in enumerate(names):
        place = found[index] if index < len(found) else None
        table, column = place or (None, None)
        origins.append({"name": name, "table": table, "column": column})
    return origins


# Errors ----------------------------------------------------------------------


def error_json(error: BaseException) -> dict:
    found = {"name": type(error).__name__, "message": str(error)}
    as_dict = getattr(error, "as_dict", None)
    if callable(as_dict) and getattr(error, "sqlstate", None):
        found.update({k: str(v) for k, v in as_dict().items() if v is not None})
    return found


def error_from(recorded) -> BaseException:
    """The library's own error: a server error by its SQLSTATE, else the
    asyncpg, asyncio, or built-in exception of the recorded name."""
    import asyncpg.exceptions as errors

    if not isinstance(recorded, dict):
        return hook.HookError(recorded)
    if recorded.get("sqlstate"):
        letters = type(errors.PostgresError)._field_map.items()
        fields = {k: str(recorded[name]) for k, name in letters if recorded.get(name) is not None}
        return errors.PostgresError.new(fields)
    name = str(recorded.get("name", ""))
    for module in (errors, asyncio, builtins):
        kind = getattr(module, name, None)
        if isinstance(kind, type) and issubclass(kind, Exception):
            with contextlib.suppress(Exception):
                return kind(recorded.get("message", ""))
    return hook.HookError(recorded)


def _timed_out(connection, timeout):
    """The library's own timeout for a call that had no end at the crash:
    the call's `timeout`, else the connection's `command_timeout`."""
    config = getattr(connection, "_config", None)
    seconds = timeout if timeout is not None else getattr(config, "command_timeout", None)
    if not seconds:
        return None

    async def wait():
        await asyncio.sleep(seconds)
        raise asyncio.TimeoutError

    return wait


# The hooked calls --------------------------------------------------------------

# Each shape: rows of the library's result, the app's value, and the app's
# value from the recording.
_ROWS = (lambda r: r, lambda r: r, _records)
_ROW = (lambda r: [] if r is None else [r], lambda r: r, lambda c: (_records(c) or [None])[0])

_STATUS = (lambda _: None, lambda r: r, lambda c: c.get("status") if isinstance(c, dict) else None)
_NONE = (lambda _: None, lambda r: r, lambda _: None)


def _method(real, shape, many=False):
    """A hooked `Connection` method. With `many`, its one argument holds the
    arguments of each run (`executemany`, `fetchmany`)."""

    async def method(self, query, *args, timeout=None, **options):
        if hook.passthrough():
            return await real(self, query, *args, timeout=timeout, **options)
        given = list(args[0]) if many else args

        def run(values):
            spread = (values,) if many else values
            return real(self, query, *spread, timeout=timeout, **options)

        return await _call(self, query, given, run, shape, timeout, many)

    return method


def _fetchval(fetchval, fetchrow):
    """`fetchval` records the row that it reads, so seeded replay can seed it."""

    async def method(self, query, *args, column=0, timeout=None):
        if hook.passthrough():
            return await fetchval(self, query, *args, column=column, timeout=timeout)

        def pick(row):
            return None if row is None else row[column]

        def run(values):
            return fetchrow(self, query, *values, timeout=timeout)

        shape = (_ROW[0], pick, lambda recorded: pick(_ROW[2](recorded)))
        return await _call(self, query, args, run, shape, timeout)

    return method


def _hook_methods(connection_class) -> None:
    names = ("fetch", "fetchrow", "fetchval", "execute", "executemany", "fetchmany")
    real = {name: getattr(connection_class, name, None) for name in names}
    _state["real"] = real
    for name, shape in (("fetch", _ROWS), ("fetchrow", _ROW), ("execute", _STATUS)):
        setattr(connection_class, name, _method(real[name], shape))
    connection_class.fetchval = _fetchval(real["fetchval"], real["fetchrow"])
    connection_class.executemany = _method(real["executemany"], _NONE, many=True)
    if real["fetchmany"] is not None:  # asyncpg 0.30 and later
        connection_class.fetchmany = _method(real["fetchmany"], _ROWS, many=True)


async def _call(connection, query, args, run, shape, timeout, many=False, status=None):
    """`status` gives the status text of a prepared statement after its run."""
    rows_of, value_of, from_recorded = shape

    async def live():
        token = _STATEMENT.set([])
        try:
            values = _seeded_args(args, many)
            result = await run(values)
            count = len((values[0] if values else ()) if many else values)
            recorded = await _recorded(connection, query, count, rows_of(result), result)
            if status is not None and isinstance(recorded, dict):
                recorded["status"] = status()
        finally:
            _STATEMENT.reset(token)
        return recorded, value_of(result)

    def call():
        return {"kind": "database", "call": {"sql": query, "params": _params(args, many)}}

    pending = _timed_out(connection, timeout)
    return await hook.effect(call, live, from_recorded, error_json, error_from, pending)


async def _recorded(connection, query, count, rows, result) -> dict | None:
    """The recorded result. A fault here never changes the app's result: the
    capture is marked incomplete instead (fail open)."""
    try:
        if rows is None:
            return {"status": result if isinstance(result, str) else None}
        return await _result(connection, query, rows, count)
    except Exception as error:  # noqa: BLE001 - the app keeps its result
        unkept = isinstance(error, _UnkeptError)
        what = f"a value of type {error}" if unkept else f"a result: {type(error).__name__} {error}"
        hook.mark_incomplete(f"asyncpg cannot record {what}")
        return None


# Connections -------------------------------------------------------------------


def _message(kind: bytes, body: bytes) -> bytes:
    return kind + struct.pack("!i", len(body) + 4) + body


_SETTINGS = {
    "server_version": "17.0", "server_encoding": "UTF8", "client_encoding": "UTF8",
    "DateStyle": "ISO, MDY", "integer_datetimes": "on", "standard_conforming_strings": "on",
    "TimeZone": "UTC",
}  # fmt: skip
_READY = _message(b"Z", b"I")
_STARTED = (
    _message(b"R", struct.pack("!i", 0))
    + b"".join(_message(b"S", f"{k}\0{v}\0".encode()) for k, v in _SETTINGS.items())
    + _message(b"K", struct.pack("!ii", 1, 1))
    + _READY
)
_REFUSED = _message(b"E", b"SERROR\0C08000\0Mreproit replay: no Postgres server\0\0")


class _NoServer(asyncio.Transport):
    """The socket of a connection in strict replay. It answers the startup
    and the driver's own simple queries (a pool's reset), and refuses each
    other statement: the hooked calls never reach it."""

    def __init__(self, loop, protocol) -> None:
        super().__init__()
        self._loop, self._protocol = loop, protocol
        self._buffer, self._started, self._closed, self._failed = b"", False, False, False

    def write(self, data) -> None:
        self._buffer += bytes(data)
        while not self._closed and self._next():
            pass

    def writelines(self, list_of_data) -> None:
        self.write(b"".join(bytes(data) for data in list_of_data))

    def _next(self) -> bool:
        buffer = self._buffer
        if not self._started:
            if len(buffer) < 8 or len(buffer) < struct.unpack("!i", buffer[:4])[0]:
                return False
            size, code = struct.unpack("!ii", buffer[:8])
            self._buffer = buffer[size:]
            if code in (80877103, 80877104):  # SSL and GSS encryption requests
                self._send(b"N")
            elif code == 80877102:  # a cancel request
                self.close()
            else:
                self._started = True
                self._send(_STARTED)
            return True
        if len(buffer) < 5 or len(buffer) < 1 + struct.unpack("!i", buffer[1:5])[0]:
            return False
        kind, size = buffer[:1], struct.unpack("!i", buffer[1:5])[0]
        self._buffer = buffer[1 + size :]
        if kind == b"X":
            self.close()
        elif kind == b"Q":
            self._send(_message(b"C", b"RESET\0") + _READY)
        elif kind == b"S":
            self._failed = False
            self._send(_READY)
        elif kind != b"H" and not self._failed:
            self._failed = True
            self._send(_REFUSED)
        return True

    def _send(self, data: bytes) -> None:
        self._loop.call_soon(lambda: None if self._closed else self._protocol.data_received(data))

    def get_extra_info(self, name, default=None):
        return default

    def is_closing(self) -> bool:
        return self._closed

    def pause_reading(self) -> None:
        pass

    def resume_reading(self) -> None:
        pass

    def close(self) -> None:
        if not self._closed:
            self._closed = True
            self._loop.call_soon(self._protocol.connection_lost, None)

    def abort(self) -> None:
        self.close()


def _no_server(loop_class) -> None:
    """Strict replay: a connection to `REPLAY_HOST` gets a `_NoServer`."""
    real = loop_class.create_connection
    if getattr(real, "_reproit", False):
        return

    async def create_connection(self, factory, host=None, port=None, **kwargs):
        if host != REPLAY_HOST:
            return await real(self, factory, host, port, **kwargs)
        protocol = factory()
        transport = _NoServer(self, protocol)
        protocol.connection_made(transport)
        return transport, protocol

    create_connection._reproit = True
    loop_class.create_connection = create_connection


def _endpoint(kwargs: dict) -> dict:
    """The connect arguments in replay: the seeded server's bridge, else a
    host with no server."""
    kept = {key: value for key, value in kwargs.items() if key not in _ENDPOINT}
    if not hook.seeded_store("postgres"):
        _no_server(type(kwargs.get("loop") or asyncio.get_running_loop()))
        host, port, database = REPLAY_HOST, 5432, "reproit"
    else:
        address = hook.seeded_address("postgres")
        if os.path.isabs(address):  # a socket that asyncpg finds by its folder
            host, port = os.path.dirname(address), 5432
        else:
            host, port = address.rsplit(":", 1)
        database = hook.seeded_database()
    endpoint = {"host": host, "port": int(port), "user": "reproit", "database": database}
    return {**kept, **endpoint, "password": "reproit", "ssl": False}


def _driver_work(real, replayed=None):
    """`real` as driver work. In strict replay `replayed` runs instead."""

    async def work(*args, **kwargs):
        if replayed is not None and _mode.mode() == "replay" and not hook.seeded_store("postgres"):
            return replayed(*args, **kwargs)
        with hook.driver_work():
            return await real(*args, **kwargs)

    return work


def _not_hooked(real, name: str):
    """A call that the capture cannot hold: its operation is incomplete."""

    def call(*args, **kwargs):
        hook.mark_incomplete(f"asyncpg Connection.{name} is not recorded")
        return real(*args, **kwargs)

    return call


def install(asyncpg) -> None:
    import asyncpg.connection
    import asyncpg.pgproto.pgproto
    import asyncpg.pool
    import asyncpg.protocol.protocol

    _state["record"] = asyncpg.protocol.protocol._create_record
    # The UUID type of asyncpg's own codec, a subclass of `uuid.UUID`.
    _TEXT["UUID"] = getattr(asyncpg.pgproto.pgproto, "UUID", UUID)
    connection_class = asyncpg.connection.Connection
    real_do = connection_class._do_execute

    async def _do_execute(self, query, executor, timeout, *args, **kwargs):
        result, stmt = await real_do(self, query, executor, timeout, *args, **kwargs)
        seen = _STATEMENT.get()
        if seen is not None:
            seen.append(stmt)
        return result, stmt

    connection_class._do_execute = _do_execute
    _hook_methods(connection_class)
    real_connect = asyncpg.connection.connect

    async def connect(dsn=None, **kwargs):
        if _mode.mode() == "replay":
            dsn, kwargs = None, _endpoint(kwargs)
        with hook.driver_work():
            return await real_connect(dsn, **kwargs)

    asyncpg.connection.connect = asyncpg.connect = connect
    pool = asyncpg.pool.Pool
    if hasattr(pool, "_get_new_connection"):
        pool._get_new_connection = _driver_work(pool._get_new_connection)
    connection_class.reset = _driver_work(connection_class.reset)
    for name in ("set_type_codec", "reset_type_codec", "set_builtin_type_codec"):
        # A codec reads values from the server. Strict replay has the values.
        setattr(connection_class, name, _driver_work(getattr(connection_class, name), _nothing))
    from . import asyncpg_prepared

    connection_class.prepare = asyncpg_prepared.hooked(connection_class.prepare)
    for name in _NOT_RECORDED:
        if hasattr(connection_class, name):
            setattr(connection_class, name, _not_hooked(getattr(connection_class, name), name))


# Calls that the adapter does not record. Each marks its capture incomplete.
_NOT_RECORDED = (
    "cursor", "copy_from_table", "copy_from_query", "copy_to_table",
    "copy_records_to_table",
)  # fmt: skip


def _nothing(*_args, **_kwargs) -> None:
    return None
