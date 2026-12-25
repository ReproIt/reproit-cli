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


class _Resp:
    """Cuts a stream into RESP2 and RESP3 values. It keeps its place between reads, so the work
    is linear in the bytes however they arrive. Push messages answer no command and are left out."""

    def __init__(self) -> None:
        self.buf = bytearray()
        self.at = 0  # Where the next header starts. A bulk string can put it past the bytes.
        self.seen = 0  # No line ends before this.
        self.open: list[int] = []  # The values still to come at each level of nesting.
        self.push = False

    def feed(self, data: bytes) -> list[bytes]:
        buf, out = self.buf, []
        buf += data
        while True:
            if self.at and not self.open and self.at <= len(buf):
                if not self.push:
                    out.append(bytes(buf[: self.at]))
                del buf[: self.at]
                self.at = self.seen = 0
            elif (line := buf.find(b"\r\n", max(self.at, self.seen))) >= 0:
                self._header(bytes(buf[self.at : self.at + 1]), buf[self.at + 1 : line], line + 2)
            else:
                break
        self.seen = max(self.at, len(buf) - 1)
        if len(buf) > MAX_FRAME_BYTES:
            raise ValueError("redis frame size")
        return out

    def _header(self, kind: bytes, head: bytearray, end: int) -> None:
        """Takes the value whose first line ends at `end`."""
        if not self.at:
            self.push = kind == b">"
        if kind not in b"+-:_#,(" and not (head == b"-1" and kind in b"$*"):
            count = int(head)  # Streamed values have `?` here and are refused.
            if not 0 <= count <= MAX_FRAME_BYTES:
                raise ValueError("redis frame")
            if kind in b"$!=":
                end += count + 2
            elif kind in b"*%~>|":
                # An attribute is a map, and then the value that it describes.
                items = count * 2 + (kind == b"|") if kind in b"%|" else count
                if items:
                    if len(self.open) > 32:
                        raise ValueError("redis frame depth")
                    self.open.append(items)
                    self.at = end
                    return
            else:
                raise ValueError("redis frame type")
        self.at = end
        while self.open:
            self.open[-1] -= 1
            if self.open[-1]:
                return
            self.open.pop()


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
        self._out, self._in = _Resp(), _Resp()
        # The effect that each pending reply fills, or None for a command that is not kept.
        self._pending: deque[dict[str, Any] | None] = deque()

    def _lose(self) -> None:
        self.broken = True
        self._out, self._in = _Resp(), _Resp()  # A broken tap must not keep the bytes it has.
        self._pending.clear()
        if tape := _tape.current():
            tape.lose()

    def wrote(self, data: bytes) -> None:
        if not self.broken:
            try:
                for frame in self._out.feed(data):
                    self._pending.append(self._command(_args(frame)))
            except Exception:  # Bytes that cannot be followed lose the capture only.
                self._lose()
        elif tape := _tape.current():
            tape.lose()

    def read(self, data: bytes) -> None:
        if not self.broken:
            try:
                for frame in self._in.feed(data):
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
        # Sent once, so later invocations on this connection need it too. One with more than a
        # version, such as a client name, can hold a value of this invocation.
        if name == b"HELLO" and len(args) == 2 and args[1].isdigit():
            self._conn._reproit_hello = {"call": call, "reply": None}
            return self._conn._reproit_hello  # type: ignore[no-any-return]
        if tape is None:
            return None
        hello = getattr(self._conn, "_reproit_hello", None)
        if hello and hello["reply"] and all(s["call"] != hello["call"] for s in tape.support):
            tape.add(hello["call"], hello["reply"], support=True)
        return tape.add(call, support=name == b"HELLO")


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
