"""The exception behind a 500 of Django, which its own handler turns into a response."""

from __future__ import annotations

import asyncio
import subprocess
import sys
import threading
from concurrent.futures import ThreadPoolExecutor
from typing import Any

import django
import pytest
from django.conf import settings
from django.core.exceptions import PermissionDenied
from django.core.handlers.asgi import ASGIHandler
from django.core.handlers.wsgi import WSGIHandler
from django.http import Http404, HttpRequest, HttpResponse
from django.urls import path

import reproit
from fake_cloud import FakeCloud
from fake_control import FakeControl
from test_lambda import cloud, invoke, only  # noqa: F401
from test_shim import call
from test_wsgi import wsgi_call

KINDS: dict[str, type[Exception]] = {
    e.__name__: e for e in (TypeError, AttributeError, Http404, PermissionDenied)
}
together = threading.Barrier(4)


def fail(request: HttpRequest) -> HttpResponse:
    kind = request.GET["kind"]
    if "wait" in request.GET:
        together.wait(10)  # Every request is inside its view at the same time.
    raise KINDS[kind](f"bad {kind}")


async def fail_async(request: HttpRequest) -> HttpResponse:
    raise KINDS[request.GET["kind"]]("async")


def answer(request: HttpRequest) -> HttpResponse:
    """A view that answers 500 or 200 itself, after a request inside it failed."""
    WSGIHandler()({**request.environ, "PATH_INFO": "/fail"}, lambda *_: None)  # type: ignore[attr-defined]
    return HttpResponse(status=200)


@pytest.fixture(autouse=True)
def urls(monkeypatch: pytest.MonkeyPatch) -> None:
    if not settings.configured:
        settings.configure(USE_TZ=True, DATABASES={})
        django.setup()
    wanted = {
        "ALLOWED_HOSTS": ["*"], "ROOT_URLCONF": __name__, "MIDDLEWARE": [], "DEBUG": False,
        "REST_FRAMEWORK": {"DEFAULT_AUTHENTICATION_CLASSES": [], "UNAUTHENTICATED_USER": None},
    }  # fmt: skip
    for name, value in wanted.items():
        monkeypatch.setattr(settings, name, value, raising=False)
    from rest_framework.decorators import api_view  # It reads the settings.

    drf = api_view(["GET"])(lambda request: fail(request._request))
    routes = {"fail": fail, "drf": drf, "async": fail_async, "answer": answer}
    monkeypatch.setitem(
        globals(), "urlpatterns", [path(name, view) for name, view in routes.items()]
    )


def outcomes(ctl: FakeControl, count: int) -> dict[str, dict[str, Any]]:
    """The outcome of each op, by the target of its request."""
    ends = {f["op"]: f["outcome"] for f in ctl.wait_for("end", count)}
    return {f["req"]["target"]: ends[f["op"]] for f in ctl.wait_for("start", count)}


@pytest.mark.parametrize("view", ["fail", "drf"])
def test_django_wsgi_gives_the_exception_of_a_500(ctl: FakeControl, view: str) -> None:
    app = reproit.ReproItWsgiMiddleware(WSGIHandler())
    for kind in ("TypeError", "AttributeError"):
        assert wsgi_call(app, url=f"/{view}?kind={kind}")[0].startswith("500")
    seen = outcomes(ctl, 2)
    for kind in ("TypeError", "AttributeError"):
        error = seen[f"/{view}?kind={kind}"]["error"]
        assert (error["kind"], error["message"]) == (kind, f"bad {kind}")
        assert error["frame"].startswith("tests/test_django_errors.py:")


@pytest.mark.parametrize("view", ["fail", "drf", "async"])
def test_django_asgi_gives_the_exception_of_a_500(ctl: FakeControl, view: str) -> None:
    app = reproit.ReproItMiddleware(ASGIHandler())
    assert call(app, url=f"/{view}?kind=TypeError").status_code == 500
    error = ctl.wait_for("end")[0]["outcome"]["error"]
    assert error["kind"] == "TypeError"
    assert error["frame"].startswith("tests/test_django_errors.py:")


def test_overlapping_django_requests_keep_their_own_exception(ctl: FakeControl) -> None:
    app = reproit.ReproItWsgiMiddleware(WSGIHandler())
    kinds = ["TypeError", "AttributeError"] * 2
    targets = [f"/fail?kind={kind}&wait={n}" for n, kind in enumerate(kinds)]
    with ThreadPoolExecutor(4) as pool:
        list(pool.map(lambda target: wsgi_call(app, url=target), targets))
    seen = outcomes(ctl, 4)
    assert [seen[target]["error"]["kind"] for target in targets] == kinds


def test_overlapping_async_django_requests_keep_their_own_exception(ctl: FakeControl) -> None:
    app = reproit.ReproItMiddleware(ASGIHandler())
    kinds = ["TypeError", "AttributeError"] * 2
    targets = [f"/fail?kind={kind}&n={n}" for n, kind in enumerate(kinds)]

    async def one(target: str) -> None:
        import httpx

        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport, base_url="http://t") as client:
            assert (await client.get(target)).status_code == 500

    async def run() -> None:
        await asyncio.gather(*map(one, targets))

    asyncio.run(run())
    seen = outcomes(ctl, 4)
    assert [seen[target]["error"]["kind"] for target in targets] == kinds


@pytest.mark.parametrize(
    ("target", "status"),
    [("/fail?kind=Http404", 404), ("/fail?kind=PermissionDenied", 403),
     ("/drf?kind=Http404", 404), ("/answer?kind=TypeError", 200)],
)  # fmt: skip
def test_an_exception_that_django_handles_is_no_error(
    ctl: FakeControl, target: str, status: int
) -> None:
    wsgi_call(reproit.ReproItWsgiMiddleware(WSGIHandler()), url=target)
    assert ctl.wait_for("end")[0]["outcome"] == {"status": status, "error": None}


def test_django_in_lambda_gives_the_exception_of_a_500(cloud: FakeCloud) -> None:  # noqa: F811
    def handler(event: Any, context: Any) -> dict[str, int]:
        status, _ = wsgi_call(WSGIHandler(), url="/fail?kind=TypeError")
        return {"statusCode": int(status[:3])}

    event = {"httpMethod": "GET", "path": "/fail", "requestContext": {}, "headers": {}}
    assert invoke(reproit.wrap_lambda(handler), event) == {"statusCode": 500}
    assert only(cloud)["outcome"]["error"]["kind"] == "TypeError"


def test_an_app_without_django_does_not_import_it(ctl: FakeControl) -> None:
    code = (
        "import io, sys, reproit\n"
        "app = reproit.ReproItWsgiMiddleware(lambda e, s: s('200 OK', []) or [b''])\n"
        "e = {'REQUEST_METHOD': 'GET', 'PATH_INFO': '/', 'wsgi.input': io.BytesIO()}\n"
        "assert list(app(e, lambda *a: None)) == [b'']\n"
        "assert not [m for m in sys.modules if m.startswith('django')]\n"
    )
    subprocess.run([sys.executable, "-c", code], check=True)
    assert ctl.wait_for("end")[0]["outcome"]["status"] == 200
