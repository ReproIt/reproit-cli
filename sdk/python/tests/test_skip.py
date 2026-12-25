"""ASGI requests that are too large to record: the op opens with `skip`, and its calls carry it."""

from __future__ import annotations

import pytest
from starlette.requests import Request
from starlette.responses import Response

import reproit
from fake_control import FakeControl
from test_shim import call, make_app


@pytest.mark.parametrize(
    "body",
    [
        b"x" * (4 * 1024 * 1024 + 1),
        b"\0" * (2 * 1024 * 1024),  # Under the cap, but its JSON line is over 8 MiB.
    ],
)
def test_a_request_too_large_to_record_has_its_own_op(ctl: FakeControl, body: bytes) -> None:
    """Without an op its calls had no tag, and the engine gave them to another request."""
    tagged: list[str] = []

    async def upload(request: Request) -> Response:
        tagged.append(reproit.tag_sql("SELECT 1"))
        assert await request.body() == body
        raise ValueError("bad upload")

    assert call(make_app(upload), "POST", content=body).status_code == 500
    skip, end = ctl.wait_for("skip")[0], ctl.wait_for("end")[0]
    assert (skip["target"], skip["reason"], end["op"]) == ("/x", "too_large", skip["op"])
    assert end["outcome"]["status"] == 500
    assert tagged == [f"/*reproit:{skip['op']}*/ SELECT 1"]
    assert not [f for f in ctl.frames if f["t"] == "start"]


def test_a_large_request_in_replay_runs_without_an_op(ctl: FakeControl) -> None:
    """The replayed app can call itself. Only the recorded request must have its data."""
    ctl.mode = "replay"
    app = make_app(lambda request: Response(str(reproit.current())))
    assert call(app, "POST", content=b"x" * (4 * 1024 * 1024 + 1)).text == "None"
    assert not [f for f in ctl.frames if f["t"] == "skip"]
