from __future__ import annotations

from collections.abc import Iterator

import pytest

import reproit
from fake_control import FakeControl


@pytest.fixture
def ctl(monkeypatch: pytest.MonkeyPatch) -> Iterator[FakeControl]:
    server = FakeControl()
    monkeypatch.setenv("REPROIT_CONTROL", server.address)
    monkeypatch.setattr(reproit, "_client", None)
    reproit.install()
    yield server
    server.close()
