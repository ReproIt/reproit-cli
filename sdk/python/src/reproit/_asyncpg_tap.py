"""Records asyncpg in process by tapping its asyncio transport. Round trips are cut as
crates/proxy/src/pg_trip.rs and pg.rs cut them."""

from __future__ import annotations

import asyncio
import struct
from collections import deque
from typing import Any

from asyncpg import introspection

from . import _tape
from ._capture import body_of
from ._pg_record import Connection, message

MAX_FRAME_BYTES = 8 * 1024 * 1024
_BACKEND = b"123ACDEIKNnRSsTtVZv"
_COMPLETES = b"12TnCsI3"
# The calls of the asyncpg protocol that run SQL. Every query and cursor goes through them.
_IO = {"query", "prepare", "bind", "execute", "bind_execute", "bind_execute_many"}
_IO |= {"copy_in", "copy_out"}
_LOOKUPS = frozenset(
    text for text in vars(introspection).values() if isinstance(text, str) and "pg_type" in text
)


def _cstr(data: bytes, at: int) -> tuple[str, int]:
    end = data.index(0, at)
    return data[at:end].decode(), end + 1


def _frames(buf: bytearray) -> list[tuple[bytes, bytes]]:
    """Takes the complete typed messages off `buf`."""
    out, at = [], 0
    while len(buf) - at >= 5:
        length = struct.unpack_from("!I", buf, at + 1)[0]
        if not 4 <= length <= MAX_FRAME_BYTES:
            raise ValueError("postgres message length")
        if len(buf) - at < length + 1:
            break
        out.append((bytes(buf[at : at + 1]), bytes(buf[at + 5 : at + 1 + length])))
        at += length + 1
    del buf[:at]
    return out


def _bind(body: bytes) -> tuple[str, str, list[bytes | None]]:
    portal, at = _cstr(body, 0)
    statement, at = _cstr(body, at)
    formats = struct.unpack_from("!H", body, at)[0]
    at += 2 + 2 * formats
    count = struct.unpack_from("!H", body, at)[0]
    at += 2
    params: list[bytes | None] = []
    for _ in range(count):
        length = struct.unpack_from("!i", body, at)[0]
        at += 4
        params.append(None if length < 0 else body[at : at + length])
        at += max(length, 0)
    return portal, statement, params


class Tap:
    def __init__(self) -> None:
        self.conn = Connection(_LOOKUPS)
        self.broken = False
        self._out, self._in = bytearray(), bytearray()
        self._statements: dict[str, str] = {}
        self._portals: dict[str, tuple[str, list[Any]]] = {}
        self._steps: list[dict[str, Any]] = []
        self._open: tuple[int, str] | None = None
        self._replies = 0
        self._ends: deque[tuple[int | None, dict[str, Any] | None]] = deque()
        self._reply = bytearray()
        self._done = 0
        self._flushed: tuple[dict[str, Any], bytes] | None = None

    def lose(self) -> None:
        self.broken = True
        self._out, self._in, self._reply = bytearray(), bytearray(), bytearray()
        self._flushed = None
        self._ends.clear()
        self._portals.clear()
        if tape := _tape.current():
            tape.lose()

    def wrote(self, data: bytes) -> None:
        if not self.broken:
            try:
                self._out += data
                for tag, body in _frames(self._out):
                    self._frontend(tag, body)
            except Exception:  # Bytes that cannot be followed lose the capture, not the query.
                self.lose()
        elif tape := _tape.current():
            tape.lose()

    def read(self, data: bytes) -> None:
        if not self.broken:
            try:
                self._in += data
                for tag, body in _frames(self._in):
                    self._backend(tag, body)
            except Exception:
                self.lose()

    def _step(self, sql: str, params: list[Any], execute: bool) -> None:
        self._steps.append({"sql": sql, "params": params, "execute": execute})

    def _frontend(self, tag: bytes, body: bytes) -> None:
        if tag == b"Q":
            self._step(_cstr(body, 0)[0], [], True)
        elif tag == b"P":
            name, at = _cstr(body, 0)
            self._statements[name] = sql = _cstr(body, at)[0]
            self._step(sql, [], False)
        elif tag == b"B":
            portal, name, raw = _bind(body)
            params = [None if p is None else body_of(p) for p in raw]
            self._portals[portal] = (self._statements[name], params)
            self._step(self._statements[name], params, False)
            self._open = (len(self._steps) - 1, portal)
        elif tag == b"E":
            portal = _cstr(body, 0)[0]
            if self._open and self._open[1] == portal:
                self._steps[self._open[0]]["execute"] = True
            else:  # A second Execute of a portal, for a cursor that fetches in batches.
                self._step(*self._portals[portal], True)
            self._open = None
        elif tag == b"C":
            name = _cstr(body, 1)[0]
            (self._statements if body[:1] == b"S" else self._portals).pop(name, None)
        elif tag not in b"DSHX":
            raise ValueError("unsupported postgres message")
        self._replies += tag in b"PBDEC"
        flushed = tag == b"H" and self._replies > 0
        if flushed or tag in b"SQ":
            self._finish_trip(self._replies if flushed else None)

    def _finish_trip(self, replies: int | None) -> None:
        steps, self._steps, self._open = self._steps, [], None
        # A prepare of an earlier op on this warm connection comes with `conn.trip`.
        self._ends.append((replies, self.conn.trip(steps) if steps else None))
        self._replies = 0

    def _backend(self, tag: bytes, body: bytes) -> None:
        if tag not in _BACKEND:
            raise ValueError("unsupported postgres reply")
        frame = message(tag, body)
        self._reply += frame
        if len(self._reply) > MAX_FRAME_BYTES:
            raise ValueError("postgres reply size")
        if not self._ends:
            # Nothing waits for it, such as a notification for an earlier invocation.
            self._reply.clear()
            return
        replies, effect = self._ends[0]
        if replies is None:
            complete = tag == b"Z"
        else:
            self._done += tag in _COMPLETES
            complete = tag == b"E" or self._done >= replies
        if not complete:
            return
        if tag == b"Z" and body == b"I":  # The server drops the portals outside a transaction.
            self._portals.clear()  # The parameters of the last query can be large.
        self._ends.popleft()
        wire, self._reply, self._done = bytes(self._reply), bytearray(), 0
        # The ReadyForQuery of the Sync after a flushed round trip ends that round trip.
        flushed, self._flushed = self._flushed, None
        if flushed and replies is None and effect is None:
            flushed[0]["reply"] = {"postgres": {"wire": body_of(flushed[1] + frame)}}
        if effect is not None:
            effect["reply"] = {"postgres": {"wire": body_of(wire)}}
            if replies is not None:
                self._flushed = (effect, wire)


class _Reads(asyncio.Protocol):
    def __init__(self, protocol: Any, tap: Tap) -> None:
        self._protocol, self._tap = protocol, tap

    def data_received(self, data: bytes) -> None:
        self._tap.read(data)
        self._protocol.data_received(data)

    def connection_lost(self, exc: Exception | None) -> None:
        self._protocol.connection_lost(exc)

    def eof_received(self) -> Any:
        return self._protocol.eof_received()

    def pause_writing(self) -> None:
        self._protocol.pause_writing()

    def resume_writing(self) -> None:
        self._protocol.resume_writing()


class Untapped:
    """The protocol of a connection with no tap. A capture whose queries use it is lost."""

    def __init__(self, protocol: Any, transport: Any) -> None:
        self._protocol = protocol
        # "uvloop", or the package of another loop whose transports refuse a tap.
        self._loop = type(transport).__module__.partition(".")[0]

    def __getattr__(self, name: str) -> Any:
        if name in _IO and (tape := _tape.current()):
            tape.lose()
            line = f"asyncpg cannot be recorded on {self._loop}."
            _tape.warn("asyncpg", f"{line} Use the default asyncio loop.")
        return getattr(self._protocol, name)


def attach(protocol: Any, transport: Any) -> Tap:
    """Tap a connection that is authenticated. A transport that cannot be tapped, such as the
    one of uvloop, gives a broken tap, so that no capture misses its queries."""
    tap = Tap()
    write, writelines = transport.write, transport.writelines

    def new_write(data: Any) -> None:
        tap.wrote(bytes(data))
        write(data)

    def new_writelines(parts: Any) -> None:
        chunks = [bytes(p) for p in parts]
        tap.wrote(b"".join(chunks))
        writelines(chunks)

    try:
        transport.write, transport.writelines = new_write, new_writelines
        transport.set_protocol(_Reads(protocol, tap))
    except (AttributeError, NotImplementedError):
        tap.broken = True
    return tap
