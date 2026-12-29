"""The exception behind a 500 of Flask, which Flask turns into a response itself."""

from __future__ import annotations

from typing import Any

import pytest
from flask import Flask, abort
from werkzeug.test import Client

import reproit
from fake_control import FakeControl


def app() -> Any:
    flask = Flask(__name__)

    @flask.get("/bug")
    def bug() -> str:
        raise KeyError("discount")

    @flask.get("/missing")
    def missing() -> str:
        abort(404)

    return reproit.ReproItWsgiMiddleware(flask.wsgi_app)


@pytest.mark.parametrize(("path", "status", "kind"), [("/bug", 500, "KeyError"),
                                                      ("/missing", 404, None)])  # fmt: skip
def test_flask_gives_the_exception_of_a_500(
    ctl: FakeControl, path: str, status: int, kind: str | None
) -> None:
    assert Client(app()).get(path).status_code == status
    outcome = ctl.wait_for("end")[0]["outcome"]
    assert outcome["status"] == status
    assert (outcome["error"] or {}).get("kind") == kind
