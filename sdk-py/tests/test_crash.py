"""Crash capture: the journal keeps each operation that a crash ends, and the
next start makes its capture."""

import contextlib
import signal
import threading
import time


def test_a_killed_process_leaves_a_crash_capture_of_the_waiting_request(project):
    app = project.start()
    waiting = threading.Thread(target=lambda: _ignore(app.request, "/slow", timeout=5), daemon=True)
    waiting.start()
    # The request now waits in its timer.
    time.sleep(1)
    assert any((project.dir / ".reproit" / "journal").glob("*.journal"))
    app.stop(signal.SIGKILL)
    project.start()
    crash = project.capture_of("GET /slow")
    # The engine names a crash with no error identity `crashed:<signal>`.
    assert crash["error"].startswith("crashed"), crash
    report = project.json(crash["id"])
    assert report["verdict"] == "still_fails", report


def test_an_exception_that_ends_the_process_is_the_error_of_its_crash_capture(project):
    app = project.start()
    with contextlib.suppress(OSError):
        app.request("/reindex", {}, timeout=10)
    app.process.wait(timeout=30)
    assert app.process.returncode == 1, app.stderr()
    assert "RuntimeError: the index is damaged" in app.stderr()
    project.start()
    crash = project.capture_of("POST /reindex")
    assert crash["error"].startswith("crashed"), crash
    assert "RuntimeError" in crash["error"], crash


def _ignore(work, *args, **kwargs):
    with contextlib.suppress(OSError):
        work(*args, **kwargs)
