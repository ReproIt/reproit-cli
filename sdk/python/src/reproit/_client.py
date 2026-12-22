"""NDJSON client for the Repro It control server: one loopback TCP connection, many requests."""

from __future__ import annotations

import asyncio
import contextlib
import json
import socket
import threading
import time
from concurrent.futures import Future
from typing import Any

from ._aconn import AsyncConn, encode_frame

VERSION = "0.4.2"
MAX_LINE_BYTES = 8 * 1024 * 1024
CONNECT_TIMEOUT_S = 2.0
RETRY_AFTER_S = 1.0
SEND_TIMEOUT_S = 0.5


Reply = dict[str, Any]


def _settle(fut: Future[Reply], outcome: Reply | BaseException) -> None:
    if fut.done():
        return
    if isinstance(outcome, BaseException):
        fut.set_exception(outcome)
    else:
        fut.set_result(outcome)


class Client:
    """Frames carry an increasing `id`. A reader thread settles the waiter of each reply.

    A notify registers no waiter, so a fire-and-forget frame costs no future and its reply is
    dropped by the reader. Sends have a timeout, so a stalled server cannot block the caller (often
    the event loop thread) for longer than SEND_TIMEOUT_S: the connection is dropped instead.
    """

    def __init__(self, address: str) -> None:
        host, _, port = address.rpartition(":")
        self._addr = (host or "127.0.0.1", int(port))
        self._wlock = threading.Lock()
        self._plock = threading.Lock()
        self._pending: dict[int, Future[Reply]] = {}
        self._next_id = 0
        self._sock: socket.socket | None = None
        self._retry_at = 0.0
        self.mode = ""
        self._aconns: dict[asyncio.AbstractEventLoop, AsyncConn] = {}
        self._alocks: dict[asyncio.AbstractEventLoop, asyncio.Lock] = {}
        self._aretry_at = 0.0

    def connect(self) -> str:
        """Connect if needed and return the hello mode. Raises OSError."""
        with self._wlock:
            self._sock or self._connect()
            return self.mode

    def request(self, msg: Reply) -> Future[Reply]:
        """Send a frame and return a future for its reply. Raises OSError when not connected."""
        fut: Future[Reply] = Future()
        with self._wlock:
            self._send(self._sock or self._connect(), msg, fut)
        return fut

    async def aconn(self) -> AsyncConn:
        """The connection of the running loop, opened on first use. Raises OSError.

        Each loop (and so each forked worker) has its own connection and its own ops. A failed
        open is not retried for RETRY_AFTER_S, like the threaded connection.
        """
        loop = asyncio.get_running_loop()
        if (conn := self._aconns.get(loop)) is not None and not conn.closed:
            return conn
        if time.monotonic() < self._aretry_at:
            raise ConnectionError("control server unavailable")
        async with self._alocks.setdefault(loop, asyncio.Lock()):
            if (conn := self._aconns.get(loop)) is not None and not conn.closed:
                return conn  # Another request opened it while this one waited.
            if time.monotonic() < self._aretry_at:
                raise ConnectionError("control server unavailable")
            return await self._aopen(loop)

    async def _aopen(self, loop: asyncio.AbstractEventLoop) -> AsyncConn:
        conn = AsyncConn(loop)
        try:
            async with asyncio.timeout(CONNECT_TIMEOUT_S):
                await loop.create_connection(lambda: conn, *self._addr)
                reply = await conn.request({"t": "hello", "sdk": "python", "version": VERSION})
            if reply.get("t") != "hello" or reply.get("mode") not in ("record", "replay"):
                raise ConnectionError("bad hello reply")
        except (OSError, TimeoutError) as err:
            conn.abort()
            self._aretry_at = time.monotonic() + RETRY_AFTER_S
            raise ConnectionError(str(err)) from err
        conn.mode = reply["mode"]
        for old in [k for k in self._aconns if k.is_closed()]:  # Bounds the table.
            del self._aconns[old], self._alocks[old]
        self._aconns[loop] = conn
        return conn

    def notify(self, msg: Reply) -> None:  # Never raises.
        with contextlib.suppress(OSError), self._wlock:
            self._send(self._sock or self._connect(), msg, None)

    def _send(self, sock: socket.socket, msg: Reply, fut: Future[Reply] | None) -> None:
        self._next_id += 1
        frame_id = self._next_id
        if fut is not None:
            with self._plock:
                self._pending[frame_id] = fut
        try:
            sock.sendall(encode_frame(frame_id, msg))
        except OSError:  # Includes a send timeout. A half-written frame ends the connection.
            with self._plock:
                self._pending.pop(frame_id, None)
            # A stalled server is not reconnected on the next request, which would wait for
            # its hello reply on the app's hot path.
            self._retry_at = time.monotonic() + RETRY_AFTER_S
            self._drop(sock)
            raise

    def _connect(self) -> socket.socket:
        if time.monotonic() < self._retry_at:
            raise ConnectionError("control server unavailable")
        sock = None
        try:  # A refused or confused control server is not retried on every request.
            sock = socket.create_connection(self._addr, timeout=CONNECT_TIMEOUT_S)
            sock.settimeout(SEND_TIMEOUT_S)
            # Else the kernel can hold back a small `end` until the engine acknowledges the frame
            # before it, and a signal that ends the app meanwhile loses the `end`.
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            self._sock = sock
            threading.Thread(target=self._read, args=(sock,), daemon=True).start()
            hello = {"t": "hello", "sdk": "python", "version": VERSION}
            hello_reply: Future[Reply] = Future()
            self._send(sock, hello, hello_reply)
            reply = hello_reply.result(CONNECT_TIMEOUT_S)
            if reply.get("t") != "hello" or reply.get("mode") not in ("record", "replay"):
                raise ConnectionError("bad hello reply")
            self.mode = reply["mode"]
            return sock
        except (OSError, TimeoutError) as err:
            self._retry_at = time.monotonic() + RETRY_AFTER_S
            if sock is not None:
                self._drop(sock)
            raise ConnectionError(str(err)) from err

    def _read(self, sock: socket.socket) -> None:
        buf = b""
        try:
            while True:
                try:
                    chunk = sock.recv(65536)
                except TimeoutError:
                    continue  # The socket timeout is for sends. An idle wait is not an error.
                if not chunk:
                    break
                buf += chunk
                while (nl := buf.find(b"\n")) >= 0:
                    line, buf = buf[:nl], buf[nl + 1 :]
                    reply = json.loads(line)
                    with self._plock:
                        waiter = self._pending.pop(reply["id"], None)
                    if waiter is not None:
                        _settle(waiter, reply)
                if len(buf) > MAX_LINE_BYTES:
                    break
        except (OSError, ValueError, KeyError, TypeError):
            pass  # A garbage reply or a dead socket both end this connection.
        self._drop(sock)

    def _drop(self, sock: socket.socket) -> None:
        if self._sock is sock:
            self._sock = None
        with contextlib.suppress(OSError):
            sock.close()
        with self._plock:
            pending, self._pending = self._pending, {}
        for waiter in pending.values():
            _settle(waiter, ConnectionError("control connection closed"))
