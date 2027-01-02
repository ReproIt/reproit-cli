"""One control connection driven by an asyncio event loop, for the ASGI middleware.

The threaded `Client` pays a reader thread wakeup and a GIL handoff for every reply. Here the loop
itself reads the socket, so a request round trip has no thread and no cross-thread future. Frames
of one op (`start` and `end`) must share a connection, because the engine tracks ops per
connection. The middleware therefore keeps the connection it opened `start` on until `end`.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import time
from collections.abc import Callable
from typing import Any, cast

from ._nowait import Permit
from ._op import TOO_LARGE, UNREADABLE, skip_frame

MAX_LINE_BYTES = 8 * 1024 * 1024
# A server that stops reading must not make the app buffer without bound. A write on top of a
# backlog of this size aborts the connection, and the app runs as if Repro It were absent. One
# frame can be MAX_LINE_BYTES, so a smaller bound would abort on a single large body.
MAX_WRITE_BUFFER_BYTES = 2 * MAX_LINE_BYTES
FLUSH_TIMEOUT_S = 2.0


# The engine refuses a capture with an empty value name, counts it, and prints a warning.
_NO_CAPTURE: dict[str, Any] = {"values": {"": []}}


def _line(frame_id: int, msg: dict[str, Any]) -> bytes | None:
    """One line of strict JSON, or None when `msg` has none. Text stays UTF-8: a `\\uXXXX` escape
    makes a Cyrillic body three times as large. A lone surrogate has no UTF-8 form."""
    frame = {"id": frame_id, **msg}
    try:
        text = json.dumps(frame, separators=(",", ":"), ensure_ascii=False, allow_nan=False)
        return text.encode("utf-8", "replace") + b"\n"
    except Exception:  # A host value can raise anything here.
        return None


def encode_frame(frame_id: int, msg: dict[str, Any]) -> bytes:
    """One line that the engine accepts. A frame that is not JSON or is over MAX_LINE_BYTES, such
    as a body full of NUL bytes, is replaced: the op must still open and end in the engine. A
    `start` goes as a `skip`. An `end` loses its response, and then its capture."""
    line = _line(frame_id, msg)
    if line is not None and len(line) <= MAX_LINE_BYTES:
        return line
    if msg.get("t") == "start":
        reason = UNREADABLE if line is None else TOO_LARGE
        return encode_frame(frame_id, skip_frame(msg["op"], msg["req"]["target"], reason))
    outcome = msg.get("outcome", {})
    if "response" in outcome:
        kept = {k: v for k, v in outcome.items() if k != "response"}
        return encode_frame(frame_id, {**msg, "outcome": kept})
    error = outcome.get("error") and {"kind": "Exception", "message": "", "frame": None}
    bare = {"status": outcome.get("status"), "error": error}
    ticks = _NO_CAPTURE if msg.get("ticks") else {}  # Replay sends none and gets its verdict.
    end = {"t": "end", "op": msg.get("op"), "outcome": bare, "ticks": ticks}
    return _line(frame_id, end) or b"\n"  # The engine passes over an empty line.


class AsyncConn(asyncio.Protocol):
    def __init__(self, loop: asyncio.AbstractEventLoop, answered: Callable[[], None]) -> None:
        """`answered` runs for each reply to a `start` that nobody waits for."""
        self._loop, self._answered = loop, answered
        self.permit = Permit()
        self._pending: dict[int, asyncio.Future[dict[str, Any]]] = {}
        self._next_id = 0
        self._buf = b""
        self._transport: asyncio.Transport | None = None
        self._backlog: asyncio.Future[None] | None = None  # Done when the kernel has every frame.
        self.mode = ""
        self.closed = False

    def connection_made(self, transport: asyncio.BaseTransport) -> None:
        # No isinstance check: the transports of uvloop do not inherit from `asyncio.Transport`.
        self._transport = cast(asyncio.Transport, transport)
        self._transport.set_write_buffer_limits(0)  # `pause_writing` then reports any backlog.

    def connection_lost(self, exc: Exception | None) -> None:
        self.abort()

    def pause_writing(self) -> None:
        self._backlog = self._loop.create_future()

    def resume_writing(self) -> None:
        if self._backlog is not None and not self._backlog.done():
            self._backlog.set_result(None)

    async def flushed(self) -> None:
        """Wait until the kernel has every frame, so that the process can end without a loss.
        Only a frame larger than the socket buffer, or a server that does not read, costs a wait."""
        if self._backlog is not None and not self._backlog.done():
            await asyncio.wait([self._backlog], timeout=FLUSH_TIMEOUT_S)

    def data_received(self, data: bytes) -> None:
        *lines, self._buf = (self._buf + data).split(b"\n")
        try:
            for line in lines:
                reply = json.loads(line)
                if self.permit.read(reply) is not None:
                    self._answered()
                elif (fut := self._pending.pop(reply["id"], None)) is not None and not fut.done():
                    fut.set_result(reply)
        except (ValueError, KeyError, TypeError):
            self.abort()  # A garbage reply ends this connection.
            return
        if len(self._buf) > MAX_LINE_BYTES:
            self.abort()

    def request(self, msg: dict[str, Any]) -> asyncio.Future[dict[str, Any]]:
        """Send a frame and return the future of its reply. Raises ConnectionError when closed."""
        fut = self._loop.create_future()
        self._pending[self._write(msg)[0]] = fut
        return fut

    def start(self, msg: dict[str, Any], budget_s: float) -> asyncio.Future[dict[str, Any]] | None:
        """Queue a `start` or `skip`. None means that the handler does not wait for the reply."""
        frame_id, line = self._write(self.permit.stamp(msg))
        if self.permit.sent(frame_id, line, time.monotonic() + budget_s):
            return None
        fut = self._pending[frame_id] = self._loop.create_future()
        return fut

    def forget(self, fut: asyncio.Future[dict[str, Any]]) -> None:
        """Drop the waiter of a reply that is overdue."""
        for key in [k for k, waiter in self._pending.items() if waiter is fut]:
            del self._pending[key]
            self.permit.forget(key)

    def abandon(self) -> int:
        """In a forked child: use the connection no more, and return its file descriptor or -1.
        The transport must not be closed here, because the child shares the poll set."""
        transport, self._transport, self.closed = self._transport, None, True
        self._backlog, self._pending = None, {}
        sock = transport.get_extra_info("socket") if transport is not None else None
        return sock.fileno() if sock is not None else -1

    def notify(self, msg: dict[str, Any]) -> None:  # Never raises.
        with contextlib.suppress(OSError):
            self._write(msg)

    def _write(self, msg: dict[str, Any]) -> tuple[int, bytes]:
        if self.closed or self._transport is None:
            raise ConnectionError("control connection closed")
        if self._transport.get_write_buffer_size() > MAX_WRITE_BUFFER_BYTES:
            self.abort()
            raise ConnectionError("control server is not reading")
        self._next_id += 1
        line = encode_frame(self._next_id, msg)
        self._transport.write(line)
        return self._next_id, line

    def abort(self) -> None:
        """Close now and fail every waiter. Safe to call more than once."""
        self.closed = True
        if self._transport is not None:
            self._transport.abort()
        self.resume_writing()
        pending, self._pending = self._pending, {}
        for fut in pending.values():
            if not fut.done():
                fut.set_exception(ConnectionError("control connection closed"))
