"""Records real requests to the FastAPI fixture app, then replays each
capture with the real CLI in the sandbox: the failure still fails, the other
requests give the same response, and the fix gives `fixed`."""

import signal


def test_a_failing_request_replays_as_still_fails_and_the_fix_as_fixed(project):
    app = project.start({"SHOP_REGION": "eu-west"})
    assert app.request("/price/pen?discount=0")[0] == 500
    assert app.request("/work")[0] == 200
    status, race = app.request("/race")
    assert (status, race) == (200, '{"order":["fast","mid","slow"]}')
    app.stop()
    rows = project.captures(1, "failure")
    failure = next(row for row in rows if row["route"] == "GET /price/{item}")
    assert failure["status"] == 500
    assert failure["error"].startswith("ZeroDivisionError"), failure
    report = project.json(failure["id"])
    assert report["verdict"] == "still_fails", report
    project.fix()
    report = project.json(failure["id"])
    assert report["verdict"] == "fixed", report


def test_successes_replay_the_same_with_the_recorded_clock_randomness_and_order(project):
    app = project.start({"SHOP_REGION": "eu-west"})
    for path in ("/work", "/race"):
        assert app.request(path)[0] == 200
    app.stop(signal.SIGINT)
    rows = project.captures(2)
    ids = [row["id"] for row in rows if row["route"] in ("GET /work", "GET /race")]
    assert len(ids) == 2, rows
    verdicts = project.json("check", *ids)
    assert [each["verdict"] for each in verdicts] == ["same", "same"], verdicts
