"""The psycopg adapter without the CLI: each live result goes through the
record format and back through the server in the app, and psycopg gives the
same rows with the same types. Also the driver's own statements, errors,
the transaction status, and executemany over a pipeline."""

import asyncio
import json
import math
import shutil
import tempfile
from decimal import Decimal

import psycopg
import pytest
from psycopg.rows import dict_row
from psycopg.types import TypeInfo
from reproit.drivers import psycopg as adapter
from reproit.drivers import psycopg_cells as cells
from reproit.drivers import psycopg_wire as wire

TYPES = """CREATE TABLE kinds (
    id int8 PRIMARY KEY, small int2, name text, price numeric(10, 2), ratio float8,
    nan float4, ok boolean, tags text[], counts int4[], low int4[], meta jsonb, doc json,
    data bytea, created timestamptz, day date, at time, span interval, uid uuid, addr inet)"""
ROW = """INSERT INTO kinds VALUES (
    9007199254740993, 7, 'pen "fine"', 12.50, 0.1, 'NaN', true, '{a,"b c",NULL}', '{1,2}',
    '[0:1]={7,8}',
    '{"z": 1, "a": [true, null]}', '{"z": 1, "a": 2}', '\\x00ff', '2026-03-04 05:06:07.123456+02',
    '2026-03-04', '05:06:07', '1 day 02:03:04.5', '3b241101-e2bb-4255-8caf-4136c566a962',
    '10.0.0.1/32')"""
NULLS = "INSERT INTO kinds (id) VALUES (2)"


@pytest.fixture(scope="module", autouse=True)
def installed():
    """The adapter on this process's psycopg. The SDK mode is off here, so
    every hook calls psycopg as it is."""
    adapter.install(psycopg)


@pytest.fixture(scope="module")
def fake():
    """The server of this process. A Unix socket path has about 100 bytes at
    most, so its folder is a short one."""
    folder = tempfile.mkdtemp(prefix="pg")
    server = wire.server(folder)
    info = {**server.conninfo, "user": "reproit", "dbname": "reproit", "sslmode": "disable"}
    yield psycopg.conninfo.make_conninfo("", **info)
    shutil.rmtree(folder, ignore_errors=True)


def recorded_from(conn, cur) -> dict:
    results = adapter._results(cur)
    recorded = adapter.recorded_of(conn, results, adapter.catalog_sync(conn, results))
    # The capture stores canonical JSON.
    return json.loads(json.dumps(recorded, sort_keys=True))


def replayed(fake, recorded, sql, params=None, row_factory=None):
    with psycopg.connect(fake, autocommit=True) as conn:
        cur = conn.cursor(row_factory=row_factory) if row_factory else conn.cursor()
        answer = adapter.answer_of(cur, recorded, sql)
        adapter.serve_sync(conn, [answer], lambda: cur.execute(sql, params))
        return cur.fetchall(), cur.description, cur.rowcount, cur.statusmessage


def _comparable(rows: list[dict]) -> list[dict]:
    """The rows with NaN as text, because NaN is not equal to itself."""

    def text(value):
        return "NaN" if isinstance(value, float) and math.isnan(value) else value

    return [{name: text(value) for name, value in row.items()} for row in rows]


def test_each_type_comes_back_with_its_value_and_its_python_type(database_url, fake):
    with psycopg.connect(database_url, autocommit=True) as conn:
        conn.execute("SET TIME ZONE 'Europe/Paris'")
        conn.execute(TYPES)
        conn.execute(ROW)
        conn.execute(NULLS)
        sql = "SELECT *, id AS id FROM kinds ORDER BY id DESC"
        cur = conn.cursor(row_factory=dict_row)
        live = cur.execute(sql).fetchall()
        recorded = recorded_from(conn, cur)
    origins = recorded["origins"]
    assert origins[0] == {"name": "id", "table": "kinds", "column": "id"}
    first = recorded["rows"][0]
    assert first["$dup"] == {"19": {"id": 9007199254740993}}
    # Arrays and JSON are JSON, as the Rust and Node.js adapters store them.
    assert first["tags"] == ["a", "b c", None]
    assert first["low"] == {"lower_bounds": [0], "items": [7, 8]}
    assert first["meta"] == {"z": 1, "a": [True, None]}
    assert recorded["timezone"] == "Europe/Paris"
    assert recorded["server_version_num"] >= 170000
    rows, description, count, status = replayed(fake, recorded, sql, row_factory=dict_row)
    assert _comparable(rows) == _comparable(live)
    for got, want in zip(rows[0].values(), live[0].values(), strict=True):
        assert type(got) is type(want)
    assert str(rows[0]["created"].tzinfo) == "Europe/Paris"
    assert [column.name for column in description][:3] == ["id", "small", "name"]
    assert (count, status) == (2, "SELECT 2")


def test_a_masked_value_in_a_typed_column_comes_back_as_text(fake):
    recorded = {
        "command": "SELECT",
        "rowCount": 2,
        "fields": [{"name": "n", "dataTypeID": 20}, {"name": "price", "dataTypeID": 1700}],
        "rows": [{"n": "redacted-" + "0" * 32, "price": "1.50"}, {"n": None, "price": "2"}],
    }
    rows, *_ = replayed(fake, recorded, "SELECT n, price FROM t")
    assert rows == [("redacted-" + "0" * 32, Decimal("1.50")), (None, Decimal("2"))]


def test_an_error_is_psycopg_s_own_and_sets_the_transaction_status(fake):
    error = {"name": "UniqueViolation", "message": "duplicate key", "code": "23505"}
    sql = "INSERT INTO t VALUES ($1)"
    with psycopg.connect(fake) as conn:
        cur = conn.cursor()
        answer = adapter.error_answer(error, sql)
        with pytest.raises(psycopg.errors.UniqueViolation) as raised:
            adapter.serve_sync(
                conn, [answer], lambda: cur.execute("INSERT INTO t VALUES (%s)", (1,))
            )
        assert raised.value.sqlstate == "23505"
        assert raised.value.diag.message_primary == "duplicate key"
        assert conn.info.transaction_status == psycopg.pq.TransactionStatus.INERROR
        conn.rollback()
        assert conn.info.transaction_status == psycopg.pq.TransactionStatus.IDLE


def test_an_error_with_no_sqlstate_is_raised_without_the_wire(fake):
    lost = {"name": "OperationalError", "message": "server closed the connection", "code": None}
    with psycopg.connect(fake) as conn, pytest.raises(psycopg.OperationalError):
        adapter.serve_sync(conn, [adapter.error_answer(lost, "SELECT 1")], conn.cursor)


def test_executemany_takes_one_answer_for_each_statement_over_a_pipeline(fake):
    def insert(count):
        return {"command": "INSERT", "rowCount": count, "rows": [], "fields": None}

    sql = "INSERT INTO t VALUES ($1)"
    with psycopg.connect(fake) as conn:
        cur = conn.cursor()
        answers = [adapter.answer_of(cur, insert(n), sql) for n in (1, 2, 3)]
        params = [(1,), (2,), (3,)]
        adapter.serve_sync(
            conn, answers, lambda: cur.executemany("INSERT INTO t VALUES (%s)", params)
        )
        assert cur.rowcount == 6
        assert conn.info.transaction_status == psycopg.pq.TransactionStatus.INTRANS
        conn.commit()
        assert conn.info.transaction_status == psycopg.pq.TransactionStatus.IDLE


def test_the_server_answers_the_driver_s_own_statements(fake):
    with psycopg.connect(fake) as conn:
        assert conn.execute("select pg_catalog.version()").fetchone()[0].startswith("PostgreSQL 17")
        assert conn.execute("show transaction isolation level").fetchone() == ("read committed",)
        assert conn.execute("select current_schema()").fetchone() == ("public",)
        assert TypeInfo.fetch(conn, "hstore") is None
        with conn.transaction():
            assert conn.execute(";").statusmessage is None
        with pytest.raises(psycopg.errors.InternalError_, match="no recorded result"):
            conn.execute("SELECT secret FROM vault")


def test_an_async_connection_gets_its_answer(fake):
    recorded = {"command": "SELECT", "rowCount": 1, "rows": [{"n": 5}]}
    recorded["fields"] = [{"name": "n", "dataTypeID": 23}]

    async def run():
        async with await psycopg.AsyncConnection.connect(fake) as conn:
            cur = conn.cursor()
            answer = adapter.answer_of(cur, recorded, "SELECT $1::int AS n")
            await adapter.serve_async(
                conn, [answer], lambda: cur.execute("SELECT %s::int AS n", (5,))
            )
            return await cur.fetchall()

    # The async mode of psycopg needs a selector loop, which is not the default on Windows.
    loop = asyncio.SelectorEventLoop()
    try:
        assert loop.run_until_complete(run()) == [(5,)]
    finally:
        loop.close()


def test_numbered_writes_placeholders_as_psycopg_sends_them():
    assert adapter.numbered("a = %s AND b = %s", (1, "x")) == ("a = $1 AND b = $2", [1, "x"])
    named = adapter.numbered("a = %(x)s OR b = %(x)s OR c = %(y)b", {"x": 1, "y": None})
    assert named == ("a = $1 OR b = $1 OR c = $2", [1, None])
    assert adapter.numbered("LIKE 'a%%' AND d = %s", [2]) == ("LIKE 'a%' AND d = $1", [2])
    with pytest.raises(ValueError):
        adapter.numbered("a = %d", [1])


def test_an_array_text_reads_and_writes_back_with_its_bounds_and_quotes():
    texts = {
        r'{a,"b,\"c\\",NULL,"NULL"}': ["a", 'b,"c\\', None, "NULL"],
        "{{1,2},{3,4}}": [["1", "2"], ["3", "4"]],
        "[0:1]={7,8}": {"lower_bounds": [0], "items": ["7", "8"]},
        "{}": [],
    }

    def read(text):
        bounds, items = cells.parse_array(text, ",")
        return items if bounds is None else {"lower_bounds": bounds, "items": items}

    for text, items in texts.items():
        assert read(text) == items
        assert read(cells.array_text(items, (cells.TEXT, ","))) == items
    assert cells.parse_array("(1,1),(0,0);(2,2),(1,1)", ";") is None
    assert cells.parse_array('{"open', ",") is None
    assert cells.parse_array("{" * 7 + "}" * 7, ",") is None
