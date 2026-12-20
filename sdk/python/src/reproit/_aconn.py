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
from typing import Any

MAX_LINE_BYTES = 8 * 1024 * 1024
# A server that stops reading must not make the app buffer without bound. Above this the
# connection is aborted and the app runs as if Repro It were absent.
MAX_WRITE_BUFFER_BYTES = 1024 * 1024


class AsyncConn(asyncio.Protocol):
    def __init__(self, loop: asyncio.AbstractEventLoop) -> None:
        self._loop = loop
        self._pending: dict[int, asyncio.Future[dict[str, Any]]] = {}
        self._next_id = 0
        self._buf = b""
        self._transport: asyncio.Transport | None = None
        self.mode = ""
        self.closed = False

    def connection_made(self, transport: asyncio.BaseTransport) -> None:
        self._transport = transport  # type: ignore[assignment]

    def connection_lost(self, exc: Exception | None) -> None:
        self.abort()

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
        self._next_id += 1
        frame = json.dumps({"id": self._next_id, **msg}, separators=(",", ":")) + "\n"
        self._transport.write(frame.encode())
        if self._transport.get_write_buffer_size() > MAX_WRITE_BUFFER_BYTES:
            self.abort()
            raise ConnectionError("control server is not reading")
        return self._next_id

    def abort(self) -> None:
        """Close now and fail every waiter. Safe to call more than once."""
        self.closed = True
        if self._transport is not None:
            self._transport.abort()
        pending, self._pending = self._pending, {}
        for fut in pending.values():
            if not fut.done():
                fut.set_exception(ConnectionError("control connection closed"))
