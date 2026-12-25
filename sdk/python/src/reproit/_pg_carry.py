"""Which Postgres calls of one invocation go into the captures of later ones on the same warm
connection. A fresh replay process connects again, so it needs the setup of the driver. It must
never get a value of another request. So only exact forms with names and values of a fixed kind
pass, and all other SQL stays in the capture of its own invocation."""

from __future__ import annotations

import base64
import re
import struct
from typing import Any

# The Postgres names of `HARMLESS` in crates/proxy/src/session_set.rs. Apps set `search_path`,
# `role`, and `application_name` for each tenant or user, so these are not here.
_SETTABLE = """client_encoding timezone datestyle intervalstyle extra_float_digits bytea_output
standard_conforming_strings escape_string_warning backslash_quote client_min_messages
statement_timeout lock_timeout idle_in_transaction_session_timeout idle_session_timeout
transaction_timeout jit geqo synchronous_commit row_security work_mem plan_cache_mode
default_transaction_isolation default_transaction_read_only default_transaction_deferrable
transaction_isolation transaction_read_only lc_messages lc_monetary lc_numeric lc_time xmloption
check_function_bodies"""
_SERVER = "server_version server_version_num server_encoding integer_datetimes"
_SET = "(?:" + "|".join(_SETTABLE.split()) + ")"
_READ = "(?:" + "|".join((_SETTABLE + " " + _SERVER).split()) + ")"
_QUOTED = "'[a-z0-9_ ,.:/+-]{0,64}'"
_VALUE = f"(?:{_QUOTED}|[a-z0-9_.+-]+(?:, ?[a-z0-9_]+)*)"
_MODES = "(?:isolation level|read|write|only|committed|uncommitted|repeatable|serializable"
_MODES += "|not|deferrable|,| )+"
_CALL = "(?:pg_catalog[.])?(?:version|current_database|pg_advisory_unlock_all)[(][)]"
_CALL += f"|current_setting[(]'{_READ}'(?:, ?true)?[)]"
_CALL += f"|set_config[(]'{_SET}', ?{_QUOTED}, ?false[)]"
_ITEM = f"(?:{_CALL})(?: as (?:cur|new))?"  # The two names that asyncpg gives.

# These have no value, so several of them can be in one call, as in the pool reset of asyncpg.
_RESET = re.compile(
    "discard all|deallocate all|close all|unlisten [*]|select pg_advisory_unlock_all[(][)]"
    f"|reset (?:all|{_SET})",
    re.I | re.A,
)
_SETUP = re.compile(
    f"set (?:session )?{_SET} ?(?:=|to ) ?{_VALUE}|set (?:session )?time zone {_VALUE}"
    f"|set names {_VALUE}|set session characteristics as transaction {_MODES}"
    f"|show (?:{_READ}|time zone|transaction isolation level)|select {_ITEM}(?:, ?{_ITEM})*",
    re.I | re.A,
)
# asyncpg restores the setting after a type lookup.
_JIT = re.compile("select set_config[(]'jit', [$]1, false[)]", re.I)
_BEGIN = re.compile(f"(?:begin|start transaction)(?: {_MODES})?;?", re.I)
# A quote, a comment, an escape, a dollar quote, or a number. `$1` is a parameter.
_LITERAL = re.compile(r"""['"\\]|--|/\*|\$(?![0-9])|(?<![\w$])\.?[0-9]""")
# Other statements, such as SET, take a value without a quote.
_QUERY = re.compile(r"\s*(?:select|insert|update|delete|merge|with)\b", re.I)
_TYPE_NAME = re.compile(r"[a-z_][a-z0-9_.]{0,127}(?:\[\])?", re.A)
_OID_ARRAY = struct.pack("!I", 26)  # The element type in a binary array of OIDs.


def is_plain_begin(sql: str) -> bool:
    return _BEGIN.fullmatch(" ".join(sql.split())) is not None


def _is_type(param: dict[str, str] | None) -> bool:
    """A type name, or OIDs in binary."""
    if param is None:
        return False
    if "text" in param and _TYPE_NAME.fullmatch(param["text"]):
        return True
    data = param["text"].encode() if "text" in param else base64.b64decode(param["b64"])
    return data[8:12] == _OID_ARRAY and len(data) >= 20


def carries(steps: list[dict[str, Any]], lookups: frozenset[str]) -> bool:
    """True when a later capture may hold this call. `lookups` has the exact type queries of
    the driver."""
    sql = steps[0]["sql"]
    if any(s["sql"] != sql for s in steps):
        return False
    params = [p for s in steps for p in s["params"]]
    if sql in lookups:
        return all(_is_type(p) for p in params)
    prepare = not any(s["execute"] for s in steps) and not params
    if prepare and _QUERY.match(sql) and not _LITERAL.search(sql):
        return True
    text = " ".join(sql.split()).rstrip("; ")
    if _JIT.fullmatch(text):
        return all(p in ({"text": "on"}, {"text": "off"}) for p in params)
    if params:
        return False
    if _SETUP.fullmatch(text):
        return True
    return all(_RESET.fullmatch(statement.strip()) for statement in text.split(";"))


def is_quiet(reply: dict[str, Any]) -> bool:
    """False for a reply with an error, a notice, or a notification, whose text can be a value."""
    body = reply["postgres"]["wire"]
    wire = body["text"].encode() if "text" in body else base64.b64decode(body["b64"])
    at = 0
    while at < len(wire):
        if wire[at : at + 1] in (b"E", b"N", b"A"):
            return False
        at += 1 + int(struct.unpack_from("!I", wire, at + 1)[0])
    return True
