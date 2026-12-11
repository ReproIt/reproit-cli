"""Seeded replay of asyncpg captures with the real CLI, which starts its own
Postgres in Docker: the shapes of the Node.js seeded tests for `pg`. The app
reaches the seeded server only through the bridge of the replay channel."""

import asyncio
import json

from asyncpg_fixtures import database, kept, pg_project, postgres, run_sql
from test_asyncpg import ITEM

# The fixtures come from asyncpg_fixtures.
__all__ = ["database", "pg_project", "postgres"]

TOKEN = "6f1c2a9e-4b7d-4c3e-9a2f-0d8e7b6a5c41"


def _check(project, *args: str) -> dict:
    """The one verdict of `check` with `args`, whatever its exit code."""
    done = project.cli("check", "--json", *args, ok=False)
    verdicts = json.loads(done.stdout or "[]")
    assert len(verdicts) == 1 and "verdict" in verdicts[0], done.stdout + done.stderr
    return verdicts[0]


def _failure(project, route: str) -> str:
    rows = project.captures(1, "failure")
    return next(row["id"] for row in rows if row["route"] == route)


def test_a_seeded_success_gives_the_same_typed_rows(pg_project):
    project, url = pg_project
    app = project.start({"DATABASE_URL": url})
    asyncio.run(run_sql(url, ITEM))
    asyncio.run(run_sql(url, "INSERT INTO audit.notes VALUES ('pen', 'a note')"))
    assert app.request("/items/pen")[0] == 200
    app.stop()
    row = project.capture_of("GET /items/{sku}")
    verdict = _check(project, "--seeded", row["id"])
    assert (verdict["verdict"], verdict["seeded"]) == ("same", True), verdict.get("detail")


# Adoption trial 13 in the shape of the Node.js test: a request before the
# failing order reads `WHERE id = $1` with null, which matches no row. The
# order INSERT has no currency, which is NOT NULL. The fix adds it, so the
# INSERT changes and replay moves to seeded mode by itself.
def test_a_prefix_read_by_a_null_key_does_not_stop_the_seeded_proof(pg_project):
    project, url = pg_project
    app = project.start({"DATABASE_URL": url})
    # The member comes from outside the app, as in production.
    asyncio.run(run_sql(url, "INSERT INTO members VALUES (1, 'Ann')"))
    assert app.request("/members/does-not-matter")[0] == 404
    order = {"member_id": 1, "cents": 1200, "currency": "SEK"}
    assert app.request("/orders", order)[0] == 500
    app.stop()
    failure = _failure(project, "POST /orders")
    before = _check(project, "--seeded", failure)
    assert (before["verdict"], before["seeded"]) == ("still_fails", True), before.get("detail")
    (project.dir / "fixed").write_text("", encoding="utf-8")
    after = _check(project, failure)
    assert (after["verdict"], after["seeded"]) == ("fixed", True), after.get("detail")


# Decision 325: a reset reads its row by a `uuid` token with a `$1::uuid`
# cast. `token` is a secret name and `birth_date` a person field, so the
# capture holds masks for both. Seeded replay binds the stand-in of the
# masked token, and the cast takes it.
def test_a_masked_uuid_key_passes_a_parameter_cast_in_seeded_replay(pg_project):
    project, url = pg_project
    app = project.start({"DATABASE_URL": url})
    sql = "INSERT INTO resets VALUES ($1, 'ann@example.com', '1990-05-01')"
    asyncio.run(run_sql(url, sql, TOKEN))
    assert app.request("/reset", {"token": TOKEN})[0] == 500
    app.stop()
    failure = _failure(project, "POST /reset")
    _, text = kept(project, failure)
    for raw in (TOKEN, "1990-05-01", "ann@example.com"):
        assert raw not in text, f"{raw} is in the kept check"
    before = _check(project, "--seeded", failure)
    assert (before["verdict"], before["seeded"]) == ("still_fails", True), before.get("detail")
    (project.dir / "fixed").write_text("", encoding="utf-8")
    after = _check(project, "--seeded", failure)
    assert (after["verdict"], after["seeded"]) == ("fixed", True), after.get("detail")
