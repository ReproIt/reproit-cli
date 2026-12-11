"""The JSON form of a Postgres cell in the text format, and its text again.

A value is what the Rust and Node.js Postgres adapters store: a JSON
boolean or number for the boolean and numeric types, parsed JSON for
`json` and `jsonb`, a JSON array for an array, `$bytes` for `bytea`, and
the server's text for the other types. An array with a lower bound other
than 1 is `{"lower_bounds": [...], "items": [...]}`. The masking rules then
see each element and each JSON field, and seeded replay inserts each one
as a value of its column.
"""

from __future__ import annotations

import base64
import json
import math

BOOL, BYTEA, TEXT, JSON, JSONB = 16, 17, 25, 114, 3802
INTS = frozenset((20, 21, 23, 26))
FLOATS = frozenset((700, 701))
# Postgres allows at most six array dimensions.
DIMENSIONS = 6


def array_of(types, oid: int) -> tuple[int, str] | None:
    """The element type and delimiter of array type `oid`, from psycopg's
    registry, which also finds a type by the OID of its array."""
    info = types.get(oid) if types is not None else None
    if info is None or getattr(info, "array_oid", 0) != oid or info.oid == oid:
        return None
    return info.oid, getattr(info, "delimiter", ",") or ","


def cell_json(oid: int, data: bytes | None, encoding: str, array=None):
    """The JSON value of the text `data` of a cell of type `oid`. `array`
    is `array_of(oid)` for an array type."""
    if data is None:
        return None
    if array is not None:
        parsed = parse_array(data.decode(encoding), array[1])
        if parsed is not None:
            return _elements(parsed, array[0], encoding)
    if oid == BOOL:
        return data == b"t"
    if oid in INTS:
        return int(data)
    if oid in FLOATS:
        number = float(data)
        return number if math.isfinite(number) else data.decode()
    if oid == BYTEA and data.startswith(b"\\x"):
        return {"$bytes": base64.b64encode(bytes.fromhex(data[2:].decode())).decode()}
    text = data.decode(encoding)
    if oid in (JSON, JSONB):
        try:
            return json.loads(text)
        except ValueError:
            return text
    return text


def _elements(parsed, element: int, encoding: str):
    bounds, items = parsed

    def each(item):
        if isinstance(item, list):
            return [each(inner) for inner in item]
        return cell_json(element, None if item is None else item.encode(encoding), encoding)

    items = each(items)
    return items if bounds is None else {"lower_bounds": bounds, "items": items}


def cell_text(oid: int, value, array=None) -> bytes | None:
    """The text that the server sends for the recorded `value`. A value
    that its type cannot hold (a mask) stays as it is: the caller then
    sends its column as text."""
    if value is None:
        return None
    if array is not None and (isinstance(value, list) or _bounded(value)):
        return array_text(value, array).encode()
    if oid in (JSON, JSONB):
        return json.dumps(value, ensure_ascii=False).encode()
    if isinstance(value, bool):
        return b"t" if value else b"f"
    if isinstance(value, (int, float)):
        return repr(value).encode()
    if isinstance(value, str):
        return value.encode()
    if isinstance(value, dict) and isinstance(value.get("$bytes"), str) and len(value) == 1:
        return b"\\x" + base64.b64decode(value["$bytes"]).hex().encode()
    return json.dumps(value, separators=(",", ":")).encode()


def _bounded(value) -> bool:
    return isinstance(value, dict) and set(value) == {"lower_bounds", "items"}


def array_text(value, array: tuple[int, str]) -> str:
    """The text of an array in the form that `cell_json` makes. Each
    element is quoted, which psycopg's loader reads as the server's form."""
    element, delimiter = array
    prefix, items = "", value
    if _bounded(value):
        items, lengths, level = value["items"], [], value["items"]
        while isinstance(level, list) and len(lengths) < DIMENSIONS:
            lengths.append(len(level))
            level = level[0] if level else None
        bounds = value["lower_bounds"]
        prefix = (
            "".join(f"[{low}:{low + n - 1}]" for low, n in zip(bounds, lengths, strict=False)) + "="
        )

    def each(item) -> str:
        if isinstance(item, list):
            return "{" + delimiter.join(each(inner) for inner in item) + "}"
        text = cell_text(element, item)
        if text is None:
            return "NULL"
        quoted = text.decode().replace("\\", "\\\\").replace('"', '\\"')
        return f'"{quoted}"'

    return prefix + each(items if isinstance(items, list) else [])


def parse_array(text: str, delimiter: str):
    """`(lower bounds or None, nested lists of element texts)` for the
    server's text of an array, or None for a text that is not one."""
    bounds = None
    if text.startswith("["):
        head, sep, text = text.partition("=")
        if not sep:
            return None
        try:
            bounds = [int(part.split(":")[0]) for part in head[1:-1].split("][")]
        except ValueError:
            return None
    reader = _Reader(text, delimiter)
    items = reader.array(0)
    if items is None or reader.at != len(text):
        return None
    return bounds, items


class _Reader:
    def __init__(self, text: str, delimiter: str) -> None:
        self.text, self.delimiter, self.at = text, delimiter, 0

    def array(self, depth: int):
        if depth >= DIMENSIONS or not self.text.startswith("{", self.at):
            return None
        self.at += 1
        items: list = []
        if self.text.startswith("}", self.at):
            self.at += 1
            return items
        while True:
            item = self.item(depth)
            if item is False:
                return None
            items.append(item)
            if self.text.startswith(self.delimiter, self.at):
                self.at += len(self.delimiter)
            elif self.text.startswith("}", self.at):
                self.at += 1
                return items
            else:
                return None

    def item(self, depth: int):
        """An element text, None for NULL, a list, or False on bad text."""
        if self.text.startswith("{", self.at):
            inner = self.array(depth + 1)
            return False if inner is None else inner
        if self.text.startswith('"', self.at):
            return self.quoted()
        start = self.at
        while self.at < len(self.text) and self.text[self.at] not in (self.delimiter, "}"):
            self.at += 1
        word = self.text[start : self.at]
        if not word:
            return False
        return None if word.upper() == "NULL" else word

    def quoted(self):
        out, at = [], self.at + 1
        while at < len(self.text):
            char = self.text[at]
            if char == "\\" and at + 1 < len(self.text):
                out.append(self.text[at + 1])
                at += 2
            elif char == '"':
                self.at = at + 1
                return "".join(out)
            else:
                out.append(char)
                at += 1
        return False
