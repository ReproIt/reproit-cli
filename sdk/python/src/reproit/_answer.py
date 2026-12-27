"""The response of one request as the client gets it, and the single `end` that reports it."""

from __future__ import annotations

import contextlib
from collections.abc import Callable
from typing import Any

from . import _op


class Answer:
    def __init__(self, notify: Callable[[dict[str, Any]], None], op: _op.Op, head: bool) -> None:
        self._notify, self.op = notify, op
        self.status: Any = 0
        self.ended = False
        self._bodiless = head
        self._left: int | None = None  # Body bytes that `Content-Length` still announces.

    def start(self, status: Any, headers: list[list[str]]) -> None:
        self.status, self.op.resp_headers = status, headers
        self._bodiless = self._bodiless or status in (204, 304)
        length = next((v for k, v in headers if k == "content-length"), "")
        if length.isdecimal():
            self._left = 0 if self._bodiless else int(length)

    def add(self, chunk: Any) -> None:
        self.op.add_resp(chunk)
        if self._left is not None:
            with contextlib.suppress(TypeError):  # Not bytes. The server refuses it.
                self._left -= len(chunk)

    @property
    def whole(self) -> bool:
        """True when the declared length is out. A client reads no further and can close."""
        return self._left is not None and self._left <= 0

    def end(self, error: dict[str, Any] | None = None) -> None:
        if not self.ended:
            self.ended = True
            self._notify(self.op.end_frame(self.status or 500, error))

    def abort(self) -> None:
        """The client went away. That is no success, and no failure of the app unless the app had
        already answered with one. Replay sends nothing: its request got no answer."""
        if self.ended or (self._bodiless and self.status):
            return self.end()  # The headers were the whole response.
        if self.op.replay:
            self.ended = True
            return None
        self.op.resp = None  # Never send a cut body.
        if not isinstance(self.status, int) or self.status < 500:
            self.status = 499
        return self.end()
