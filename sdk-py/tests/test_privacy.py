"""Default masking and fail open."""

import json

import pytest

EMAIL = "alice@corp.example"
NAME = "Zelda Quartz"


def test_an_email_is_masked_in_the_app_log_and_in_the_capture(project):
    app = project.start()
    status, body = app.request("/signup", {"email": EMAIL, "name": NAME})
    assert (status, json.loads(body)) == (200, {"welcome": NAME})
    app.stop()
    assert "signup for" in app.stderr()
    assert EMAIL not in app.stderr()
    row = next(row for row in project.captures(1) if row["route"] == "POST /signup")
    kept = project.cli("keep", row["id"])
    text = (project.dir / "reproit" / "kept" / f"{row['id']}.json").read_text()
    for raw in (EMAIL, NAME, "Zelda"):
        assert raw not in text, f"{raw} is in the kept check"
        assert raw not in kept.stdout + kept.stderr
    verdicts = project.json("check", row["id"])
    assert verdicts[0]["verdict"] == "same", verdicts


@pytest.mark.parametrize("fault", ["begin", "effect", "end", "sink"])
def test_a_fault_of_the_engine_never_changes_a_response(project, fault):
    app = project.start({"REPROIT_FAULT": fault})
    assert app.request("/work")[0] == 200
    assert app.request("/price/pen?discount=0")[0] == 500
    status, body = app.request("/price/mug?discount=10")
    assert (status, json.loads(body)) == (200, {"item": "mug", "total": 9000})
    assert app.process.poll() is None, app.stderr()
