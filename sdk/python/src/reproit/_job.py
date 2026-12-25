"""Jobs: ops without an inbound HTTP request, such as a queue message or a cron run."""

import asyncio
import contextlib
import json
import os
import secrets
import threading
from collections.abc import Awaitable, Callable, Iterator, Mapping
from typing import Any, NamedTuple

from . import _op
from ._asgi import (
    NO_REPLAY_DATA,
    RECORD_START_TIMEOUT_S,
    REPLAY_START_TIMEOUT_S,
    error_identity,
)
from ._client import Client

_replay_claim = threading.Lock()  # Taken once and never given back: only the first call replays.


class _Run(NamedTuple):
    client: Client
    op: _op.Op


def _same(payload: Any) -> Any:
    return payload


def _begin(
    name: str,
    payload: Any,
    metadata: Mapping[str, str],
    decode: Callable[[Any], Any] = _same,
) -> tuple[_Run | None, Any]:
    """The op and the payload for the handler. No op runs the handler without Repro It.
    `decode` checks a replayed payload before the op runs, so a bad one is not a job failure."""
    from . import get_client

    if (client := get_client()) is None:
        return None, payload
    with contextlib.suppress(OSError):
        client.connect()
    mode = client.mode or os.environ.get("REPROIT_MODE", "")
    text: str | None = None
    with contextlib.suppress(TypeError, ValueError, RecursionError):
        text = json.dumps(payload, allow_nan=False)
    headers = [[k, v] for k, v in metadata.items()]
    req = {"method": "JOB", "target": f"/{name}", "headers": headers, "body": {"text": text or ""}}
    trace, parent = (o.trace, o.id) if (o := _op.current()) else (secrets.token_hex(16), None)
    replay = mode == "replay"
    skip: str | None = None
    if replay and os.environ.get("REPROIT_REPLAY_JOB") == name and _replay_claim.acquire(False):
        op_id = _op.valid_id(os.environ.get("REPROIT_REPLAY_OP"))
    elif mode == "record":
        op_id = secrets.token_hex(8)
        if text is None:
            skip = _op.UNREADABLE
        elif not _fits(text, metadata):
            skip = _op.TOO_LARGE
        if skip and o:
            return None, payload  # The op around the job keeps its calls.
    else:
        return None, payload
    try:
        if op_id is None:
            raise ValueError("REPROIT_REPLAY_OP is not a valid op ID")
        frame = _op.start_frame(op_id, req, trace, parent)
        start = client.request(_op.skip_frame(op_id, f"/{name}", skip) if skip else frame)
        reply = start.result(REPLAY_START_TIMEOUT_S if replay else RECORD_START_TIMEOUT_S)
        if replay:  # The recorded payload and metadata replace the given ones.
            payload = decode(json.loads(reply["payload"]["text"]))
            metadata = {str(k): str(v) for k, v in reply.get("metadata", [])}
        if replay or reply.get("t") == "ok":
            op = _op.Op(op_id, reply["ticks"] if replay else None, trace)
            op.metadata = dict(metadata)
            op.wants_result = replay or reply.get("capture_response") is True
            return _Run(client, op), payload
    except (OSError, TimeoutError, ValueError, TypeError, KeyError, AttributeError) as err:
        if replay:  # Fail closed: a replayed job without its ticks must not run as if recorded.
            line = f"reproit: replay of job {name!r} failed: {NO_REPLAY_DATA}"
            raise RuntimeError(f"{line} ({err!r})") from err
    return None, payload


async def _begin_async(
    name: str,
    payload: Any,
    metadata: Mapping[str, str],
    decode: Callable[[Any], Any] = _same,
) -> tuple[_Run | None, Any]:
    """`_begin` in a worker thread. A cancel does not stop the thread, so whichever comes last,
    the start or the cancel, ends the op. Else the engine keeps it in flight for good."""
    lock = threading.Lock()
    started: _Run | None = None
    cancelled: BaseException | None = None

    def begin() -> tuple[_Run | None, Any]:
        nonlocal started
        begun = _begin(name, payload, metadata, decode)
        with lock:
            started = begun[0]
            if cancelled is not None:
                _end_cancelled(started, cancelled)
        return begun

    try:
        return await asyncio.to_thread(begin)
    except asyncio.CancelledError as exc:
        with lock:
            cancelled = exc
            _end_cancelled(started, exc)
        raise


def _end_cancelled(run: _Run | None, exc: BaseException) -> None:
    if run is not None:
        run.client.notify(run.op.end_frame(500, error_identity(exc)))


def _fits(text: str, metadata: Mapping[str, str]) -> bool:
    """The payload and the metadata share the size limit of one body."""
    size = len(text.encode()) + sum(len(k.encode()) + len(v.encode()) for k, v in metadata.items())
    return size <= _op.MAX_BODY_BYTES


def _no_result(result: object) -> None:
    pass


@contextlib.contextmanager
def _in_op(run: _Run | None) -> Iterator[Callable[[object], None]]:
    """Run the body as the op. Yields the function that takes the return value of the handler."""
    if run is None:
        yield _no_result
        return
    client, op = run
    token, status, error = _op.context.set(op), 200, None
    try:
        yield op.set_result
    except BaseException as exc:
        status, error = 500, error_identity(exc)
        raise
    finally:
        _op.context.reset(token)
        _finish(client, op.end_frame(status, error), op.replay)


def _finish(client: Client, frame: dict[str, Any], replay: bool) -> None:
    if not replay:
        client.notify(frame)
        return
    # Wait for the answer: a replayed process can exit right after the job.
    with contextlib.suppress(OSError, TimeoutError):
        client.request(frame).result(REPLAY_START_TIMEOUT_S)


def run_op[T](name: str, payload: Any, fn: Callable[[Any], T]) -> T:
    """Run `fn(payload)` as a job op. Returns what `fn` returns and raises what it raises."""
    run, payload = _begin(name, payload, {})
    with _in_op(run) as done:
        done(result := fn(payload))
        return result


async def run_op_async[T](name: str, payload: Any, fn: Callable[[Any], Awaitable[T]]) -> T:
    """`run_op` for a coroutine function. The control round trip runs in a worker thread."""
    run, payload = await _begin_async(name, payload, {})
    with _in_op(run) as done:
        done(result := await fn(payload))
        return result
