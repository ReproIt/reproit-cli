from __future__ import annotations

import subprocess
import sys

import pytest

import reproit


@pytest.mark.parametrize(
    ("attr", "package", "module"),
    [("PgConnection", "psycopg", "_psycopg"), ("AsyncpgConnection", "asyncpg", "_asyncpg")],
)
def test_missing_driver_is_attribute_error(
    monkeypatch: pytest.MonkeyPatch, attr: str, package: str, module: str
) -> None:
    monkeypatch.setitem(sys.modules, package, None)
    monkeypatch.delitem(sys.modules, f"reproit.{module}", raising=False)
    monkeypatch.delattr(reproit, module, raising=False)
    assert not hasattr(reproit, attr)
    with pytest.raises(AttributeError, match=package) as info:
        getattr(reproit, attr)
    assert isinstance(info.value.__cause__, ImportError)
    assert "uv add" in str(info.value)


def test_unknown_name_is_attribute_error() -> None:
    assert not hasattr(reproit, "NoSuchThing")


def test_importing_reproit_does_not_import_django() -> None:
    code = "import sys, reproit; assert 'django' not in sys.modules, 'django imported'"
    subprocess.run([sys.executable, "-c", code], check=True)
