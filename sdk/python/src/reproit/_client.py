"""NDJSON client for the Repro It control server: one loopback TCP connection, many requests."""

from __future__ import annotations

import contextlib
import json
import socket
import threading
import time
from concurrent.futures import Future
from typing import Any

VERSION = "0.1.1"
MAX_LINE_BYTES = 8 * 1024 * 1024
CONNECT_TIMEOUT_S = 2.0
RETRY_AFTER_S = 1.0


class Client:
    """Frames carry an increasing `id`. A reader thread resolves the matching pending future."""

    def __init__(self, address: str) -> None:
        host, _, port = address.rpartition(":")
        self._addr = (host or "127.0.0.1", int(port))
        self._wlock = threading.Lock()
        self._plock = threading.Lock()
        self._pending: dict[int, Future[dict[str, Any]]] = {}
        self._next_id = 0
        self._sock: socket.socket | None = None
        self._retry_at = 0.0
        self.mode = ""

    def connect(self) -> str:
        """Connect if needed and return the hello mode. Raises OSError."""
        with self._wlock:
            self._sock or self._connect()
            return self.mode

    def request(self, msg: dict[str, Any]) -> Future[dict[str, Any]]:
        """Send a frame and return a future for its reply. Raises OSError when not connected."""
        with self._wlock:
            return self._send(self._sock or self._connect(), msg)

    def notify(self, msg: dict[str, Any]) -> None:  # Never raises.
        with contextlib.suppress(OSError):
            self.request(msg).add_done_callback(lambda f: f.exception())

    def _send(self, sock: socket.socket, msg: dict[str, Any]) -> Future[dict[str, Any]]:
        fut: Future[dict[str, Any]] = Future()
        with self._plock:
            self._next_id += 1
            frame_id = self._next_id
            self._pending[frame_id] = fut
        try:
            sock.sendall(
                (json.dumps({"id": frame_id, **msg}, separators=(",", ":")) + "\n").encode()
            )
        except OSError:
            self._drop(sock)
            raise
        return fut

    def _connect(self) -> socket.socket:
        if time.monotonic() < self._retry_at:
            raise ConnectionError("control server unavailable")
        sock = None
        try:  # A refused or confused control server is not retried on every request.
            sock = socket.create_connection(self._addr, timeout=CONNECT_TIMEOUT_S)
            sock.settimeout(None)
            self._sock = sock
            threading.Thread(target=self._read, args=(sock,), daemon=True).start()
            hello = {"t": "hello", "sdk": "python", "version": VERSION}
            reply = self._send(sock, hello).result(CONNECT_TIMEOUT_S)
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
            while chunk := sock.recv(65536):
                buf += chunk
                while (nl := buf.find(b"\n")) >= 0:
                    line, buf = buf[:nl], buf[nl + 1 :]
                    reply = json.loads(line)
                    with self._plock:
                        fut = self._pending.pop(reply["id"], None)
                    if fut is not None:
                        fut.set_result(reply)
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
        for fut in pending.values():
            fut.set_exception(ConnectionError("control connection closed"))
