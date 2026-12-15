"""Jobs: ops without an inbound HTTP request, such as a queue message or a cron run."""

import asyncio
import contextlib
import json
import os
import secrets
import threading
from collections.abc import Awaitable, Callable, Iterator
from typing import Any

from . import _op
from ._asgi import MAX_BODY_BYTES, RECORD_START_TIMEOUT_S, REPLAY_START_TIMEOUT_S, error_identity
from ._client import Client

_replay_claim = threading.Lock()  # Taken once and never given back: only the first call replays.


def _begin(name: str, payload: Any) -> tuple[contextlib.AbstractContextManager[None], Any]:
    """The op scope and the payload for `fn`. A null scope runs `fn` without Repro It."""
    from . import get_client

    if (client := get_client()) is None:
        return contextlib.nullcontext(), payload
    with contextlib.suppress(OSError):
        client.connect()
    mode = client.mode or os.environ.get("REPROIT_MODE", "")
    text: str | None = None
    with contextlib.suppress(TypeError, ValueError):
        text = json.dumps(payload)
    req = {"method": "JOB", "target": f"/{name}", "headers": [], "body": {"text": text or ""}}
    trace, parent = (o.trace, o.id) if (o := _op.current()) else (secrets.token_hex(16), None)
    replay = mode == "replay"
    if replay and os.environ.get("REPROIT_REPLAY_JOB") == name and _replay_claim.acquire(False):
        op_id = _op.valid_id(os.environ.get("REPROIT_REPLAY_OP"))
    elif mode == "record" and text is not None and len(text.encode()) <= MAX_BODY_BYTES:
        op_id = secrets.token_hex(8)
    else:
        return contextlib.nullcontext(), payload
    try:
        if op_id is None:
            raise ValueError("REPROIT_REPLAY_OP is not a valid op ID")
        start = client.request(_op.start_frame(op_id, req, trace, parent))
        reply = start.result(REPLAY_START_TIMEOUT_S if replay else RECORD_START_TIMEOUT_S)
        if replay:  # The recorded payload replaces the given one.
            payload = json.loads((reply.get("payload") or reply["ticks"]["payload"])["text"])
        if replay or reply.get("t") == "ok":
            return _in_op(client, _op.Op(op_id, reply["ticks"] if replay else None, trace)), payload
    except (OSError, TimeoutError, ValueError, TypeError, KeyError, AttributeError) as err:
        if replay:  # Fail closed: a replayed job without its ticks must not run as if recorded.
            raise RuntimeError(f"reproit: replay of job {name!r} failed: {err!r}") from err
    return contextlib.nullcontext(), payload


@contextlib.contextmanager
def _in_op(client: Client, op: _op.Op) -> Iterator[None]:
    token, status, error = _op.context.set(op), 200, None
    try:
        yield
    except BaseException as exc:
        status, error = 500, error_identity(exc)
        raise
    finally:
        _op.context.reset(token)
        client.notify(op.end_frame(status, error))


def run_op[T](name: str, payload: Any, fn: Callable[[Any], T]) -> T:
    """Run `fn(payload)` as a job op. Returns what `fn` returns and raises what it raises."""
    scope, payload = _begin(name, payload)
    with scope:
        return fn(payload)


async def run_op_async[T](name: str, payload: Any, fn: Callable[[Any], Awaitable[T]]) -> T:
    """`run_op` for a coroutine function. The control round trip runs in a worker thread."""
    scope, payload = await asyncio.to_thread(_begin, name, payload)
    with scope:
        return await fn(payload)
