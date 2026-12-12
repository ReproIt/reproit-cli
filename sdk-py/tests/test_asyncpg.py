"""The asyncpg adapter against a real Postgres 17: strict replay keeps the
library's types, errors, and statuses, the default masks apply to SQL
parameters and rows, and a fault never changes the app's result."""

import asyncio
import json

import pytest
from asyncpg_fixtures import database, database_effects, kept, pg_project, postgres, run_sql

# The fixtures come from asyncpg_fixtures.
__all__ = ["database", "pg_project", "postgres"]

ITEM = """INSERT INTO items VALUES ('pen', 'Pen', 12.50, 0, '6f1c2a9e-4b7d-4c3e-9a2f-0d8e7b6a5c41',
  '2026-03-01 10:30:00.123456+00', '2026-02-28', '09:15:00', '3 days 04:00:00', '{1,2,3}',
  '{"color": "red", "sizes": [1, 2]}', '\\x00ff10', 0.25, false)"""
EMAIL = "alice@corp.example"
NAME = "Zelda Quartz"


def _seed(url: str) -> None:
    async def seed():
        await run_sql(url, ITEM)
        await run_sql(url, "INSERT INTO audit.notes VALUES ('pen', 'b note'), ('pen', 'a note')")

    asyncio.run(seed())


def _started(project, url: str):
    app = project.start({"DATABASE_URL": url})
    _seed(url)
    return app


def test_a_failure_replays_as_still_fails_and_the_fix_as_fixed(pg_project):
    project, url = pg_project
    app = _started(project, url)
    assert app.request("/price/pen")[0] == 500
    app.stop()
    failure = next(r for r in project.captures(1, "failure") if r["route"] == "GET /price/{sku}")
    assert failure["error"].startswith("DivisionByZero"), failure
    assert project.json(failure["id"])["verdict"] == "still_fails"
    (project.dir / "fixed").write_text("", encoding="utf-8")
    assert project.json(failure["id"])["verdict"] == "fixed"


def test_replayed_results_keep_the_types_of_asyncpg(pg_project):
    project, url = pg_project
    app = _started(project, url)
    status, body = app.request("/items/pen")
    assert status == 200, body
    shown = json.loads(body)
    assert shown["types"] == {
        "sku": "str", "name": "str", "price": "Decimal", "discount": "int", "id": "UUID",
        "added": "datetime", "made": "date", "opens": "time", "shelf_life": "timedelta",
        "tags": "list", "meta": "dict", "photo": "bytes", "ratio": "float", "active": "bool",
    }  # fmt: skip
    assert shown["record"] == "Record"
    assert shown["status"] == "UPDATE 1"
    assert shown["notes"] == [["Pen", "pen", "a note"], ["Pen", "pen", "b note"]]
    app.stop()
    row = project.capture_of("GET /items/{sku}")
    # The same body with the same reprs: each value has its type and its value.
    assert project.json("check", row["id"])[0]["verdict"] == "same"


def test_an_error_of_the_server_replays_as_its_own_class(pg_project):
    project, url = pg_project
    app = _started(project, url)
    body = {"email": EMAIL, "full_name": NAME}
    assert app.request("/customers", body)[0] == 200
    status, answer = app.request("/customers", body)
    refused = {"error": "UniqueViolationError", "sqlstate": "23505"}
    assert (status, json.loads(answer)) == (409, refused)
    app.stop()
    rows = [r for r in project.captures(2) if r["route"] == "POST /customers"]
    assert len(rows) == 2, rows
    verdicts = project.json("check", *(r["id"] for r in rows))
    assert [v["verdict"] for v in verdicts] == ["same", "same"], verdicts


def test_results_record_the_table_and_column_of_each_field(pg_project):
    project, url = pg_project
    app = _started(project, url)
    assert app.request("/items/pen")[0] == 200
    app.stop()
    capture, text = kept(project, project.capture_of("GET /items/{sku}")["id"])
    effects = database_effects(capture)
    results = {e["call"]["sql"].split(" FROM")[0]: e["result"]["ok"] for e in effects}
    count = results["SELECT count(*) AS n"]
    assert count["origins"] == [{"name": "n", "table": None, "column": None}]
    assert count["server_version_num"] >= 170000
    joined = results["SELECT i.name, n.sku, n.note"]
    assert joined["origins"] == [
        {"name": "name", "table": "items", "column": "name"},
        {"name": "sku", "table": "audit.notes", "column": "sku"},
        {"name": "note", "table": "audit.notes", "column": "note"},
    ]
    star = results["SELECT *"]["origins"]
    assert star[0] == {"name": "sku", "table": "items", "column": "sku"}
    # The plan lookup is driver work: it is not recorded.
    assert "EXPLAIN" not in text and "SAVEPOINT reproit" not in text


def test_personal_values_in_parameters_and_rows_are_masked(pg_project):
    project, url = pg_project
    app = _started(project, url)
    assert app.request("/customers", {"email": EMAIL, "full_name": NAME})[0] == 200
    assert app.request("/customers/1")[0] == 200
    app.stop()
    for route in ("POST /customers", "GET /customers/{customer_id}"):
        row = project.capture_of(route)
        capture, text = kept(project, row["id"])
        for raw in (EMAIL, NAME, "Zelda"):
            assert raw not in text, f"{raw} is in the kept check of {route}"
        assert database_effects(capture), route
        assert project.json("check", row["id"])[0]["verdict"] == "same"


def test_a_value_that_the_capture_cannot_hold_keeps_the_response(pg_project):
    project, url = pg_project
    app = _started(project, url)
    status, body = app.request("/point")
    assert (status, json.loads(body)) == (200, {"x": 1.0})
    app.stop()
    row = project.capture_of("GET /point")
    done = project.cli("check", "--json", row["id"], ok=False)
    verdict = json.loads(done.stdout)[0]
    assert verdict["verdict"] == "incomplete", verdict
    assert "asyncpg cannot record a value of type Point" in verdict["detail"], verdict


@pytest.mark.parametrize("fault", ["begin", "effect", "end", "sink"])
def test_a_fault_of_the_engine_never_changes_a_result(pg_project, fault):
    project, url = pg_project
    app = project.start({"DATABASE_URL": url, "REPROIT_FAULT": fault})
    _seed(url)
    assert app.request("/price/pen")[0] == 500
    status, body = app.request("/items/pen")
    assert status == 200 and json.loads(body)["types"]["price"] == "Decimal", body
    assert app.request("/customers", {"email": EMAIL, "full_name": NAME})[0] == 200
    assert app.process.poll() is None, app.stderr()


def test_sqlalchemy_statements_replay_with_their_columns_and_row_counts(pg_project):
    """SQLAlchemy reads the columns of a prepared statement before its run
    and the row count from its status. Strict replay gives both from the
    recording, so a kept success checks `same` (decision 432)."""
    project, url = pg_project
    app = _started(project, url)
    asyncio.run(
        run_sql(url, "INSERT INTO customers (email, full_name) VALUES ($1, $2)", EMAIL, NAME)
    )
    for name in ("Ann", "Bea"):
        status, body = app.request(f"/sa/customers/{EMAIL}/rename?name={name}", {})
        assert status == 200, body
        assert json.loads(body) == {"rowcount": 1, "keys": ["id", "shown"], "shown": name}
    app.stop()
    capture = project.capture_of("POST /sa/customers/{email}/rename")
    capture_json, _text = kept(project, capture["id"])
    sqls = [effect["call"]["sql"] for effect in database_effects(capture_json)]
    assert any(sql.startswith("DESCRIBE UPDATE customers") for sql in sqls), sqls
    assert any(sql.startswith("SELECT id, full_name") for sql in sqls), sqls
    rows = json.loads(project.cli("check", capture["id"], "--json", ok=False).stdout)
    assert [row["verdict"] for row in rows] == ["same"], rows


def test_a_statement_that_the_server_refuses_to_prepare_replays_its_error(pg_project):
    """A wrong column fails at `prepare`. Strict replay raises the same
    error. The fixed query reads a row that the capture never read, so
    seeded replay cannot prove it and says why."""
    project, url = pg_project
    app = _started(project, url)
    asyncio.run(
        run_sql(url, "INSERT INTO customers (email, full_name) VALUES ($1, $2)", EMAIL, NAME)
    )
    assert app.request(f"/sa/customers/{EMAIL}")[0] == 500
    app.stop()
    failure = next(
        r for r in project.captures(1, "failure") if r["route"] == "GET /sa/customers/{email}"
    )
    # SQLAlchemy wraps asyncpg's UndefinedColumnError in its own class.
    assert failure["error"].startswith("ProgrammingError in sa_customer"), failure
    assert project.json(failure["id"])["verdict"] == "still_fails"
    (project.dir / "fixed").write_text("", encoding="utf-8")
    replayed = project.json(failure["id"])
    assert replayed["verdict"] == "incomplete", replayed
    assert "rows of customers that the capture never read" in replayed["detail"], replayed
