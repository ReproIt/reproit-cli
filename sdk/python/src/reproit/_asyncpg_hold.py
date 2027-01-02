"""Tells the Postgres proxy which op a connection works for, with the silent hold of
docs/protocol.md. The SQL then stays the same for each op, so asyncpg keeps its prepared
statements. It stands in for the asyncpg protocol, which every call with a reply goes through."""

from __future__ import annotations

import contextlib
import functools
import os
import struct
from collections.abc import Iterator
from typing import Any

from ._op import current

_PROXY_ENV = "REPROIT_POSTGRES_PROXY"
# The calls that run a statement of the app or of asyncpg.
_STATEMENTS = {"query", "prepare", "bind", "execute", "bind_execute", "bind_execute_many"}
# Also calls with replies that are due, during which no hold must go out.
_CALLS = _STATEMENTS | {"copy_in", "copy_out", "close_statement", "close_portal"}


def op_id() -> str | None:
    op = current()
    return op.id if op and op.tagging else None


def at_proxy(transport: Any) -> bool:
    """True when the real peer of `transport`, also under TLS, is the Postgres proxy. Another
    server would not know the hold, and replies would then mix the ops."""
    host, _, port = os.environ.get(_PROXY_ENV, "").rpartition(":")
    peer = transport.get_extra_info("peername")
    return isinstance(peer, tuple) and (peer[0], str(peer[1])) == (host.strip("[]"), port)


class Holder:
    def __init__(self, protocol: Any, transport: Any) -> None:
        self._protocol, self._transport = protocol, transport
        self._held: str | None = None  # The op that the proxy has for this connection.
        self._busy = False
        self._lookup = False

    @contextlib.contextmanager
    def lookup(self) -> Iterator[None]:
        """For a type lookup of asyncpg, which has no hold. A connection sends it once, but a
        replay opens new connections and sends it again. So each capture must have it, and the
        proxy keeps it for each capture only when no op owns it."""
        before, self._lookup = self._lookup, True
        try:
            yield
        finally:
            self._lookup = before

    def __getattr__(self, name: str) -> Any:
        found = getattr(self._protocol, name)
        if name not in _CALLS:
            return found
        return functools.partial(self._call, found, name in _STATEMENTS)

    async def _call(self, method: Any, holds: bool, *args: Any, **kw: Any) -> Any:
        protocol = self._protocol
        if protocol._is_cancelling():
            # The call would wait for this itself. A hold must not go out before the replies of
            # the cancelled call are in.
            await protocol._wait_for_cancellation(protocol._get_timeout(None))
        # Between the checks and the write of `method` no other task runs.
        if self._busy:
            return await method(*args, **kw)  # asyncpg refuses it and sends nothing.
        self._busy = True
        try:
            if holds:
                self._hold(None if self._lookup else op_id())
            return await method(*args, **kw)
        finally:
            self._busy = False

    def _hold(self, op: str | None) -> None:
        """Send the hold of `op` with no reply, which costs no round trip. The proxy takes it
        only when no reply is due, because it could else be a row of a COPY."""
        if op == self._held or self._protocol.is_closed():
            return
        body = b"reproit:hold=" + (op or "").encode()
        self._transport.write(b"d" + struct.pack("!I", len(body) + 4) + body)
        self._held = op
