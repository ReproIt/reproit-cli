"""The `reproit.django_db.postgresql` backend: wiring without a server, then a real Postgres."""

from __future__ import annotations

import contextlib
import re
import shutil
import subprocess
import tempfile
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import django
import psycopg
import pytest
from django.conf import settings
from django.core.handlers.wsgi import WSGIHandler
from django.db import ProgrammingError, connections, transaction
from django.http import HttpRequest, HttpResponse, JsonResponse
from django.urls import path

import reproit
from fake_control import FakeControl
from reproit import _op
from test_wsgi import Pieces, chunked_call, wsgi_call

OP = "0123456789abcdef"
SERVICES = Path(__file__).resolve().parents[3] / "scripts/e2e-services.sh"


def configure(url: str = "postgres://app:secret@127.0.0.1:1/shop", **options: Any) -> None:
    info = psycopg.conninfo.conninfo_to_dict(url)
    if not settings.configured:
        settings.configure(USE_TZ=True, DATABASES={})
        django.setup()
    connections.settings["default"] = {
        **connections.settings.get("default", {}),
        "ENGINE": "reproit.django_db.postgresql",
        "NAME": info["dbname"], "USER": info["user"], "PASSWORD": info["password"],
        "HOST": info["host"], "PORT": info["port"], "OPTIONS": options,
        "ATOMIC_REQUESTS": False, "AUTOCOMMIT": True, "CONN_MAX_AGE": 0,
        "CONN_HEALTH_CHECKS": False, "TIME_ZONE": None, "TEST": {},
    }  # fmt: skip
    connections.close_all()
    with contextlib.suppress(AttributeError):
        del connections["default"]  # Drop the cached wrapper, so the new settings apply.


def test_wiring_uses_the_tagging_classes() -> None:
    configure()
    db = connections["default"]
    assert db.Database.connect.__func__ is reproit.PgConnection.connect.__func__
    assert db.Database.Error is psycopg.Error
    assert issubclass(db.get_connection_params()["cursor_factory"], reproit.PgCursor)
    configure(server_side_binding=True)
    assert issubclass(
        connections["default"].get_connection_params()["cursor_factory"], reproit.PgCursor
    )


@pytest.fixture
def server() -> Iterator[tuple[str, Path]]:
    """A real Postgres that logs every statement. Yields its URL and its log file."""
    if not shutil.which("initdb"):
        pytest.skip("postgres binaries are not installed")
    # Short path: Postgres puts its Unix socket here, and macOS caps that at 103 bytes.
    svc = Path(tempfile.mkdtemp(prefix="rpdj", dir="/tmp")) / "svc"
    out = subprocess.run([SERVICES, "start", str(svc)], text=True, capture_output=True, check=True)
    url = next(x.split("=", 1)[1] for x in out.stdout.splitlines() if x.startswith("DATABASE_URL"))
    try:
        with psycopg.connect(url, autocommit=True) as pg:
            pg.execute("ALTER SYSTEM SET log_statement = 'all'")
            pg.execute("SELECT pg_reload_conf()")
            pg.execute("CREATE TABLE t (id int primary key)")
        yield url, svc / "pg.log"
    finally:
        connections.close_all()
        subprocess.run([SERVICES, "stop", str(svc)], check=False)
        shutil.rmtree(svc.parent, ignore_errors=True)


STATEMENT = re.compile(r"LOG:  (?:statement|execute [^:]*): (.*)")


def logged(log: Path) -> list[str]:
    """Simple and extended protocol statements, as the server logged them."""
    return [m[1] for line in log.read_text().splitlines() if (m := STATEMENT.search(line))]


def workload() -> None:
    db = connections["default"]
    with transaction.atomic():
        with db.cursor() as cur:
            cur.execute("INSERT INTO t VALUES (%s)", [1])
        with transaction.atomic(), db.cursor() as cur:  # A savepoint.
            cur.execute("INSERT INTO t VALUES (%s)", [2])
    with db.chunked_cursor() as cur:  # A named cursor: DECLARE, FETCH, CLOSE.
        cur.execute("SELECT id FROM t ORDER BY id")
        assert [r[0] for r in cur.fetchall()] == [1, 2]


@pytest.mark.parametrize("server_side_binding", [False, True])
def test_server_sees_tagged_statements_only_inside_an_op(
    server: tuple[str, Path], server_side_binding: bool
) -> None:
    url, log = server
    configure(url, server_side_binding=server_side_binding)
    connections["default"].ensure_connection()  # Connection setup SQL is outside the op.
    start = len(logged(log))
    with psycopg.connect(url, autocommit=True) as pg:
        pg.execute("TRUNCATE t")
    token = _op.context.set(_op.Op(OP, None, "t" * 32))
    try:
        workload()
    finally:
        _op.context.reset(token)
    inside = logged(log)[start + 1 :]
    tag = f"/*reproit:{OP}*/"
    keywords = ("BEGIN", "COMMIT", "SAVEPOINT", "RELEASE", "DECLARE", "FETCH", "CLOSE", "INSERT")
    # Postgres logs a named cursor as DECLARE ... FOR <tag> <query>, so the tag is inside.
    for word in keywords:
        assert any(tag in s and word in s for s in inside), (word, inside)
    assert all(tag in s for s in inside), inside

    mark = len(logged(log))
    with psycopg.connect(url, autocommit=True) as pg:
        pg.execute("TRUNCATE t")
    workload()
    outside = logged(log)[mark + 1 :]
    # The op has ended, so the proxy drops these calls and leaves the ops in flight alone.
    assert outside and all(tag in s for s in outside), outside

    connections.close_all()  # No op has used the next connection.
    mark = len(logged(log))
    with psycopg.connect(url, autocommit=True) as pg:
        pg.execute("TRUNCATE t")
    workload()
    outside = logged(log)[mark + 1 :]
    assert outside
    assert not any("reproit:" in s for s in outside), outside


def bad_query(request: Any) -> HttpResponse:
    with pytest.raises(ProgrammingError), connections["default"].cursor() as cur:
        cur.execute("SELECT missing FROM t")
    return HttpResponse("no", status=500)


def echo(request: HttpRequest) -> HttpResponse:
    form = request.POST.dict()  # Read first: Django parses a form from the live stream.
    seen.append((form, request.body.decode(), request.headers.get("Transfer-Encoding")))
    return JsonResponse({})


seen: list[tuple[dict[str, Any], str, str | None]] = []
urlpatterns = [path("x", bad_query), path("echo", echo)]


@pytest.mark.parametrize("body", ["a=1&b=" + "x" * 200_000, ""])
def test_a_chunked_body_reaches_a_django_view(
    ctl: FakeControl, monkeypatch: pytest.MonkeyPatch, body: str
) -> None:
    """Django reads only as many bytes as `CONTENT_LENGTH` says, and a chunked request has none."""
    configure()
    monkeypatch.setattr(settings, "ROOT_URLCONF", __name__, raising=False)
    monkeypatch.setattr(settings, "ALLOWED_HOSTS", ["*"])
    seen.clear()
    form = {"CONTENT_TYPE": "application/x-www-form-urlencoded", "HTTP_HOST": "shop.test"}
    extra = {"PATH_INFO": "/echo", "wsgi.input_terminated": True, **form}
    chunked_call(WSGIHandler(), Pieces(body.encode()), **extra)
    want = {"a": "1", "b": "x" * 200_000} if body else {}
    # The body is decoded, so the header that says "chunked" must not stay next to a length.
    assert seen == [(want, body, None if body else "Chunked")]
    req = ctl.wait_for("start")[0]["req"]
    assert req["body"] == {"text": body} and ["transfer-encoding", "Chunked"] in req["headers"]


def test_the_connection_check_after_a_database_error_is_tagged(
    server: tuple[str, Path], ctl: FakeControl, monkeypatch: pytest.MonkeyPatch
) -> None:
    """After an error, Django sends `SELECT 1` when the server closes the response."""
    url, log = server
    configure(url)
    monkeypatch.setattr(settings, "ROOT_URLCONF", __name__, raising=False)
    monkeypatch.setattr(settings, "ALLOWED_HOSTS", ["*"])
    status, _ = wsgi_call(reproit.ReproItWsgiMiddleware(WSGIHandler()), host="shop.test")
    assert status.startswith("500")
    op = ctl.wait_for("start")[0]["op"]
    checks = [s for s in logged(log) if s.endswith("SELECT 1")]
    assert checks == [f"/*reproit:{op}*/ SELECT 1"]
