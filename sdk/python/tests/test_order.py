"""The startup warning for a middleware of the app that wraps `ReproItMiddleware`."""

from __future__ import annotations

from typing import Any

import pytest
from starlette.applications import Starlette
from starlette.middleware.base import BaseHTTPMiddleware
from starlette.middleware.gzip import GZipMiddleware
from starlette.responses import Response
from starlette.routing import Route

import reproit
from fake_control import FakeControl
from test_shim import call


class Outer:
    def __init__(self, app: Any) -> None:
        self.app = app

    async def __call__(self, scope: Any, receive: Any, send: Any) -> None:
        await self.app(scope, receive, send)


async def dispatch(request: Any, call_next: Any) -> Any:
    return await call_next(request)


OURS: tuple[Any, dict[str, Any]] = (reproit.ReproItMiddleware, {})


@pytest.mark.parametrize(
    ("added", "name"),
    [
        ([OURS, (Outer, {})], "Outer"),
        ([OURS, (BaseHTTPMiddleware, {"dispatch": dispatch})], "dispatch"),
        ([(Outer, {}), OURS], None),
        # A middleware of a package outside is common and answers no error of the app.
        ([OURS, (GZipMiddleware, {})], None),
    ],
)
def test_warns_once_when_app_code_wraps_the_middleware(
    ctl: FakeControl,
    capsys: pytest.CaptureFixture[str],
    added: list[tuple[Any, dict[str, Any]]],
    name: str | None,
) -> None:
    app = Starlette(routes=[Route("/x", lambda request: Response("ok"))])
    for cls, options in added:
        app.add_middleware(cls, **options)
    assert [call(app).status_code for _ in range(2)] == [200, 200]
    warnings = [line for line in capsys.readouterr().err.splitlines() if "WARNING" in line]
    assert len(warnings) == (1 if name else 0), warnings
    assert name is None or f"{name} wraps ReproItMiddleware" in warnings[0]
