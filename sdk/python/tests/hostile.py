"""Builds the host values of `sdk/hostile_values.json`, one new value for each call."""

from __future__ import annotations

import datetime
import json
from collections.abc import Callable
from pathlib import Path
from typing import Any

MATRIX = json.loads((Path(__file__).resolve().parents[2] / "hostile_values.json").read_text())
CASES: list[tuple[str, str]] = [(case["name"], case["recorded"]) for case in MATRIX["cases"]]


class Custom:
    def __init__(self) -> None:
        self.sub = "u1"


class ThrowingSerializer(dict[str, Any]):
    def items(self) -> Any:
        raise RuntimeError("the serializer of the host failed")


class ThrowingGetter:
    @property
    def __class__(self) -> Any:  # The first thing that a type check reads.
        raise RuntimeError("the getter of the host failed")


def cycle() -> Any:
    value: dict[str, Any] = {"sub": "u1"}
    value["self"] = value
    return value


def deep_nesting() -> Any:
    value: list[Any] = []
    for _ in range(100_000):
        value = [value]
    return value


async def pending() -> str:
    return "never awaited"


BUILDERS: dict[str, Callable[[], Any]] = {
    "big_integer": lambda: {"id": 10**400},
    "cycle": cycle,
    "custom_object": lambda: {"user": Custom()},
    "throwing_serializer": lambda: ThrowingSerializer(sub="u1"),
    "throwing_getter": ThrowingGetter,
    "date": lambda: {"exp": datetime.datetime(2026, 1, 1)},
    "not_a_number": lambda: {"score": float("nan")},
    "bytes": lambda: b"\xff\x00",
    "function": lambda: cycle,
    "deep_nesting": deep_nesting,
    "lone_surrogate": lambda: {"name": "a\ud800b"},
    "pending_async": pending,
}
