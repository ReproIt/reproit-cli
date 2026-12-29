"""The psycopg2 tagger, against a real Postgres that keeps the text of each statement."""

from __future__ import annotations

import shutil
import subprocess
import tempfile
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import psycopg2
import psycopg2.extras
import pytest
import sqlalchemy as sa
from psycopg2 import sql

import reproit
from reproit import _op

SERVICES = Path(__file__).resolve().parents[3] / "scripts/e2e-services.sh"
OP = "0123456789abcdef"
TAG = f"/*reproit:{OP}*/ "


@pytest.fixture(scope="module")
def url() -> Iterator[str]:
    if not (shutil.which("initdb") and shutil.which("redis-server")):
        pytest.skip("postgres or redis binaries are not installed")
    svc = Path(tempfile.mkdtemp(prefix="rpsy2", dir="/tmp")) / "svc"
    try:
        out = subprocess.run(
            [SERVICES, "start", str(svc)], text=True, capture_output=True, check=True
        ).stdout
        yield dict(ln.split("=", 1) for ln in out.splitlines() if "=" in ln)["DATABASE_URL"]
    finally:
        subprocess.run([SERVICES, "stop", str(svc)], check=False)
        shutil.rmtree(svc.parent, ignore_errors=True)


@pytest.fixture
def op() -> Iterator[None]:
    token = _op.context.set(_op.Op(OP, None, "t" * 32))
    yield
    _op.context.reset(token)


# The statement that the server runs reads its own text.
OWN = "SELECT query FROM pg_stat_activity WHERE pid = pg_backend_pid()"


def test_each_form_of_a_query_is_tagged(url: str, op: None) -> None:
    conn = psycopg2.connect(url, connection_factory=reproit.Psycopg2Connection)
    try:
        for query in (OWN, OWN.encode(), sql.SQL(OWN), sql.Composed([sql.SQL(OWN)])):
            with conn.cursor() as cur:
                cur.execute(query)
                assert cur.fetchone() == (TAG + OWN,)
        with conn.cursor(cursor_factory=psycopg2.extras.RealDictCursor) as cur:
            cur.execute(OWN + " AND %s = 'a%%b'", ("a%b",))
            assert cur.fetchone()["query"].startswith(TAG)
        with conn.cursor() as cur:
            cur.execute("CREATE TEMP TABLE t (id int)")
            cur.executemany("INSERT INTO t VALUES (%s)", [(1,), (2,)])
            assert cur.query == f"{TAG}INSERT INTO t VALUES (2)".encode()
            psycopg2.extras.execute_values(cur, "INSERT INTO t VALUES %s", [(3,), (4,)])
            assert cur.query.startswith(TAG.encode())
        with conn.cursor("named") as cur:
            cur.execute("SELECT id FROM t ORDER BY id")
            assert cur.fetchall() == [(1,), (2,), (3,), (4,)]
            assert TAG.encode() in cur.query or cur.query.startswith(b"FETCH")
    finally:
        conn.close()


def test_outside_an_op_nothing_changes(url: str) -> None:
    conn = psycopg2.connect(url, connection_factory=reproit.Psycopg2Connection)
    try:
        for query in (OWN, OWN.encode(), sql.SQL(OWN)):
            with conn.cursor() as cur:
                cur.execute(query)
                assert cur.fetchone() == (OWN,)
    finally:
        conn.close()


def test_sqlalchemy_uses_it_through_connect_args(url: str, op: None) -> None:
    engine = sa.create_engine(
        sa.make_url(url.replace("postgres://", "postgresql://")).set(
            drivername="postgresql+psycopg2"
        ),
        connect_args={"connection_factory": reproit.Psycopg2Connection},
    )
    seen: list[Any] = []
    with engine.begin() as conn:
        seen.append(conn.execute(sa.text(OWN)).scalar_one())
    engine.dispose()
    assert seen == [TAG + OWN]
