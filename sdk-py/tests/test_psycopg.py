"""psycopg 3 and SQLAlchemy 2 over a real Postgres: records real requests
to the fixture app and replays each capture with the real CLI. A failure
still fails, a success gives the same response with the same Python types,
and the fix gives `fixed`. Seeded replay runs each statement against the
seeded Postgres of the CLI."""

import json
from decimal import Decimal

import pytest

FAILURES = ("GET /price/{item_id}", "GET /saa/price/{item_id}")
EMAIL, NAME = "alice@corp.example", "Zelda Quartz"
TOTAL = str(Decimal("1.50") * 100 // 10)
PRICE = (200, json.dumps({"item": 1, "total": TOTAL}, separators=(",", ":")))


def checked(project, *args: str) -> list[dict]:
    """The verdicts of `check`, which exits 1 when one blocks."""
    rows = json.loads(project.cli("check", *args, "--json", ok=False).stdout)
    assert all("verdict" in row for row in rows), rows
    return rows


def ids_of(rows: list[dict], routes) -> list[str]:
    return [row["id"] for row in rows if row["route"] in routes]


def record_failures(project) -> list[str]:
    app = project.start()
    assert app.request("/price/1?discount=10") == PRICE
    assert app.request("/price/1?discount=0")[0] == 500
    assert app.request("/saa/price/2?discount=0")[0] == 500
    app.stop()
    rows = project.captures(2, "failure")
    ids = ids_of(rows, FAILURES)
    assert len(ids) == 2, rows
    return ids


def test_a_failure_still_fails_and_the_fix_is_fixed(pg_project):
    ids = record_failures(pg_project)
    errors = [row["error"] for row in pg_project.json("bugs", "--captures") if row["id"] in ids]
    assert all(error.startswith("DivisionByZero") for error in errors), errors
    verdicts = checked(pg_project, *ids)
    assert [each["verdict"] for each in verdicts] == ["still_fails"] * 2, verdicts
    pg_project.fix()
    verdicts = checked(pg_project, *ids)
    assert [each["verdict"] for each in verdicts] == ["fixed"] * 2, verdicts


SUCCESSES = {
    "GET /items/{item_id}": ("/items/1", None),
    "POST /orders": ("/orders", {"item": 1, "qty": 2}),
    "POST /customers": ("/customers", {"email": EMAIL, "name": NAME}),
    "GET /customers": ("/customers", None),
    "POST /bulk": ("/bulk", {}),
    "GET /sa/items/{item_id}": ("/sa/items/1", None),
    "POST /sa/customers": ("/sa/customers", {"email": "bo@corp.example", "name": "Bo Lindqvist"}),
    "GET /saa/items": ("/saa/items", None),
}


def record_successes(project) -> list[str]:
    app = project.start()
    bodies = {route: app.request(*request) for route, request in SUCCESSES.items()}
    app.stop()
    assert all(status in (200, 201) for status, _ in bodies.values()), bodies
    item = json.loads(bodies["GET /items/{item_id}"][1])
    assert item["status"] == "SELECT 1"
    kinds = {key: kind for key, (kind, _) in item["row"].items()}
    assert kinds == {
        "id": "int",
        "name": "str",
        "price": "Decimal",
        "stock": "int",
        "tags": "list",
        "meta": "dict",
        "created": "datetime",
        "uid": "UUID",
        "data": "bytes",
        "ok": "bool",
        "ratio": "float",
    }
    assert json.loads(bodies["POST /bulk"][1]) == {"inserted": 3, "returned": [2, 3]}
    rows = project.captures(len(SUCCESSES) + 1)
    ids = ids_of(rows, SUCCESSES)
    assert len(ids) == len(SUCCESSES), rows
    return ids


def test_successes_replay_the_same_with_the_types_of_the_library(pg_project):
    ids = record_successes(pg_project)
    verdicts = checked(pg_project, *ids)
    assert [each["verdict"] for each in verdicts] == ["same"] * len(ids), verdicts


def test_a_unique_violation_replays_as_psycopg_s_error(pg_project):
    app = pg_project.start()
    body = {"email": EMAIL, "name": NAME}
    assert app.request("/customers", body)[0] == 200
    status, conflict = app.request("/customers", body)
    assert (status, json.loads(conflict)) == (
        409,
        {"detail": {"type": "UniqueViolation", "sqlstate": "23505"}},
    )
    assert app.request("/sa/customers", body) == (409, '{"detail":"UniqueViolation"}')
    app.stop()
    rows = pg_project.json("bugs", "--captures")
    ids = [row["id"] for row in rows if row["status"] == 409]
    assert len(ids) == 2, rows
    verdicts = checked(pg_project, *ids)
    assert [each["verdict"] for each in verdicts] == ["same", "same"], verdicts


def test_sqlalchemy_pool_and_compile_work_is_not_the_app_s(pg_project):
    """The first request of each engine connects, runs the dialect's
    first-connect queries, and compiles its statement. That work is driver
    work, so its capture holds only the app's statement and the pool's
    reset, and the capture of each later request has the same effects
    (one success is stored for each signature, decision 79)."""
    app = pg_project.start()
    for _ in range(4):
        assert app.request("/sa/items/2")[0] == 200
        assert app.request("/saa/items")[0] == 200
    app.stop()
    routes = ("GET /sa/items/{item_id}", "GET /saa/items")
    rows = pg_project.captures(3)
    assert sorted(row["route"] for row in rows) == ["GET /health", *routes], rows
    ids = ids_of(rows, routes)
    for capture in ids:
        pg_project.cli("keep", capture)
        kept = json.loads((pg_project.dir / "reproit" / "kept" / f"{capture}.json").read_text())
        effects = kept["target"]["effects"]
        sqls = [effect["call"]["sql"] for effect in effects if effect["kind"] == "database"]
        assert [sql.split()[0] for sql in sqls] == ["SELECT", "ROLLBACK"], sqls
        assert sqls[0].startswith("SELECT items.id"), sqls
    verdicts = checked(pg_project, *ids)
    assert {each["verdict"] for each in verdicts} == {"same"}, verdicts


def test_a_person_in_a_row_is_masked_in_the_capture(pg_project):
    app = pg_project.start()
    assert app.request("/customers", {"email": EMAIL, "name": NAME})[0] == 200
    status, listed = app.request("/customers")
    assert (status, json.loads(listed)) == (200, [{"email": EMAIL, "name": NAME}])
    app.stop()
    row = next(row for row in pg_project.captures(2) if row["route"] == "GET /customers")
    kept = pg_project.cli("keep", row["id"])
    text = (pg_project.dir / "reproit" / "kept" / f"{row['id']}.json").read_text()
    for raw in (EMAIL, NAME, "Zelda"):
        assert raw not in text, f"{raw} is in the kept check"
        assert raw not in kept.stdout + kept.stderr
    assert '"origins"' in text and "pg_catalog" not in text
    verdicts = checked(pg_project, row["id"])
    assert verdicts[0]["verdict"] == "same", verdicts


@pytest.mark.parametrize("fault", ["begin", "effect", "end", "sink"])
def test_a_fault_of_the_engine_never_changes_a_database_result(pg_project, fault):
    app = pg_project.start({"REPROIT_FAULT": fault})
    assert app.request("/price/1?discount=10") == PRICE
    assert app.request("/price/1?discount=0")[0] == 500
    assert app.request("/saa/items")[0] == 200
    assert app.request("/orders", {"item": 2, "qty": 1}) == (201, '{"order":1,"left":2}')
    assert app.process.poll() is None, app.stderr()


def test_seeded_replay_runs_each_statement_against_the_seeded_server(pg_project):
    ids = record_failures(pg_project)
    app = pg_project.start()
    assert app.request("/orders", {"item": 1, "qty": 2})[0] == 201
    assert app.request("/sa/items/1")[0] == 200
    app.stop()
    rows = pg_project.json("bugs", "--captures")
    successes = ids_of(rows, ("POST /orders", "GET /sa/items/{item_id}"))
    verdicts = checked(pg_project, "--seeded", *ids, *successes)
    found = [(each["verdict"], each["seeded"]) for each in verdicts]
    assert found == [("still_fails", True)] * 2 + [("same", True)] * 2, verdicts
    pg_project.fix()
    verdicts = checked(pg_project, "--seeded", *ids)
    assert [(each["verdict"], each["seeded"]) for each in verdicts] == [("fixed", True)] * 2
