"""The operation context and the deterministic sources that read it.

The real functions are captured at import time, so the shim itself never reads a patched source.
"""

from __future__ import annotations

import base64
import contextlib
import contextvars
import itertools
import json
import os
import random
import re
import time
import unicodedata
import uuid
from collections.abc import Callable
from typing import Any

real_time = time.time
real_uuid4 = uuid.uuid4
real_uuid7 = getattr(uuid, "uuid7", None)  # Python 3.14 and later.

TRACE_HEADER = "x-reproit-trace"
PARENT_HEADER = "x-reproit-parent"
_ID = re.compile(r"[A-Za-z0-9_-]{1,64}")
MAX_BODY_BYTES = 4 * 1024 * 1024
TOO_LARGE, UNREADABLE = "too_large", "unreadable"  # The reasons of a `skip` frame.
MAX_VALUE_NAME_BYTES = 256  # The engine refuses a capture with a longer name.
MAX_RANDOM_BYTES = 4096  # A longer request for random bytes is not recorded.
# The random bytes of one op. The engine refuses a frame over 8 MiB, and hex takes two characters.
MAX_OP_RANDOM_BYTES = 1024 * 1024
RESERVED_PREFIX = "reproit:"  # Names in `values` that only the SDK writes.
# Tells replay that the clock list holds no reads of loggers, DB drivers, or pools.
CLOCK_MARKER = "reproit:clock"


def body_of(data: bytes | bytearray) -> dict[str, str]:
    try:
        return {"text": data.decode("utf-8")}
    except UnicodeDecodeError:
        return {"b64": base64.b64encode(data).decode("ascii")}


def body_bytes(body: dict[str, str]) -> bytes:
    return body["text"].encode() if "text" in body else base64.b64decode(body["b64"])


MAX_VALUE_DEPTH = 100  # The engine refuses JSON that is nested deeper than 127, frame included.
_LONG_INT = re.compile(r"[0-9]{19}")


def _exact_int(digits: str) -> int:
    value = int(digits)
    if not -(2**63) <= value < 2**64:
        raise ValueError("the engine would round this integer or refuse it")
    return value


def _is_shallow(value: Any) -> bool:
    level = [value]
    for _ in range(MAX_VALUE_DEPTH):
        inner = [v.values() if isinstance(v, dict) else v for v in level]
        level = [v for each in inner for v in each if isinstance(v, (dict, list))]
        if not level:
            return True
    return False


def snapshot(value: object) -> Any:
    """A JSON copy of a host value, made at once so that later changes do not reach the capture.
    None when the value has no JSON form that the engine keeps exactly. Never raises: the value
    can hold any code of the host, and the host must get its value also when that code fails."""
    try:
        text = json.dumps(value, allow_nan=False, ensure_ascii=False)
        text = text.encode("utf-8", "replace").decode()  # A lone surrogate has no UTF-8 form.
        copied = json.loads(text, parse_int=_exact_int if _LONG_INT.search(text) else None)
        nested = isinstance(copied, (dict, list))
        return copied if not nested or _is_shallow(copied) else None
    except Exception:
        return None


def text_of(value: object) -> str:
    """`str(value)`, also for an exception or a reason whose own `__str__` fails."""
    try:
        return str(value)
    except Exception:
        return f"<{type(value).__name__} with a broken __str__>"


class AuthReplayError(Exception):
    """Replay has no recorded successful auth verification for this call."""


context: contextvars.ContextVar[Op | None] = contextvars.ContextVar("reproit_op", default=None)


class Op:
    """One inbound request or job. Record mode collects ticks, replay mode serves them in order.

    It has no lock. A finalizer or a signal handler can read the clock at any point, on the thread
    that is inside one of these methods, and would wait for that lock forever. Each shared step is
    instead one call that is atomic across threads: `list.append`, `dict.setdefault`, `next`."""

    tagging = True  # A proxy reads and strips the op tags on outbound calls.

    def __init__(self, op_id: str, replay: dict[str, Any] | None, trace: str) -> None:
        self.id, self.trace = op_id, trace
        self.reason: str | None = None
        # The exception that the framework itself turned into a response.
        self.unhandled: dict[str, Any] | None = None
        self.replay = replay is not None
        src = replay or {}
        self.ticks: dict[str, Any] = {
            "clock": [float(v) for v in src.get("clock", [])],
            "rand": [float(v) for v in src.get("rand", [])],
            "uuid": [str(uuid.UUID(v)) for v in src.get("uuid", [])],
            "env": dict(src.get("env", {})),
            "auth": list(src.get("auth", [])),
        }
        self._pos = {kind: itertools.count() for kind in ("clock", "rand", "uuid", "auth")}
        # Kept apart from `ticks` so that an op without reads sends no `values` key.
        self.values: dict[str, list[Any]] = {}
        recorded = src.get("values", {})
        self._replay_values: dict[str, list[Any]] = {
            name: list(vals) for name, vals in recorded.items() if isinstance(vals, list)
        }
        self._value_pos: dict[str, itertools.count[int]] = {}
        # An older SDK recorded the clock reads of drivers and of `uuid7`, so its captures have
        # no marker and replay must serve those reads again.
        self.old_clock = self.replay and bool(self.ticks["clock"]) and CLOCK_MARKER not in recorded
        self._byte_prngs: dict[int, random.Random] = {}
        # Below zero, no more random bytes are recorded, so that no queue gets a gap.
        self._random_left = MAX_OP_RANDOM_BYTES
        # The response body, only when the engine wants it. None again once it passes the cap.
        self.resp: bytearray | None = None
        self.resp_headers: list[list[str]] = []
        self.metadata: dict[str, str] = {}  # What the queue says about a job.
        self.wants_result = False
        self._prng_cache: random.Random | None = None
        self._prngs: list[random.Random] = []

    @property
    def _prng(self) -> random.Random:
        """Seeded by the op id, so replays agree with each other. Built on first use, because
        seeding costs several microseconds and most ops never run out of recorded values."""
        if self._prng_cache is None:
            self._prngs.append(random.Random(self.id))
            self._prng_cache = self._prngs[0]  # Threads that race here share the first one.
        return self._prng_cache

    def _next(self, kind: str, real: Callable[[], Any], fallback: Callable[[], Any]) -> Any:
        values: list[Any] = self.ticks[kind]
        if not self.replay:
            values.append(value := real())
            return value
        at = next(self._pos[kind])
        return values[at] if at < len(values) else fallback()

    def now_ms(self) -> float:
        clock: list[float] = self.ticks["clock"]
        real: Callable[[], float] = lambda: real_time() * 1000.0  # noqa: E731
        # An exhausted list repeats its last value. An empty one has nothing to repeat.
        return float(self._next("clock", real, lambda: clock[-1] if clock else real()))

    def next_rand(self, real: float) -> float:
        return float(self._next("rand", lambda: real, lambda: self._prng.random()))

    def next_uuid(self) -> uuid.UUID:
        def seeded() -> str:
            return str(uuid.UUID(int=self._prng.getrandbits(128), version=4))

        return uuid.UUID(self._next("uuid", lambda: str(real_uuid4()), seeded))

    def next_uuid7(self, real: Callable[[], uuid.UUID]) -> uuid.UUID:
        if self.old_clock:
            return real()

        def read() -> str:
            # `uuid7` reads `time.time_ns`, which must not add a tick to this op.
            token = context.set(None)
            try:
                return str(real())
            finally:
                context.reset(token)

        def seeded() -> str:
            return str(uuid.UUID(int=self._prng.getrandbits(128), version=7))

        return uuid.UUID(self._next("uuid", read, seeded))

    def random_bytes(self, n: int, real: Callable[[int], bytes]) -> bytes:
        """`n` random bytes. Record gives the bytes of `real` and keeps a copy. Each size has its
        own queue, so a request of another size never shifts it."""
        name = f"{RESERVED_PREFIX}random/{n}"
        if not self.replay:
            value = real(n)
            self._random_left -= n
            if self._random_left >= 0:
                self.values.setdefault(name, []).append(value.hex())
            return value
        recorded = self._replay_values.get(name, [])
        at = next(self._value_pos.setdefault(name, itertools.count()))
        entry = recorded[at] if at < len(recorded) else None
        # Redaction can replace an entry with a placeholder.
        if isinstance(entry, str) and len(entry) == 2 * n:
            with contextlib.suppress(ValueError):
                if len(raw := bytes.fromhex(entry)) == n:
                    return raw
        if (prng := self._byte_prngs.get(n)) is None:
            prng = self._byte_prngs.setdefault(n, random.Random(f"{self.id}/{n}"))
        return prng.randbytes(n)

    def read_env(self, name: str) -> str | None:
        env: dict[str, str | None] = self.ticks["env"]
        if self.replay and name in env:
            return env[name]
        value = os.environ.get(name)
        return env.setdefault(name, value) if not self.replay else value

    def verify_auth[T](self, token: str, verify: Callable[[str], T]) -> T:
        auth: list[Any] = self.ticks["auth"]
        if not self.replay:
            try:
                claims = verify(token)
            except Exception:
                auth.append(None)
                raise
            auth.append(snapshot(claims))
            return claims
        # Replay never verifies: the recorded token is long expired.
        if (at := next(self._pos["auth"])) >= len(auth):
            raise AuthReplayError("no recorded auth verification is left")
        if (recorded := auth[at]) is None:
            raise AuthReplayError("the recorded auth verification failed")
        return recorded  # type: ignore[no-any-return]

    def record_value[T](self, name: str, fn: Callable[[], T]) -> T:
        # A bad name would make the engine drop the whole capture. A reserved one is the SDK's.
        if not valid_value_name(name) or name.startswith(RESERVED_PREFIX):
            return fn()
        if not self.replay:
            result = fn()
            stored = snapshot(result)  # A null keeps the later reads of this name in order.
            self.values.setdefault(name, []).append(stored)
            return result
        recorded = self._replay_values.get(name, [])
        at = next(self._value_pos.setdefault(name, itertools.count()))
        return recorded[at] if at < len(recorded) else fn()

    def add_resp(self, chunk: bytes) -> None:
        if self.resp is not None:
            try:
                self.resp += chunk
            except TypeError:  # Not bytes. The server gives the app its own error for it.
                self.resp = None
                return
            if len(self.resp) > MAX_BODY_BYTES:
                self.resp = None  # Never send a cut body.

    def set_result(self, result: object) -> None:
        """Keep the return value of a job as its response. One that is not JSON or is too
        large is left out, and the job does not fail."""
        if not self.wants_result:
            return
        try:
            body = json.dumps(result, allow_nan=False).encode()
        except Exception:  # The result can hold any code of the host.
            return
        if len(body) <= MAX_BODY_BYTES:
            self.resp = bytearray(body)

    def sent_ticks(self) -> dict[str, Any]:
        """The ticks of a record op, as they are sent."""
        # Copies, because a thread that outlives the op can still read the clock.
        ticks: dict[str, Any] = {k: v.copy() for k, v in self.ticks.items()}
        values = {k: v.copy() for k, v in self.values.copy().items() if v}
        if ticks["clock"]:
            values[CLOCK_MARKER] = ["app"]
        if values:
            ticks["values"] = values
        return ticks

    def end_frame(self, status: int, error: dict[str, Any] | None) -> dict[str, Any]:
        reason = {} if self.reason is None else {"capture_reason": self.reason}
        if not isinstance(status, int) or not 0 <= status <= 0xFFFF:
            status = 500  # The engine refuses the frame, and the op would stay open.
        if error is None and status >= 500:
            error = self.unhandled
        outcome: dict[str, Any] = {"status": status, "error": error, **reason}
        if self.resp is not None:
            body = body_of(self.resp)
            outcome["response"] = {"status": status, "headers": self.resp_headers, "body": body}
        ticks = {} if self.replay else self.sent_ticks()
        return {"t": "end", "op": self.id, "outcome": outcome, "ticks": ticks}


def valid_id(value: str | None) -> str | None:
    return value if value and _ID.fullmatch(value) else None


def start_frame(op_id: str, req: dict[str, Any], trace: str, parent: str | None) -> dict[str, Any]:
    frame = {"t": "start", "op": op_id, "req": req, "trace": trace}
    return {**frame, "parent": parent} if parent else frame


def skip_frame(op_id: str, target: str, reason: str) -> dict[str, Any]:
    """Opens an op for a request or job that cannot be recorded. The engine keeps its calls out of
    the other ops in flight and writes no capture. `reason` is TOO_LARGE or UNREADABLE."""
    return {"t": "skip", "op": op_id, "target": target, "reason": reason}


def abandoned_frame(op_id: str) -> dict[str, Any]:
    """Ends an op whose `start` got no reply in time. The engine can still open it later, and an
    op that stays open makes the calls of others ambiguous. A 499 writes no capture."""
    return {"t": "end", "op": op_id, "outcome": {"status": 499, "error": None}, "ticks": {}}


def capture_now(reason: str) -> None:
    """Inside an op, make it a capture even when it succeeds. The first reason wins."""
    if (op := context.get()) is not None and op.reason is None:
        op.reason = text_of(reason)[:1000]  # The contract caps a reason at 1,000 chars.


def assert_invariant(condition: object, reason: str) -> None:
    """A production-safe assertion: a falsy condition calls capture_now(reason). It never raises."""
    if not condition:
        capture_now(reason)


def unreachable(reason: str) -> None:
    """Mark a code path that must not run: it calls capture_now(reason). It never raises."""
    capture_now(reason)


def current() -> Op | None:
    return context.get()


def env(name: str, default: str | None = None) -> str | None:
    """Read an environment variable. Inside an op the value is recorded or replayed."""
    op = context.get()
    value = op.read_env(name) if op else os.environ.get(name)
    return default if value is None else value


def tag_sql(sql: str) -> str:
    """Prefix SQL with the op comment so the Postgres proxy can attribute the query."""
    op = context.get()
    # A query that has the tag already (a manual call, then an auto-tagger) is not tagged again.
    tag = op is not None and op.tagging and not sql.startswith("/*reproit:")
    return f"/*reproit:{op.id}*/ {sql}" if op and tag else sql


def verify_auth[T](token: str, verify: Callable[[str], T]) -> T:
    """Verify a token. Inside an op the claims (never the token) are recorded or replayed."""
    op = context.get()
    return op.verify_auth(token, verify) if op else verify(token)


def valid_value_name(name: object) -> bool:
    """The name limit of the contract: 1 to 256 UTF-8 bytes and no control character."""
    if not isinstance(name, str) or not name:
        return False
    if any(unicodedata.category(c) == "Cc" for c in name):
        return False
    try:
        return len(name.encode()) <= MAX_VALUE_NAME_BYTES
    except UnicodeEncodeError:
        return False  # A lone surrogate cannot be sent as UTF-8.


def record_value[T](name: str, fn: Callable[[], T]) -> T:
    """Read in-memory state. Inside an op the result is recorded or replayed."""
    op = context.get()
    return op.record_value(name, fn) if op else fn()
