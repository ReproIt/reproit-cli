from __future__ import annotations

from starlette.requests import Request
from starlette.responses import JSONResponse, Response

from fake_control import FakeControl
from test_shim import call, make_app


def ok(request: Request) -> Response:
    return JSONResponse({"n": 7}, status_code=201, headers={"x-a": "1"})


def end_outcome(ctl: FakeControl) -> dict[str, object]:
    return ctl.wait_for("end")[0]["outcome"]  # type: ignore[no-any-return]


def test_flag_on_sends_exact_response(ctl: FakeControl) -> None:
    ctl.capture = True
    call(make_app(ok))
    response = end_outcome(ctl)["response"]
    assert response["status"] == 201  # type: ignore[index]
    assert response["body"] == {"text": '{"n":7}'}  # type: ignore[index]
    headers = dict(map(tuple, response["headers"]))  # type: ignore[index]
    assert headers["x-a"] == "1" and headers["content-type"] == "application/json"


def test_flag_off_sends_no_response(ctl: FakeControl) -> None:
    call(make_app(ok))
    assert "response" not in end_outcome(ctl)


def test_body_over_cap_sends_no_response(ctl: FakeControl) -> None:
    ctl.capture = True
    big = Response(b"x" * (4 * 1024 * 1024 + 1))
    call(make_app(lambda request: big))
    outcome = end_outcome(ctl)
    assert outcome["status"] == 200 and "response" not in outcome


def test_replay_always_sends_response(ctl: FakeControl) -> None:
    ctl.mode = "replay"
    call(make_app(ok), headers={"x-reproit-op": "op-1"})
    response = end_outcome(ctl)["response"]
    assert response["body"] == {"text": '{"n":7}'}  # type: ignore[index]


def test_job_sends_its_return_value_when_asked(ctl: FakeControl) -> None:
    import reproit

    ctl.capture = True
    reproit.run_op("charge", {"n": 1}, lambda p: {"total": 2})
    body = {"text": '{"total": 2}'}
    assert end_outcome(ctl)["response"] == {"status": 200, "headers": [], "body": body}
