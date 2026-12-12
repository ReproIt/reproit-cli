"""asyncpg prepared statements (decision 432), as SQLAlchemy runs every
statement: `prepare`, then `get_attributes` for the cursor's columns, then
`fetch`, then `get_statusmsg` for the row count.

Each run of a statement in an operation records two effects. The first is
its description: the call `DESCRIBE <sql>` with the name and type of each
column and parameter. The second is the run itself, as `Connection.fetch`
records it, with the status text. In strict replay `prepare` has no server,
so it replays the description of the first run, which the app reads before
the run. Each later run replays its own description, so replay uses one
description for each recorded run, also when the app keeps its statements
and replay starts with none. A `prepare` that the server refuses records
its description as the error.

In strict replay a statement of the driver or the pool (driver work, for
example SQLAlchemy's first-connect queries) gets the answer that the
psycopg replay server gives it.
"""

from __future__ import annotations

from .. import _mode, hook
from . import asyncpg as adapter
from .psycopg_wire import Session, driver_answer


def _strict() -> bool:
    return _mode.mode() == "replay" and not hook.seeded_store("postgres")


def _type_json(kind) -> dict:
    return {"oid": kind.oid, "name": kind.name, "kind": kind.kind, "schema": kind.schema}


def _described(real) -> dict:
    fields = [{"name": a.name, "type": _type_json(a.type)} for a in real.get_attributes()]
    return {"fields": fields, "parameters": [_type_json(t) for t in real.get_parameters()]}


def _describe_call(query: str):
    return lambda: {"kind": "database", "call": {"sql": f"DESCRIBE {query}", "params": []}}


def _driver_answer(query: str):
    """The fields, rows, and status of a driver statement in strict replay."""
    import asyncpg

    answer = driver_answer(query, Session(pid=0))
    if answer.error is not None:
        raise asyncpg.exceptions.InternalServerError(answer.error["message"])
    result = answer.results[-1] if answer.results else None
    fields = (result.fields or []) if result else []
    text = {"oid": 25, "name": "text", "kind": "scalar", "schema": "pg_catalog"}
    described = {"fields": [{"name": name, "type": text} for name, _ in fields], "parameters": []}
    mapping = {name: index for index, (name, _) in enumerate(fields)}
    make = adapter._state["record"]
    rows = [
        make(mapping, tuple(None if v is None else v.decode() for v in row))
        for row in (result.rows if result else [])
    ]
    return described, rows, result.tag if result else None


def _types(described: dict, key: str) -> tuple:
    from asyncpg.types import Attribute, Type

    def kind(found: dict):
        return Type(found["oid"], found["name"], found["kind"], found["schema"])

    if key == "parameters":
        return tuple(kind(found) for found in described.get(key) or [])
    return tuple(Attribute(f["name"], kind(f["type"])) for f in described.get(key) or [])


class Prepared:
    """A prepared statement of the app. `real` is asyncpg's, or None in
    strict replay, where `described` is the description of the next run."""

    def __init__(self, connection, query: str, real, described: dict | None = None) -> None:
        self._connection, self._query, self._real = connection, query, real
        self._described, self._banked, self._status = described, described is not None, None

    def get_query(self) -> str:
        return self._query

    def get_name(self) -> str:
        return self._real.get_name() if self._real is not None else ""

    def get_statusmsg(self):
        return self._real.get_statusmsg() if self._real is not None else self._status

    def get_attributes(self):
        if self._real is not None:
            return self._real.get_attributes()
        return _types(self._described or {}, "fields")

    def get_parameters(self):
        if self._real is not None:
            return self._real.get_parameters()
        return _types(self._described or {}, "parameters")

    def cursor(self, *args, **options):
        hook.mark_incomplete("asyncpg PreparedStatement.cursor is not recorded")
        if self._real is None:
            raise adapter.error_from({"name": "InterfaceError", "message": "no server in replay"})
        return self._real.cursor(*args, **options)

    async def explain(self, *args, **options):
        hook.mark_incomplete("asyncpg PreparedStatement.explain is not recorded")
        if self._real is None:
            raise adapter.error_from({"name": "InterfaceError", "message": "no server in replay"})
        return await self._real.explain(*args, **options)

    async def fetch(self, *args, timeout=None):
        return await self._run("fetch", args, adapter._ROWS, timeout)

    async def fetchrow(self, *args, timeout=None):
        return await self._run("fetchrow", args, adapter._ROW, timeout)

    async def fetchval(self, *args, column=0, timeout=None):
        def pick(row):
            return None if row is None else row[column]

        shape = (adapter._ROW[0], pick, lambda recorded: pick(adapter._ROW[2](recorded)))
        return await self._run("fetchrow", args, shape, timeout)

    async def fetchmany(self, args, *, timeout=None):
        return await self._run("fetchmany", (args,), adapter._ROWS, timeout, many=True)

    async def executemany(self, args, *, timeout=None):
        return await self._run("executemany", (args,), adapter._NONE, timeout, many=True)

    async def _run(self, name: str, args, shape, timeout, many=False):
        if self._real is None and _mode.quiet():
            return self._driver_run(shape)
        if hook.passthrough():
            method = getattr(self._real, name)
            return await method(*args, timeout=timeout)
        if self._banked:
            self._banked = False
        else:
            self._described = await self._describe()
        return await adapter._call(
            self._connection,
            self._query,
            list(args[0]) if many else args,
            self._runner(name, timeout, many),
            self._keeping_status(shape),
            timeout,
            many,
            status=self.get_statusmsg,
        )

    def _runner(self, name: str, timeout, many: bool):
        method = getattr(self._real, name) if self._real is not None else None

        def run(values):
            seen = adapter._STATEMENT.get()
            if seen is not None:
                seen.append(self._real._state)
            return method(values, timeout=timeout) if many else method(*values, timeout=timeout)

        return run

    def _keeping_status(self, shape):
        rows_of, value_of, from_recorded = shape

        def replayed(recorded):
            self._status = recorded.get("status") if isinstance(recorded, dict) else None
            return from_recorded(recorded)

        return rows_of, value_of, replayed

    async def _describe(self) -> dict:
        async def live():
            described = _described(self._real)
            return described, described

        return await hook.effect(
            _describe_call(self._query), live, lambda r: r, adapter.error_json, adapter.error_from
        )

    def _driver_run(self, shape):
        described, rows, status = _driver_answer(self._query)
        self._described, self._status = described, status
        _rows_of, value_of, _from_recorded = shape
        if shape is adapter._ROWS:
            return rows
        if shape is adapter._NONE:
            return None
        return value_of(rows[0] if rows else None)


def hooked(real_prepare):
    """`Connection.prepare`, which returns a `Prepared`."""

    async def prepare(self, query, *, name=None, timeout=None, record_class=None):
        if _strict():
            if _mode.quiet():
                return Prepared(self, query, None, _driver_answer(query)[0])
            return Prepared(self, query, None, await _replayed_description(query))
        try:
            real = await real_prepare(
                self, query, name=name, timeout=timeout, record_class=record_class
            )
        except Exception as error:
            if not hook.passthrough():
                await _refused(query, error)
            raise
        return Prepared(self, query, real)

    return prepare


async def _replayed_description(query: str) -> dict:
    async def live():
        raise RuntimeError("strict replay has no server")

    return await hook.effect(
        _describe_call(query), live, lambda r: r, adapter.error_json, adapter.error_from
    )


async def _refused(query: str, error: BaseException) -> None:
    """Records the description of a statement that the server refused as
    its error. The effect raises it, and the caller raises it again."""

    async def live():
        raise error

    try:
        await hook.effect(
            _describe_call(query), live, lambda r: r, adapter.error_json, adapter.error_from
        )
    except BaseException as raised:  # the caller raises the original
        if raised is not error:
            raise
