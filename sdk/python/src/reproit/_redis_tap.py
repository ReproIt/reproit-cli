"""Records redis-py in process by tapping the bytes of each connection. Commands and replies
pair in order, so pipelines and MULTI are recorded."""

from __future__ import annotations

import socket
from collections import deque
from typing import Any

from . import _tape
from ._capture import body_of

MAX_FRAME_BYTES = 8 * 1024 * 1024
_SKIPPED = {b"AUTH", b"SELECT", b"CLIENT", b"PING", b"READONLY"}
_NO_PAIRING = {b"SUBSCRIBE", b"PSUBSCRIBE", b"SSUBSCRIBE", b"MONITOR"}
_PATCHED = "_reproit_tapped"
_DROPPED = "_reproit_no_credentials"


def _frame_end(buf: bytes, at: int, depth: int = 0) -> int | None:
    """Where the RESP2 or RESP3 value at `at` ends, or None when it is not complete."""
    line = buf.find(b"\r\n", at)
    if line < 0:
        return None
    kind, head, end = buf[at : at + 1], buf[at + 1 : line], line + 2
    if kind in b"+-:_#,(":
        return end
    if head == b"-1" and kind in b"$*":
        return end
    count = int(head)  # Streamed values have `?` here and are refused.
    if count < 0 or count > MAX_FRAME_BYTES or depth > 32:
        raise ValueError("redis frame")
    if kind in b"$!=":
        return end + count + 2 if len(buf) >= end + count + 2 else None
    if kind not in b"*%~":
        raise ValueError("redis frame without one reply")  # Push and attribute frames.
    for _ in range(count * 2 if kind == b"%" else count):
        item = _frame_end(buf, end, depth + 1)
        if item is None:
            return None
        end = item
    return end


def _args(command: bytes) -> list[bytes]:
    args, at = [], command.index(b"\r\n") + 2
    while at < len(command):
        line = command.index(b"\r\n", at)
        end = line + 2 + int(command[at + 1 : line])
        args.append(command[line + 2 : end])
        at = end + 2
    return args


class Tap:
    def __init__(self, conn: Any) -> None:
        self._conn = conn
        self.broken = False
        self._out, self._in = bytearray(), bytearray()
        # The effect that each pending reply fills, or None for a command that is not kept.
        self._pending: deque[dict[str, Any] | None] = deque()

    def _lose(self) -> None:
        self.broken = True
        if tape := _tape.current():
            tape.lose()

    def _frames(self, buf: bytearray) -> list[bytes]:
        data, out, at = bytes(buf), [], 0
        while at < len(data) and (end := _frame_end(data, at)) is not None:
            out.append(data[at:end])
            at = end
        del buf[:at]
        if len(buf) > MAX_FRAME_BYTES:
            raise ValueError("redis frame size")
        return out

    def wrote(self, data: bytes) -> None:
        if not self.broken:
            try:
                self._out += data
                for frame in self._frames(self._out):
                    self._pending.append(self._command(_args(frame)))
            except Exception:  # Bytes that cannot be followed lose the capture only.
                self._lose()
        elif tape := _tape.current():
            tape.lose()

    def read(self, data: bytes) -> None:
        if not self.broken:
            try:
                self._in += data
                for frame in self._frames(self._in):
                    if effect := self._pending.popleft():
                        effect["reply"] = {"redis": {"wire": body_of(frame)}}
            except Exception:
                self._lose()

    def _command(self, args: list[bytes]) -> dict[str, Any] | None:
        name = args[0].upper() if args else b""
        if name in _NO_PAIRING:
            raise ValueError("redis command without one reply")
        if name in _SKIPPED:
            return None
        if name == b"HELLO" and b"AUTH" in (upper := [a.upper() for a in args]):
            at = upper.index(b"AUTH")
            args = args[:at] + args[at + 3 :]
        call = {"redis": {"args": [body_of(a) for a in args]}}
        tape = _tape.current()
        if name == b"HELLO":  # Sent once, so later invocations on this connection need it too.
            self._conn._reproit_hello = {"call": call, "reply": None}
            return self._conn._reproit_hello  # type: ignore[no-any-return]
        if tape is None:
            return None
        hello = getattr(self._conn, "_reproit_hello", None)
        if hello and hello["reply"] and all(s["call"] != hello["call"] for s in tape.support):
            tape.add(hello["call"], hello["reply"], support=True)
        return tape.add(call)


class _Socket:
    def __init__(self, sock: Any, tap: Tap) -> None:
        self._sock, self.tap = sock, tap

    def sendall(self, data: Any, *args: Any) -> Any:
        self.tap.wrote(bytes(data))
        return self._sock.sendall(data, *args)

    def recv(self, size: int, flags: int = 0) -> Any:
        data = self._sock.recv(size, flags) if flags else self._sock.recv(size)
        if not flags & socket.MSG_PEEK:
            self.tap.read(data)
        return data

    def recv_into(self, buffer: Any, *args: Any) -> Any:
        count = self._sock.recv_into(buffer, *args)
        self.tap.read(memoryview(buffer)[:count].tobytes())
        return count

    def __getattr__(self, name: str) -> Any:
        return getattr(self._sock, name)


class _Reader:
    def __init__(self, reader: Any, tap: Tap) -> None:
        self._reader, self._tap = reader, tap

    async def read(self, *args: Any) -> Any:
        return self._took(await self._reader.read(*args))

    async def readline(self) -> Any:
        return self._took(await self._reader.readline())

    async def readexactly(self, size: int) -> Any:
        return self._took(await self._reader.readexactly(size))

    def _took(self, data: bytes) -> bytes:
        self._tap.read(data)
        return data

    def __getattr__(self, name: str) -> Any:
        return getattr(self._reader, name)


class _Writer:
    def __init__(self, writer: Any, tap: Tap) -> None:
        self._writer, self.tap = writer, tap

    def write(self, data: Any) -> None:
        self.tap.wrote(bytes(data))
        self._writer.write(data)

    def writelines(self, parts: Any) -> None:
        chunks = [bytes(p) for p in parts]
        self.tap.wrote(b"".join(chunks))
        self._writer.writelines(chunks)

    def __getattr__(self, name: str) -> Any:
        return getattr(self._writer, name)


def install() -> None:
    from redis.asyncio.connection import AbstractConnection as AsyncConnection
    from redis.connection import AbstractConnection

    sync: Any = AbstractConnection
    aio: Any = AsyncConnection
    if getattr(sync, _PATCHED, False):
        return
    connected, connected_async = sync.on_connect_check_health, aio.on_connect_check_health
    send, send_async = sync.send_packed_command, aio.send_packed_command

    def on_connect(self: Any, *args: Any, **kw: Any) -> Any:
        self.__dict__.pop("_reproit_hello", None)
        self._sock = _Socket(self._sock, Tap(self))
        return connected(self, *args, **kw)

    async def on_connect_async(self: Any, *args: Any, **kw: Any) -> Any:
        self.__dict__.pop("_reproit_hello", None)
        tap = Tap(self)
        self._reader, self._writer = _Reader(self._reader, tap), _Writer(self._writer, tap)
        return await connected_async(self, *args, **kw)

    def check(stream: Any, wrapper: type) -> None:
        # A connection from before the install has no tap.
        if stream is not None and not isinstance(stream, wrapper) and (tape := _tape.current()):
            tape.lose()

    def send_packed(self: Any, *args: Any, **kw: Any) -> Any:
        check(self._sock, _Socket)
        return send(self, *args, **kw)

    async def send_packed_async(self: Any, *args: Any, **kw: Any) -> Any:
        check(self._writer, _Writer)
        return await send_async(self, *args, **kw)

    sync.on_connect_check_health, aio.on_connect_check_health = on_connect, on_connect_async
    sync.send_packed_command, aio.send_packed_command = send_packed, send_packed_async
    setattr(sync, _PATCHED, True)


def drop_credentials() -> None:
    """Under the runner no server checks a password, and the recorded HELLO has none."""
    from redis.asyncio.connection import AbstractConnection as AsyncConnection
    from redis.connection import AbstractConnection

    if getattr(AbstractConnection, _DROPPED, False):
        return
    setattr(AbstractConnection, _DROPPED, True)
    for cls in (AbstractConnection, AsyncConnection):
        connected: Any = cls.on_connect_check_health

        def on_connect(self: Any, *args: Any, _next: Any = connected, **kw: Any) -> Any:
            self.username = self.password = self.credential_provider = None
            return _next(self, *args, **kw)

        cls.on_connect_check_health = on_connect  # type: ignore[method-assign]
