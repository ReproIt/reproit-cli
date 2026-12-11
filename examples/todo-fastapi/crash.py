"""Test-only routes that end the process, for the crash acceptance test
(examples/crash.sh). main.py adds them only when EXAMPLE_CRASH_ROUTES is set.
Each has a `# CRASH` line that the test edits to fix it."""

import asyncio
import ctypes
import os
import threading

from fastapi import FastAPI

# Memory the /crash/memory route holds: more than the container limit.
ALLOCATION_BYTES = 512 * 1024 * 1024
CHUNK_BYTES = 8 * 1024 * 1024
# Never set: each wait of the /crash/memory route only pauses.
PAUSE = threading.Event()


def add_crash_routes(app: FastAPI) -> None:
    _fail_fast()

    @app.get("/crash/exception")
    async def exception():
        worker = threading.Thread(target=_rebuild_index)
        worker.start()
        worker.join()
        return "ok"

    @app.get("/crash/segfault")
    async def segfault():
        # A read of address zero ends the process with SIGSEGV.
        ctypes.string_at(0)  # CRASH segfault
        return "ok"

    @app.get("/crash/memory")
    async def memory():
        total = ALLOCATION_BYTES  # CRASH memory
        held = []
        while len(held) * CHUNK_BYTES < total:
            # Filled with ones, so every page is really used.
            held.append(b"\x01" * CHUNK_BYTES)
            # Slow growth, so the SDK can see the memory pressure: the last
            # 10% of the limit takes more than one poll of 50 ms. The pause
            # is not an input, so it is not the hooked `time.sleep`.
            PAUSE.wait(0.02)
        return f"held {len(held) * CHUNK_BYTES} bytes"

    @app.get("/crash/slow")
    async def slow():
        await asyncio.sleep(30)
        return "ok"


def _fail_fast() -> None:
    """An exception in a worker thread ends the process, as in a service
    that fails fast. The hook that was there runs first, so the SDK writes
    the error to its journal before the exit."""
    previous = threading.excepthook

    def hook(args) -> None:
        previous(args)
        os._exit(1)

    threading.excepthook = hook


def _rebuild_index() -> None:
    """The work of /crash/exception, in its own thread."""
    raise RuntimeError("fatal exception in /crash/exception")  # CRASH exception
