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
from typing import Any, cast

from ._op import TOO_LARGE, skip_frame

MAX_LINE_BYTES = 8 * 1024 * 1024
# A server that stops reading must not make the app buffer without bound. A write on top of a
# backlog of this size aborts the connection, and the app runs as if Repro It were absent. One
# frame can be MAX_LINE_BYTES, so a smaller bound would abort on a single large body.
MAX_WRITE_BUFFER_BYTES = 2 * MAX_LINE_BYTES
FLUSH_TIMEOUT_S = 2.0


def encode_frame(frame_id: int, msg: dict[str, Any]) -> bytes:
    """One line. Text stays UTF-8: a `\\uXXXX` escape makes a Cyrillic body three times as large,
    and the engine refuses a line over MAX_LINE_BYTES. A lone surrogate has no UTF-8 form.
    A `start` over that limit, such as a body full of NUL bytes, goes as a `skip` of the same op."""
    text = json.dumps({"id": frame_id, **msg}, separators=(",", ":"), ensure_ascii=False)
    line = text.encode("utf-8", "replace") + b"\n"
    if msg.get("t") == "start" and len(line) > MAX_LINE_BYTES:
        return encode_frame(frame_id, skip_frame(msg["op"], msg["req"]["target"], TOO_LARGE))
    return line


class AsyncConn(asyncio.Protocol):
    def __init__(self, loop: asyncio.AbstractEventLoop) -> None:
        self._loop = loop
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
                if (fut := self._pending.pop(reply["id"], None)) is not None and not fut.done():
                    fut.set_result(reply)
        except (ValueError, KeyError, TypeError):
            self.abort()  # A garbage reply ends this connection.
            return
        if len(self._buf) > MAX_LINE_BYTES:
            self.abort()

    def request(self, msg: dict[str, Any]) -> asyncio.Future[dict[str, Any]]:
        """Send a frame and return the future of its reply. Raises ConnectionError when closed."""
        fut = self._loop.create_future()
        self._pending[self._write(msg)] = fut
        return fut

    def notify(self, msg: dict[str, Any]) -> None:  # Never raises.
        with contextlib.suppress(OSError):
            self._write(msg)

    def _write(self, msg: dict[str, Any]) -> int:
        if self.closed or self._transport is None:
            raise ConnectionError("control connection closed")
        if self._transport.get_write_buffer_size() > MAX_WRITE_BUFFER_BYTES:
            self.abort()
            raise ConnectionError("control server is not reading")
        self._next_id += 1
        self._transport.write(encode_frame(self._next_id, msg))
        return self._next_id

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
