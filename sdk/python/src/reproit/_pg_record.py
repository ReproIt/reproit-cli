"""Turns Postgres round trips into effects, shared by the psycopg and asyncpg taps."""

from __future__ import annotations

import re
import struct
from typing import Any

from . import _tape

MAX_CONNECTION_SUPPORT = 500
_SESSION_FUNCTIONS = [
    "version",
    "current_setting",
    "set_config",
    "pg_advisory_unlock_all",
    "current_schema",
    "current_database",
    "database",
]
_RESETS = ("discard ", "deallocate ", "reset ", "unlisten ", "close all")
_SHOW_SETTINGS = (
    "variables",
    "session variables",
    "global variables",
    "collation",
    "transaction isolation level",
    "transaction read only",
    "transaction deferrable",
    "time zone",
    "session authorization",
)
_SHOW_STATE = "warnings errors status processlist tables databases grants events triggers profiles"
_COMMENT = re.compile(r"--[^\n]*|/\*.*?(\*/|$)", re.S)


def message(tag: bytes, body: bytes) -> bytes:
    return tag + struct.pack("!I", len(body) + 4) + body


def _reads_only_session(select: str) -> bool:
    if " from " in select:
        return False
    names = re.findall(r"([a-z0-9_]*)\(", select)
    if any(name and name not in _SESSION_FUNCTIONS for name in names):
        return False
    return "@@" in select or any(names)


def _session_statement(statement: str, tagged: bool) -> bool:
    text = " ".join(statement.split())
    if text.startswith(_RESETS):
        return True
    if text.startswith("show "):
        rest = text[5:]
        one_word = " " not in rest and rest not in _SHOW_STATE.split()
        return one_word or rest.startswith(_SHOW_SETTINGS)
    if text.startswith(("select ", "with ")) and "pg_type" in text:
        return True
    if (text.startswith("set ") or "set_config(" in text) and tagged:
        return False
    return text.startswith("set ") or (text.startswith("select ") and _reads_only_session(text))


def is_session_sql(sql: str, tagged: bool) -> bool:
    """`is_session_sql` of crates/proxy/src/session.rs."""
    text = _COMMENT.sub(" ", sql).lower()
    statements = [s.strip() for s in text.split(";") if s.strip()]
    return bool(statements) and all(_session_statement(s, tagged) for s in statements)


class Connection:
    """What one connection did that a fresh replay process does again: session setup and
    prepares. A warm connection did it in an earlier invocation."""

    def __init__(self) -> None:
        self.support: dict[str, dict[str, Any]] = {}

    def remember(self, name: str, effect: dict[str, Any]) -> None:
        if name in self.support or len(self.support) < MAX_CONNECTION_SUPPORT:
            self.support[name] = effect

    def attach(self, tape: _tape.Tape) -> None:
        for effect in self.support.values():
            known = any(s["call"] is effect["call"] for s in tape.support)
            if effect["reply"] is not None and not known:
                tape.add(effect["call"], effect["reply"], support=True)

    def trip(self, steps: list[dict[str, Any]]) -> dict[str, Any]:
        """The effect of a round trip that starts now. The caller sets its reply."""
        call = {"postgres": {"steps": steps}}
        executed = any(s["execute"] for s in steps)
        tape = _tape.current()
        keep = not executed or all(is_session_sql(s["sql"], False) for s in steps)
        if tape is None:
            effect: dict[str, Any] = {"call": call, "reply": None}
        else:
            self.attach(tape)
            support = not executed or all(is_session_sql(s["sql"], True) for s in steps)
            effect = tape.add(call, support=support)
        if keep:
            self.remember(repr(steps), effect)
        return effect
