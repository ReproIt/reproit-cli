"""The PyMongo adapter against a real MongoDB (servers.py): record the
fixture app with a planted bug, then drive the real CLI as the README does.
`check` gives still_fails for the failures and same for the rest, so each
reply comes back with its BSON types. A fix gives fixed, keep keeps it, and
check of the kept check passes. A changed query by another field than `_id`
is `incomplete (seeded)`, and seeded replay proves a fix that changes an
update (decision 228), as in the Node.js tests. Masking and fail open are
the engine's, with the reply shapes of this adapter."""

from __future__ import annotations

import json
import uuid

import pytest

EMAIL = "carol.moss@corpmail.io"
PASSWORD = "hunter2-secret"
SHOP_FIX = ('    return coupon["percent"]  # BUG', '    return coupon["percent"] if coupon else 0')
REFILTERED = (
    'db.orders.find({"customer": customer})',
    'db.orders.find({"customer": customer, "quantity": {"$gt": 0}})',
)
REQUESTS = [
    ("/total/ann", None, 500),
    ("/total/bob", None, 200),
    ("/kinds", None, 200),
    ("/orders", {"customer": "zed"}, 200),
    ("/writes", {}, 200),
    ("/duplicate", None, 409),
    ("/bad-stage", None, 400),
    (f"/user?email={EMAIL}", None, 200),
    ("/async/total/ann", None, 500),
    ("/async/kinds", None, 200),
    ("/async/orders", {"customer": "kim"}, 200),
    ("/async/duplicate", None, 409),
    ("/async/transfer", {}, 200),
]
KINDS = {
    "_id": "ObjectId",
    "when": "datetime",
    "early": "datetime",
    "amount": "Decimal128",
    "big": "Int64",
    "bytes": "bytes",
    "ts": "Timestamp",
    "pattern": "Regex",
    "int": "int",
    "whole": "float",
    "half": "float",
    "nothing": "NoneType",
    "list": "list",
    "zebra": "int",
    "apple": "int",
}
OPS = ("find", "getMore", "insert", "update", "delete", "aggregate", "findAndModify")


def _database(name: str) -> str:
    return f"pt{uuid.uuid4().hex[:10]}_{name}"


def _mongodb_ops(text: str) -> set[str]:
    """The `op` of each MongoDB call in a kept check."""
    found: set[str] = set()

    def walk(value):
        if isinstance(value, dict):
            if value.get("system") == "mongodb" and isinstance(value.get("sql"), str):
                found.add(json.loads(value["sql"])["op"])
            for item in value.values():
                walk(item)
        elif isinstance(value, list):
            for item in value:
                walk(item)

    walk(json.loads(text))
    return found


def _record_shop(project, mongo_url) -> list[dict]:
    app = project.start({"MONGO_URL": mongo_url})
    for path, body, status in REQUESTS:
        got = app.request(path, body)
        assert got[0] == status, (path, got, app.stderr())
    _, kinds = app.request("/kinds")
    assert json.loads(kinds)["types"] == KINDS
    app.stop()
    return project.captures(len(REQUESTS) + 1)


def _check(project, *ids: str) -> list[dict]:
    """The verdicts of `check`, which exits 1 when one is not a pass."""
    return json.loads(project.cli("check", *ids, "--json", ok=False).stdout)


def _kept(project, capture_id: str) -> str:
    project.cli("keep", capture_id)
    return (project.dir / "reproit" / "kept" / f"{capture_id}.json").read_text(encoding="utf-8")


def test_a_mongodb_failure_replays_with_its_types_and_the_fix_is_fixed(make_project, mongo_url):
    database = _database("shop")
    project = make_project("shop_mongo", {"__DB__": database})
    rows = _record_shop(project, mongo_url)
    verdicts = _check(project, *(row["id"] for row in rows))
    for row, verdict in zip(rows, verdicts, strict=True):
        want = "still_fails" if row["label"] == "failure" else "same"
        assert verdict["verdict"] == want, (row["route"], verdict)
    failures = {row["route"]: row["id"] for row in rows if row["label"] == "failure"}
    assert set(failures) == {"GET /total/{customer}", "GET /async/total/{customer}"}, rows
    kept = [_kept(project, failures["GET /total/{customer}"])]
    for route in ("POST /writes", "GET /user"):
        kept.append(_kept(project, next(row["id"] for row in rows if row["route"] == route)))
    assert set(OPS) <= _mongodb_ops(kept[0]) | _mongodb_ops(kept[1])
    for text in kept:
        assert EMAIL not in text and PASSWORD not in text

    # A fix that changes the query by another field than _id: the seeded
    # MongoDB can hold orders that the capture never read.
    failure = failures["GET /total/{customer}"]
    project.fix(*REFILTERED)
    [changed] = _check(project, failure)
    assert changed["verdict"] == "incomplete" and changed["seeded"] is True, changed
    assert f"{database}.orders that the capture never read" in changed["detail"], changed
    project.fix(*REFILTERED[::-1])

    project.fix(*SHOP_FIX)
    for each in failures.values():
        report = project.json(each)
        assert report["verdict"] == "fixed", report
    project.cli("keep", failure)
    final = project.cli("check")
    assert "fixed" in final.stdout


def _insert_items(mongo_url: str, database: str) -> list[str]:
    from bson import ObjectId
    from pymongo import MongoClient

    ids = ["65a1b2c3d4e5f6a7b8c9d0e2", "65a1b2c3d4e5f6a7b8c9d0e3", "65a1b2c3d4e5f6a7b8c9d0e4"]
    rows = [("MUG-1", 5), ("CUP-2", 3), ("PEN-3", 9)]
    with MongoClient(mongo_url, serverSelectionTimeoutMS=30_000) as client:
        documents = [
            {"_id": ObjectId(at), "sku": sku, "stock": stock}
            for at, (sku, stock) in zip(ids, rows, strict=True)
        ]
        client[database].items.insert_many(documents)
    return ids


def test_seeded_replay_proves_a_fix_that_changes_an_update(make_project, mongo_url):
    database = _database("inventory")
    ids = _insert_items(mongo_url, database)
    project = make_project("inventory_mongo", {"__DB__": database})
    app = project.start({"MONGO_URL": mongo_url})
    assert app.request("/items")[0] == 200
    assert app.request(f"/reserve/{ids[0]}", {"quantity": 2})[0] == 500
    assert app.request(f"/async/reserve/{ids[1]}", {"quantity": 1})[0] == 500
    app.stop()
    rows = project.captures(4)
    failures = [row["id"] for row in rows if row["label"] == "failure"]
    assert len(failures) == 2, rows
    for failure in failures:
        before = project.cli("check", "--seeded", failure, ok=False)
        assert "still_fails (seeded)" in before.stdout, before.stdout + before.stderr
    project.fix(*('{"stock": body.quantity}})  # BUG', '{"stock": -body.quantity}})'))
    project.fix(*('{"stock": body.quantity}})  # ASYNC BUG', '{"stock": -body.quantity}})'))
    for failure in failures:
        [fixed] = _check(project, failure)
        assert fixed["verdict"] == "fixed" and fixed["seeded"] is True, fixed
        kept = project.cli("keep", failure)
        assert "fixed (seeded)" in kept.stdout, kept.stdout + kept.stderr
    checked = project.cli("check")
    assert "fixed (seeded)" in checked.stdout


@pytest.mark.parametrize("fault", ["begin", "effect", "end", "sink"])
def test_a_fault_of_the_engine_never_changes_a_mongodb_result(make_project, mongo_url, fault):
    project = make_project("shop_mongo", {"__DB__": _database("faults")})
    app = project.start({"MONGO_URL": mongo_url, "REPROIT_FAULT": fault})
    for path, body, status in REQUESTS:
        got = app.request(path, body)
        assert got[0] == status, (path, got, app.stderr())
    for path in ("/kinds", "/async/kinds"):
        assert json.loads(app.request(path)[1])["types"] == KINDS
    added = json.loads(app.request("/async/orders", {"customer": "lee"})[1])
    assert (added["type"], added["counted"]) == ("ObjectId", 1)
    assert app.process.poll() is None, app.stderr()
