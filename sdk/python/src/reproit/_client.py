"""NDJSON client for the Repro It control server: one loopback TCP connection, many requests."""

from __future__ import annotations

import asyncio
import contextlib
import json
import os
import socket
import threading
import time
from collections import deque
from typing import Any

from ._aconn import MAX_LINE_BYTES, AsyncConn, encode_frame
from ._breaker import Breaker
from ._nowait import Permit
from ._op import abandoned_frame

VERSION = "0.5.1"
CONNECT_TIMEOUT_S = 2.0
RETRY_AFTER_S = 1.0
SEND_TIMEOUT_S = 0.5
RECORD_START_TIMEOUT_S = 2.0
REPLAY_START_TIMEOUT_S = 60.0


Reply = dict[str, Any]


class Waiter:
    """The reply to one frame. Not a `concurrent.futures.Future`: that one shares a lock with the
    thread that waits. A signal handler that runs a job inside that lock would block the reader
    thread, and with it the reply that the job waits for."""

    def __init__(self) -> None:
        self._gate = threading.Lock()
        self._gate.acquire()
        self._outcome: Reply | OSError | None = None
        self.unwaited = False  # A `start` whose handler runs at once.

    def settle(self, outcome: Reply | OSError) -> None:
        """Called once, by the thread that took the waiter out of the pending table."""
        self._outcome = outcome
        self._gate.release()

    def done(self) -> bool:
        return self._outcome is not None

    def result(self, timeout: float) -> Reply:
        """The reply. Raises OSError, which includes TimeoutError."""
        if self._outcome is None:
            self._gate.acquire(timeout=timeout)
        if self._outcome is None:
            raise TimeoutError("no reply from the control server")
        if isinstance(self._outcome, OSError):
            raise self._outcome
        return self._outcome


def release_fd(fd: int) -> None:
    """In a forked child, give up the copy of an event loop socket of the parent. An open copy
    would hide the exit of the parent from the engine. The number stays taken, because the loop
    closes it later. A close through the loop would also change the poll set of the parent."""
    with contextlib.suppress(OSError):
        null = os.open(os.devnull, os.O_RDWR)
        try:
            os.dup2(null, fd, inheritable=False)
        finally:
            os.close(null)


class Client:
    """Frames carry an increasing `id`. A reader thread settles the waiter of each reply.

    A notify registers no waiter, so a fire-and-forget frame costs no future and its reply is
    dropped by the reader. Sends have a timeout, so a stalled server cannot block the caller (often
    the event loop thread) for longer than SEND_TIMEOUT_S: the connection is dropped instead.
    """

    def __init__(self, address: str) -> None:
        host, _, port = address.rpartition(":")
        self._addr = (host or "127.0.0.1", int(port))
        # Reentrant: a signal handler or a finalizer can use the client while its thread sends.
        self._wlock = threading.RLock()
        self._busy = False  # The thread with the lock is inside a send or a connect.
        self._late: deque[Reply] = deque()  # Frames of such a handler, sent after that.
        self._pending: dict[int, tuple[socket.socket, Waiter]] = {}
        self._next_id = 0
        self._sock: socket.socket | None = None
        self._permit = Permit()  # Of `_sock`.
        self._retry_at = 0.0
        self._forked = False
        self.mode = ""
        self.breaker = Breaker()
        self._aconns: dict[asyncio.AbstractEventLoop, AsyncConn] = {}
        self._alocks: dict[asyncio.AbstractEventLoop, asyncio.Lock] = {}
        self._aretry_at = 0.0

    @property
    def replaying(self) -> bool:
        """Replay fails closed, so it never skips the engine."""
        return (self.mode or os.environ.get("REPROIT_MODE")) == "replay"

    def abandon(self) -> None:
        """In a forked child: the connections and their open ops belong to the parent. Takes no
        lock, because a thread that the child does not have can hold it."""
        self._forked = True
        if (sock := self._sock) is not None:
            sock.close()  # Only this copy. A `shutdown` would end the parent's connection.
        for conn in self._aconns.values():
            if (fd := conn.abandon()) >= 0:
                release_fd(fd)

    def connect(self) -> str:
        """Connect if needed and return the hello mode. Raises OSError, also when the engine does
        not answer and this caller must not wait for it."""
        self._judge(self._permit)
        self._admit()
        self._exclusive(None, None)
        return self.mode

    def request(self, msg: Reply) -> Waiter:
        """Send a frame and return a future for its reply. Raises OSError when not connected."""
        fut: Waiter = Waiter()
        self._exclusive(msg, fut)
        return fut

    def start(self, frame: Reply, replay: bool) -> Reply:
        """Send a `start` or `skip` and wait for the reply, unless the engine allows not to.
        Raises OSError, also on a timeout."""
        fut = self.request(frame)
        if fut.unwaited:
            return {"t": "ok"}
        try:
            reply = fut.result(REPLAY_START_TIMEOUT_S if replay else RECORD_START_TIMEOUT_S)
        except TimeoutError:
            self._timed_out(replay)
            for key, (_, waiter) in list(self._pending.items()):
                if waiter is fut:
                    self._pending.pop(key, None)
                    self._permit.forget(key)
            if not replay:
                self.notify(abandoned_frame(frame["op"]))
            raise
        finally:
            if fut.done():  # Any answer, also a closed connection, is no reason to stay open.
                self.breaker.close()
        return reply

    async def astart(self, conn: AsyncConn, frame: Reply, replay: bool) -> Reply:
        """`start` on a connection of the running loop."""
        budget = REPLAY_START_TIMEOUT_S if replay else RECORD_START_TIMEOUT_S
        if (fut := conn.start(frame, budget)) is None:
            return {"t": "ok"}
        until = time.monotonic() + budget
        try:
            await asyncio.wait([fut], timeout=budget)
        except asyncio.CancelledError:
            # An app timeout below the budget must not hide an engine that hangs.
            left = max(until - time.monotonic(), 0)
            asyncio.get_running_loop().call_later(left, self._overdue, conn, fut, replay)
            if not replay:
                conn.notify(abandoned_frame(frame["op"]))
            raise
        self._overdue(conn, fut, replay)
        if not fut.done():
            if not replay:
                conn.notify(abandoned_frame(frame["op"]))
            raise TimeoutError("no reply to start")
        return fut.result()

    def _overdue(self, conn: AsyncConn, fut: asyncio.Future[Reply], replay: bool) -> None:
        """Judge the engine at the end of the budget. Any answer closes the breaker."""
        if fut.done():
            fut.exception()  # Marks it as seen, else asyncio logs an error.
            self.breaker.close()
            return
        conn.forget(fut)
        self._timed_out(replay)

    def _judge(self, permit: Permit) -> None:
        """A `start` that nobody waits for has the same budget. It is judged here, when the next
        one starts, so that it costs no timer."""
        if permit.expire():
            self._timed_out(False)

    def _timed_out(self, replay: bool) -> None:
        if not (replay or self.replaying):
            self.breaker.trip()

    def _admit(self) -> None:
        if self._forked:
            raise ConnectionError("the control connection belongs to the parent process")
        if not self.breaker.admit():
            raise ConnectionError("control server does not answer")

    async def aconn(self) -> AsyncConn:
        """The connection of the running loop, opened on first use. Raises OSError.

        Each loop has its own connection and its own ops. A failed open is not retried for
        RETRY_AFTER_S, like the threaded connection.
        """
        loop = asyncio.get_running_loop()
        conn = self._aconns.get(loop)
        if conn is not None and conn.permit.late():
            # The reply can be unread because a handler blocked the loop. A timer runs after the
            # loop has read its sockets.
            loop.call_later(0, self._judge, conn.permit)
        self._admit()
        if conn is not None and not conn.closed:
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
        conn = AsyncConn(loop, self.breaker.close)
        try:
            async with asyncio.timeout(CONNECT_TIMEOUT_S):
                await loop.create_connection(lambda: conn, *self._addr)
                reply = await conn.request({"t": "hello", "sdk": "python", "version": VERSION})
            if reply.get("t") != "hello" or reply.get("mode") not in ("record", "replay"):
                raise ConnectionError("bad hello reply")
        except (OSError, TimeoutError) as err:
            conn.abort()
            self._aretry_at = time.monotonic() + RETRY_AFTER_S
            self._connect_failed(err)
            raise ConnectionError(str(err)) from err
        except asyncio.CancelledError:
            conn.abort()
            raise
        conn.mode = self.mode = reply["mode"]
        for old in [k for k in self._aconns if k.is_closed()]:  # Bounds the table.
            del self._aconns[old], self._alocks[old]
        self._aconns[loop] = conn
        return conn

    def _connect_failed(self, err: OSError) -> None:
        if isinstance(err, TimeoutError):
            self._timed_out(False)
        else:  # A refused connection costs no wait. RETRY_AFTER_S is enough for it.
            self.breaker.close()

    def notify(self, msg: Reply) -> None:  # Never raises.
        """Send a frame on the open connection. Without one it is dropped: the engine has closed
        the ops of a lost connection, and a new connection would make the app wait for a hello."""
        with contextlib.suppress(OSError):
            self._exclusive(msg, None)

    def _exclusive(self, msg: Reply | None, fut: Waiter | None) -> None:
        """Send `msg` as the only sender. With no `msg`, only connect."""
        if self._forked:
            raise ConnectionError("the control connection belongs to the parent process")
        with self._wlock:
            if self._busy:  # Inside a signal handler or finalizer that interrupted this method.
                if msg is None or fut is not None:
                    raise ConnectionError("the control connection is in use")
                self._late.append(msg)
                return
            self._busy = True
            try:
                sock = self._sock
                if sock is None and (msg is None or fut is not None):
                    sock = self._connect()
                if sock is not None and msg is not None:
                    self._send(sock, msg, fut)
            finally:
                self._busy = False
                while self._late:
                    with contextlib.suppress(IndexError):  # A handler can have sent it.
                        self.notify(self._late.popleft())

    def _send(self, sock: socket.socket, msg: Reply, fut: Waiter | None) -> None:
        self._next_id += 1
        frame_id = self._next_id
        line = encode_frame(frame_id, self._permit.stamp(msg))
        if fut is not None:
            deadline = time.monotonic() + RECORD_START_TIMEOUT_S
            if self._permit.sent(frame_id, line, deadline):
                fut.unwaited = True
            else:
                self._pending[frame_id] = (sock, fut)
        try:
            sock.sendall(line)
        except OSError:  # Includes a send timeout. A half-written frame ends the connection.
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
            self._sock, self._permit = sock, Permit()
            threading.Thread(target=self._read, args=(sock, self._permit), daemon=True).start()
            hello = {"t": "hello", "sdk": "python", "version": VERSION}
            hello_reply: Waiter = Waiter()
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
            self._connect_failed(err)
            raise ConnectionError(str(err)) from err

    def _read(self, sock: socket.socket, permit: Permit) -> None:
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
                    if (deadline := permit.read(reply)) is not None:
                        self._answered(deadline)
                    elif (waiter := self._pending.pop(reply["id"], None)) is not None:
                        waiter[1].settle(reply)
                if len(buf) > MAX_LINE_BYTES:
                    break
        except (OSError, ValueError, KeyError, TypeError):
            pass  # A garbage reply or a dead socket both end this connection.
        self._drop(sock)

    def _answered(self, deadline: float) -> None:
        """The reply to a `start` that nobody waits for. A late one counts as no answer."""
        if time.monotonic() < deadline:
            self.breaker.close()
        else:
            self._timed_out(False)

    def _drop(self, sock: socket.socket) -> None:
        if self._sock is sock:
            self._sock = None
        # Closed before the waiters fail, so that a waiter that is added later fails in its send.
        with contextlib.suppress(OSError):
            sock.close()
        for key, (owner, waiter) in list(self._pending.items()):
            if owner is sock and self._pending.pop(key, None) is not None:
                waiter.settle(ConnectionError("control connection closed"))
