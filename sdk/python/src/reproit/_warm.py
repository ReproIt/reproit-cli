"""One forked child for each replayed request, when one app process replays many captures.

`reproit check --warm` starts the app once. The process never runs a request itself: each one runs
in a child that starts in the state of the process right after its start. So no request sees a
cache, a global, or a connection that another one left. The process waits for its child without
running anything, because both hold the same sockets."""

from __future__ import annotations

import asyncio
import contextlib
import gc
import marshal
import os
import queue
import selectors
import signal
import socket
import sys
import threading
import traceback
import warnings
from collections.abc import Awaitable, Callable
from concurrent.futures import ThreadPoolExecutor
from typing import Any

from ._hooks import HEADER

_READ_BYTES = 1024 * 1024
# What a fork takes over from `asyncio.SelectorEventLoop`. Other loops, such as uvloop, run the
# request in the process, and `reproit` then checks that it made each recorded call.
_LOOP_PARTS = ("_selector", "_close_self_pipe", "_make_self_pipe")

_executors: list[ThreadPoolExecutor] | None = None
_kept: list[Any] = []


class ChildError(Exception):
    """The app raised in the child, which told the engine why. The server answers as it would."""


def wanted(request: dict[str, Any]) -> bool:
    """True for a replayed request of a process that serves many."""
    return (
        os.environ.get("REPROIT_WARM") == "1"
        and hasattr(os, "fork")
        and any(name.lower() == HEADER for name, _ in request["headers"])
    )


def can_fork_loop() -> bool:
    loop = asyncio.get_running_loop()
    return all(hasattr(loop, part) for part in _LOOP_PARTS)


def _find_executors() -> list[ThreadPoolExecutor]:
    """The thread pools from the start of the app. The process runs no request, so it gets no more
    of them, and one search is enough."""
    global _executors
    if _executors is None:
        _executors = [o for o in gc.get_objects() if isinstance(o, ThreadPoolExecutor)]
    return _executors


def _fork() -> int:
    _find_executors()
    with warnings.catch_warnings():
        # Python warns of other threads. A child that hangs on a lock of one runs cold instead.
        warnings.simplefilter("ignore", DeprecationWarning)
        return os.fork()


def _forget_threads() -> None:
    """The child has the pools of the process but not their threads. A pool that counts on an idle
    thread would never run its next task."""
    for pool in _find_executors():
        state: Any = pool
        state._threads = set()
        state._idle_semaphore = threading.Semaphore(0)
        state._work_queue = queue.SimpleQueue()


def _report(write: int, result: Any) -> None:
    data = memoryview(marshal.dumps(result))
    while data:
        data = data[os.write(write, data) :]


def _result(read: int, pid: int) -> Any:
    """What the child reported. None when it ended without a report."""
    pieces = []
    try:
        while piece := os.read(read, _READ_BYTES):
            pieces.append(piece)
    finally:
        os.close(read)
        with contextlib.suppress(ProcessLookupError):
            os.kill(pid, signal.SIGKILL)  # Ends it also when something broke the read.
        with contextlib.suppress(ChildProcessError):  # The app can reap children itself.
            os.waitpid(pid, 0)
    return marshal.loads(b"".join(pieces)) if pieces else None


def run(work: Callable[[], Any]) -> Any:
    """What `work` returns in a child."""
    read, write = os.pipe()
    if not (pid := _fork()):
        try:
            os.close(read)
            _forget_threads()
            _report(write, [work()])
        except BaseException:
            traceback.print_exc()
        finally:
            os._exit(0)
    os.close(write)
    if (result := _result(read, pid)) is None:
        raise ChildError("the app raised in the child that replays this request")
    return result[0]


async def run_async(work: Callable[[], Awaitable[Any]], port: int | None) -> Any:
    """What `work` returns in a child, which goes on with the running loop. `port` is the one that
    the server listens on."""
    loop, task = asyncio.get_running_loop(), asyncio.current_task()
    read, write = os.pipe()
    if not (pid := _fork()):
        try:
            os.close(read)
            _forget_threads()
            _take_over(loop, task, port)
            _report(write, [await work()])
        except BaseException:
            traceback.print_exc()
        finally:
            os._exit(0)
    os.close(write)
    if (result := _result(read, pid)) is None:
        raise ChildError("the app raised in the child that replays this request")
    return result[0]


def _take_over(loop: Any, task: asyncio.Task[Any] | None, port: int | None) -> None:
    """Gives the child a poll set and a wakeup pipe of its own. The poll set of the process is
    shared on Linux and missing on macOS."""
    old, loop._selector = loop._selector, selectors.DefaultSelector()
    _kept.append(old)  # Its end would close a descriptor number that the child uses again.
    for key in list(old.get_map().values()):
        if not _is_server_socket(key.fd, port):
            loop._selector.register(key.fileobj, key.events, key.data)
    loop._close_self_pipe()
    loop._make_self_pipe()
    asyncio.set_event_loop(loop)
    asyncio._set_running_loop(loop)  # Python clears it in each child.
    if task is not None and asyncio.current_task() is None:  # Python 3.14 clears this one too.
        asyncio._enter_task(loop, task)
    if (anyio := sys.modules.get("anyio._backends._asyncio")) is not None:
        with contextlib.suppress(AttributeError, LookupError):  # No thread pool in this loop yet.
            anyio._threadpool_idle_workers.get().clear()


def _is_server_socket(fd: int, port: int | None) -> bool:
    """True for the listener and the client connections, which only the process reads."""
    try:
        with socket.socket(fileno=os.dup(fd)) as sock:
            name = sock.getsockname()
    except OSError:
        return False  # A pipe, for example.
    return isinstance(name, tuple) and name[1] == port
