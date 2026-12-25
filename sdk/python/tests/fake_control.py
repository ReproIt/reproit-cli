"""A loopback control server that speaks the NDJSON protocol, for unit tests."""

from __future__ import annotations

import json
import socket
import threading
import time
from typing import Any


def _refuse(constant: str) -> None:
    raise AssertionError(f"{constant} is not strict JSON")


class FakeControl:
    """`mode` is the hello reply, `ticks` and `payload` the replay `start` answer, `garbage` breaks
    replies."""

    def __init__(self, mode: str = "record", ticks: dict[str, Any] | None = None) -> None:
        self.mode = mode
        self.ticks = ticks or {}
        self.garbage = False
        self.capture = False  # The `capture_response` flag of the `ok` reply to `start`.
        self.payload: dict[str, str] | None = None
        self.metadata: list[list[str]] = []  # Of the replay `start` answer.
        self.frames: list[dict[str, Any]] = []
        self.closed = 0  # The connections that the app side ended.
        self._lock = threading.Lock()
        self._srv = socket.socket()
        self._srv.bind(("127.0.0.1", 0))
        self._srv.listen()
        self.address = f"127.0.0.1:{self._srv.getsockname()[1]}"
        threading.Thread(target=self._accept, daemon=True).start()

    def close(self) -> None:
        self._srv.close()

    def wait_for(self, kind: str, count: int = 1, timeout_s: float = 5.0) -> list[dict[str, Any]]:
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            with self._lock:
                found = [f for f in self.frames if f["t"] == kind]
            if len(found) >= count:
                return found
            time.sleep(0.01)
        raise AssertionError(f"no {kind} frame")

    def _accept(self) -> None:
        while True:
            try:
                conn, _ = self._srv.accept()
            except OSError:
                return
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _serve(self, conn: socket.socket) -> None:
        try:
            with conn, conn.makefile("rwb") as stream:
                for line in stream:
                    frame = json.loads(line, parse_constant=_refuse)
                    with self._lock:
                        self.frames.append(frame)
                    stream.write(self._reply(frame))
                    stream.flush()
        except OSError:
            pass  # The app side reset the connection, as an exiting event loop does.
        with self._lock:
            self.closed += 1

    def _reply(self, frame: dict[str, Any]) -> bytes:
        if self.garbage and frame["t"] != "hello":
            return b"not json at all\n"
        reply: dict[str, Any] = {"id": frame["id"], "t": "ok"}
        if frame["t"] == "hello":
            reply = {"id": frame["id"], "t": "hello", "mode": self.mode}
        elif frame["t"] == "start" and self.capture:
            reply["capture_response"] = True
        elif frame["t"] == "start" and self.mode == "replay":
            reply = {"id": frame["id"], "t": "ticks", "ticks": self.ticks}
            if self.payload is not None:
                reply["payload"] = self.payload
            if self.metadata:
                reply["metadata"] = self.metadata
        return json.dumps(reply).encode() + b"\n"
