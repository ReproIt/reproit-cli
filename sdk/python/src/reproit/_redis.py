"""Opt-in Redis tagger for redis-py: every command in an op goes with `REPROIT.OP <op>`.

The tag and the command go out in one write. The proxy answers the tag itself, just before the
command's reply, and never sends it upstream. The tagger reads that answer and drops it, so the
app never sees it. Pipelines and MULTI send their commands in one packed write and are left
untagged.
"""

from __future__ import annotations

import contextlib
import os
from typing import Any

from . import _redis_tap, _tape
from ._op import current

TAG = "REPROIT.OP"
# The proxy never makes these ambiguous (connection setup) or never records them (pub/sub). A
# pub/sub connection can also be read by another thread, so the tag reply must not be read there.
_UNTAGGED = {"HELLO", "AUTH", "SELECT", "CLIENT", "PING", "READONLY", "QUIT", "MONITOR"}
_UNTAGGED |= {"SUBSCRIBE", "PSUBSCRIBE", "SSUBSCRIBE"}
_UNTAGGED |= {"UNSUBSCRIBE", "PUNSUBSCRIBE", "SUNSUBSCRIBE"}
_PATCHED = "_reproit_tagged"


def _tagged(conn: Any, args: tuple[Any, ...]) -> list[bytes] | None:
    """The tag and the command packed together, or None when the command is not tagged."""
    op = current()
    if op is None or not op.tagging or not args:
        return None
    name = args[0].decode() if isinstance(args[0], bytes) else str(args[0])
    # redis-py also takes a first argument with spaces, such as "CLIENT SETINFO".
    if name.split(" ", 1)[0].upper() in _UNTAGGED:
        return None
    return [*conn.pack_command(TAG, op.id), *conn.pack_command(*args)]


def instrument_redis() -> None:
    """Tag every redis-py command in an op, sync and asyncio, for all connection classes. Call it
    once before the first command. With `REPROIT_CONTROL` unset it records for `wrap_lambda`
    when that can capture, and else it does nothing."""
    if not os.environ.get("REPROIT_CONTROL"):
        if _tape.enabled():
            _redis_tap.install()
        return
    if _tape.runner:
        _redis_tap.drop_credentials()
    from redis import ResponseError
    from redis.asyncio.connection import AbstractConnection as AsyncConnection
    from redis.connection import AbstractConnection

    if getattr(AbstractConnection, _PATCHED, False):
        return
    # The sync connection classes have no type hints.
    send: Any = AbstractConnection.send_command
    send_async = AsyncConnection.send_command

    def send_command(self: Any, *args: Any, **kw: Any) -> None:
        packed = _tagged(self, args)
        if packed is None:
            send(self, *args, **kw)
            return
        self.send_packed_command(packed, check_health=kw.get("check_health", True))
        # The tag reply. A connection that the proxy relays without recording passes the tag
        # to the server, which answers with an error. Both are dropped.
        with contextlib.suppress(ResponseError):
            self.read_response()

    async def send_command_async(self: AsyncConnection, *args: Any, **kw: Any) -> None:
        packed = _tagged(self, args)
        if packed is None:
            return await send_async(self, *args, **kw)
        await self.send_packed_command(packed, check_health=kw.get("check_health", True))
        with contextlib.suppress(ResponseError):
            await self.read_response()

    AbstractConnection.send_command = send_command  # type: ignore[method-assign]
    AsyncConnection.send_command = send_command_async  # type: ignore[method-assign]
    setattr(AbstractConnection, _PATCHED, True)
