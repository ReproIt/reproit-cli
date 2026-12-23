"""Named job handlers, and the replay of one of them without a queue."""

import asyncio
import contextlib
import contextvars
import functools
import inspect
import os
import sys
import traceback
from collections.abc import Callable, Coroutine, Mapping
from concurrent.futures import ThreadPoolExecutor
from typing import Any, NamedTuple, NoReturn, cast

from . import _job, _op
from ._asgi import NO_REPLAY_DATA

Metadata = Callable[[], Mapping[str, object]]


class _Handler(NamedTuple):
    fn: Callable[..., Any]
    is_async: bool


_handlers: dict[str, _Handler] = {}  # The last registration of a name wins.


def job[**P, R](
    name: str, metadata: Metadata | None = None
) -> Callable[[Callable[P, R]], Callable[P, R]]:
    """Decorator form of `wrap_job`."""
    return lambda fn: wrap_job(name, fn, metadata)


def wrap_job[**P, R](
    name: str, fn: Callable[P, R], metadata: Metadata | None = None
) -> Callable[P, R]:
    """Register `fn` as the job `name` and return it wrapped: each call runs as a job op that
    records the arguments. `metadata` is called when a recorded job starts."""
    if not _op.valid_value_name(name):
        raise ValueError(f"reproit: invalid job name {name!r}")
    call = cast("Callable[..., Any]", fn)
    is_async = inspect.iscoroutinefunction(fn)
    _handlers[name] = _Handler(call, is_async)

    if not is_async:

        @functools.wraps(fn)
        def wrapper(*args: P.args, **kwargs: P.kwargs) -> Any:
            payload = {"args": list(args), "kwargs": kwargs}
            run, call_with = _job._begin(name, payload, _collect(metadata), _call_args)
            with _job._in_op(run) as done:
                done(result := call(*call_with["args"], **call_with["kwargs"]))
                return result

        return cast("Callable[P, R]", wrapper)

    @functools.wraps(fn)
    async def async_wrapper(*args: P.args, **kwargs: P.kwargs) -> Any:
        payload = {"args": list(args), "kwargs": kwargs}
        # Metadata is read here, not in the worker thread: queue libraries keep it per thread.
        extra = _collect(metadata)
        run, call_with = await _job._begin_async(name, payload, extra, _call_args)
        with _job._in_op(run) as done:
            done(result := await call(*call_with["args"], **call_with["kwargs"]))
            return result

    return cast("Callable[P, R]", async_wrapper)


def _call_args(payload: Any) -> Any:
    """A recorded payload of a registered job. Another shape comes from `run_op`."""
    if not isinstance(payload["args"], list) or not isinstance(payload["kwargs"], dict):
        raise ValueError("the recorded payload is not the arguments of a job")
    return payload


def _collect(metadata: Metadata | None) -> dict[str, str]:
    """The metadata of a job that starts in record mode. A failure gives none (fail open)."""
    from . import get_client

    if metadata is None or get_client() is None or os.environ.get("REPROIT_MODE") == "replay":
        return {}
    try:
        found = {str(k): str(v) for k, v in metadata().items()}
        for text in [*found, *found.values()]:
            text.encode()  # A lone surrogate cannot be sent.
    except Exception:
        return {}
    return found


def job_metadata() -> dict[str, str]:
    """The metadata of the current job op, recorded values in replay. `{}` outside a job."""
    op = _op.current()
    return dict(op.metadata) if op else {}


def replay_jobs() -> None:
    """Call it once, after the jobs are registered and before the queue consumer starts. In a
    job replay it runs the recorded job and exits. Otherwise it does nothing."""
    name = os.environ.get("REPROIT_REPLAY_JOB", "")
    handler = _handlers.get(name)
    replay = os.environ.get("REPROIT_MODE") == "replay" and os.environ.get("REPROIT_CONTROL")
    if handler is None or not replay or _job._replay_claim.locked():
        return
    try:
        run, payload = _job._begin(name, {"args": [], "kwargs": {}}, {}, _call_args)
        if run is None:
            raise RuntimeError(f"reproit: replay of job {name!r} failed: {NO_REPLAY_DATA}")
    except RuntimeError as err:
        print(err, file=sys.stderr)
        _exit(1)
    # The engine has the outcome of a failed job, so the process still ends with 0. Any
    # exception counts, because the framework around this import catches SystemExit.
    try:
        with _job._in_op(run) as done:
            result = handler.fn(*payload["args"], **payload["kwargs"])
            done(_wait(result) if handler.is_async else result)
    except BaseException:
        traceback.print_exc()
    _exit(0)


def _wait(coroutine: Coroutine[Any, Any, Any]) -> Any:
    """Run a coroutine to its end, also when the caller already runs an event loop."""
    try:
        asyncio.get_running_loop()
    except RuntimeError:
        return asyncio.run(coroutine)
    context = contextvars.copy_context()  # The op must be visible in the other thread.
    with ThreadPoolExecutor(1) as pool:
        return pool.submit(context.run, asyncio.run, coroutine).result()


def _exit(code: int) -> NoReturn:
    """End the process without `SystemExit`, which an importing framework can catch."""
    for stream in (sys.stdout, sys.stderr):
        with contextlib.suppress(Exception):
            stream.flush()
    os._exit(code)
