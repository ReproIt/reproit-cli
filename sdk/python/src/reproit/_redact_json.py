"""Edits of JSON text in place. An app can use a text that holds JSON as it is, so each byte outside
an edited value must stay."""

from __future__ import annotations

import json
import re
from collections.abc import Callable

# A string ends at a quote after an even number of backslashes.
SCALAR = re.compile(r'"[^"\\]*(?:\\.[^"\\]*)*"|-?[0-9][0-9.eE+-]*|[\[\]{},]', re.S)
NAMED = re.compile(r"\s*:")

# The names of the fields around a scalar, the nearest last, and the scalar as a string or a number.
Edit = Callable[[list[str], "str | int | float", bool], "str | None"]


def edit_json(text: str, edit: Edit) -> str | None:
    """Replace each string and number of the object or list in `text` for which `edit` returns a
    text. A list passes on the name of its field, and the last argument is then true. Return None
    when `text` holds no object or list."""
    if text.lstrip()[:1] not in ("{", "["):
        return None
    try:
        json.loads(text)
    except (ValueError, RecursionError):
        return None
    out: list[str] = []
    copied = 0
    # The names around each open object or list, and whether it is a list.
    around: list[tuple[list[str], bool]] = []
    names: list[str] = []
    for found in SCALAR.finditer(text):
        part = found[0]
        if part in "[]{},":
            if part in "[{":
                around.append((names, part == "["))
            elif part != ",":
                around.pop()
            names = around[-1][0] if around else []
            continue
        value = json.loads(part)
        in_list = around[-1][1]
        is_name = not in_list and NAMED.match(text, found.end()) is not None
        edited = edit([], value, False) if is_name else edit(names, value, in_list)
        if is_name:
            names = [*around[-1][0], value]
        if edited is not None and edited != value:
            out += (text[copied : found.start()], json.dumps(edited, ensure_ascii=False))
            copied = found.end()
    return "".join([*out, text[copied:]])
