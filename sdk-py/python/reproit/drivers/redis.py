"""redis-py: the sync client, `redis.asyncio`, and their pipelines.

Each command is a `cache` call with its name and its arguments, as in the
Node.js adapter. The recorded result is the reply that the connection read,
before the client's response callback, so replay runs the client's own code
on it and the app gets the library's own types. Text is a JSON string, and
the client makes it `bytes` again when it does not decode responses.

A unit is the library code that sends commands and reads their replies:
one command (`_send_command_parse_response`), a pipeline
(`_execute_pipeline`), or a transaction (`_execute_transaction`). In record
mode and in seeded replay the unit runs live and each read is kept. In
strict replay nothing connects: the unit runs on its connection with the
recorded replies in place of the socket, so retries, errors, and callbacks
are the library's.

Taking a connection from the pool, the handshake, health checks, and the
client's own clock reads are driver work (decision 251). In seeded replay
every pool connects to the bridge of the seeded Redis (decision 338).
"""

from __future__ import annotations

import base64
import collections
import contextlib
import contextvars
import importlib
import inspect
import math
import os
import sys

from .. import _mode, hook

LIBRARIES = ("redis",)

# Replies read in a live unit, as `(json, None)` or `(None, error)`.
_CAPTURE: contextvars.ContextVar[list | None] = contextvars.ContextVar(
    "reproit_redis_capture", default=None
)
# Strict replay: the recorded replies of the unit that runs, in read order.
_CANNED: contextvars.ContextVar[collections.deque | None] = contextvars.ContextVar(
    "reproit_redis_canned", default=None
)
# True inside a client call that the app made: its units are recorded.
_APP: contextvars.ContextVar[bool] = contextvars.ContextVar("reproit_redis_app", default=False)

_TAGS = ("$bytes", "$bigint", "$float", "$set", "$map", "$error")
_INT64 = 2**63
_QUEUED = "QUEUED"
_STATE = {"strict": False}


class _Replayed:
    """A recorded reply in strict replay, before the unit reads it."""

    __slots__ = ("value",)

    def __init__(self, value) -> None:
        self.value = value


# Calls -----------------------------------------------------------------------


def _text(value):
    """An argument as the call holds it: text, or `$bytes` when not UTF-8."""
    if isinstance(value, str):
        return value
    if isinstance(value, (bytes, bytearray, memoryview)):
        data = bytes(value)
        try:
            return data.decode("utf-8")
        except UnicodeDecodeError:
            return {"$bytes": base64.b64encode(data).decode("ascii")}
    return repr(value) if isinstance(value, float) else str(value)


def _call(args) -> dict:
    """The call of one command. A name such as `CLIENT SETNAME` is two words
    on the wire, as the client packs it."""
    first = _text(args[0]) if args else ""
    words = first.split() if isinstance(first, str) else [str(first)]
    command = words[0].upper() if words else ""
    rest = [*words[1:], *(_text(arg) for arg in args[1:])]
    return {"kind": "cache", "call": {"command": command, "args": rest}}


# Replies ---------------------------------------------------------------------


def _error_json(error: BaseException) -> dict:
    found = getattr(error, "_reproit_json", None)
    if isinstance(found, dict):
        return found
    kind = type(error)
    return {"name": kind.__name__, "module": kind.__module__, "message": str(error)}


def _encode(value):
    """A reply in JSON. Raises TypeError for a type that no reply has."""
    if value is None or isinstance(value, (bool, str)):
        return value
    if isinstance(value, int):
        return value if -_INT64 <= value < _INT64 else {"$bigint": str(value)}
    if isinstance(value, float):
        return value if math.isfinite(value) else {"$float": repr(value)}
    if isinstance(value, (bytes, bytearray, memoryview)):
        return _text(value)
    if isinstance(value, (list, tuple)):
        return [_encode(item) for item in value]
    if isinstance(value, (set, frozenset)):
        return {"$set": [_encode(item) for item in value]}
    if isinstance(value, dict):
        keys = [_text(key) for key in value]
        found = _object(keys, [_encode(item) for item in value.values()])
        if found is not None:
            return found
        return {"$map": [[_encode(key), _encode(item)] for key, item in value.items()]}
    if isinstance(value, BaseException):
        return {"$error": _error_json(value)}
    raise TypeError(f"a redis reply of type {type(value).__name__}")


def _decode(value, text: bool):
    """The reply that the connection reads again. `text` is true when the
    client decodes responses."""
    if isinstance(value, str):
        return value if text else value.encode("utf-8")
    if isinstance(value, list):
        return [_decode(item, text) for item in value]
    if not isinstance(value, dict):
        return value
    if len(value) == 1:
        tag, inner = next(iter(value.items()))
        if tag == "$bytes":
            return base64.b64decode(inner)
        if tag == "$bigint":
            return int(inner)
        if tag == "$float":
            return float(inner)
        if tag == "$set":
            return {_decode(item, text) for item in inner}
        if tag == "$map":
            return {_decode(key, text): _decode(item, text) for key, item in inner}
        if tag == "$error":
            return _error_from(inner)
    return {_decode(key, text): _decode(item, text) for key, item in _fields(value)}


def _object(keys: list, values: list) -> dict | None:
    """A map with text keys as a JSON object, or None. JSON objects in a
    capture sort their keys, so `$keys` keeps another order, as for a
    MongoDB document. The redactor reads `$keys` as names, not data."""
    if not all(isinstance(key, str) for key in keys) or len(set(keys)) != len(keys):
        return None
    if "$keys" in keys or (len(keys) == 1 and keys[0] in _TAGS):
        return None
    found = dict(zip(keys, values, strict=True))
    if keys != sorted(keys):
        found["$keys"] = keys
    return found


def _fields(value: dict) -> list:
    """The fields of a recorded object in the order of `$keys`."""
    order = value.get("$keys")
    if not isinstance(order, list):
        return list(value.items())
    named = [key for key in order if isinstance(key, str) and key in value and key != "$keys"]
    rest = [key for key in value if key not in named and key != "$keys"]
    return [(key, value[key]) for key in named + rest]


def _error_class(module_name, name):
    module = sys.modules.get(module_name) if isinstance(module_name, str) else None
    ours = isinstance(module_name, str) and module_name.split(".")[0] in ("redis", "builtins")
    found = getattr(module, name, None) if ours and isinstance(name, str) else None
    return found if isinstance(found, type) and issubclass(found, BaseException) else None


def _error_from(recorded) -> BaseException:
    """The library's own error again, from its recorded name and message."""
    if not isinstance(recorded, dict):
        return hook.HookError(recorded)
    message = str(recorded.get("message", ""))
    kind = _error_class(recorded.get("module"), recorded.get("name"))
    try:
        error = kind(message) if kind is not None else hook.HookError(recorded)
    except Exception:  # noqa: BLE001 - an error type that takes other arguments
        error = _exceptions().ResponseError(message)
    with contextlib.suppress(AttributeError):
        error._reproit_json = recorded
    return error


def _exceptions():
    return importlib.import_module("redis.exceptions")


def _is_reply_error(error: BaseException) -> bool:
    return isinstance(error, _exceptions().ResponseError)


def _keep(value, read: list) -> None:
    """Keeps one read of a live unit. A reply the adapter cannot store makes
    the capture incomplete, and the app still gets it (fail open)."""
    try:
        read.append((_encode(value), None))
    except Exception as error:  # noqa: BLE001 - the app's reply is not changed
        hook.mark_incomplete(f"a redis reply was not recorded: {error}")
        read.append((None, None))


def _kept_error(error: BaseException, read: list) -> None:
    snapshot = _error_json(error)
    with contextlib.suppress(AttributeError):
        error._reproit_json = snapshot
    read.append((None, error))


def _hash_object(entry, call: dict):
    """An HGETALL reply as an object, as the Node.js adapter stores it, so
    masking reads field names and seeded replay writes the hash."""
    value, error = entry
    if error is not None or call["call"]["command"] != "HGETALL" or not isinstance(value, list):
        return entry
    found = None if len(value) % 2 else _object(value[0::2], value[1::2])
    return entry if found is None else (found, None)


def _hash_list(value, command: str, conn):
    """An HGETALL object as a RESP2 connection reads it: field, value, ..."""
    resp3 = getattr(conn, "protocol", 2) in (3, "3")
    if command != "HGETALL" or resp3 or not isinstance(value, dict):
        return value
    if len(value) == 1 and next(iter(value)) in _TAGS:
        return value
    return [part for pair in _fields(value) for part in pair]


# Units -----------------------------------------------------------------------


class _Unit:
    """The calls of one unit and, once it ran live, what each one recorded."""

    def __init__(self, calls: list[dict], transaction: bool) -> None:
        self.calls = calls
        self.transaction = transaction
        self.ran = False
        self.value = None
        self.error: BaseException | None = None
        self.entries: list[tuple] = []

    def finish(self, reads: list, value, error: BaseException | None) -> None:
        """Keeps what the live run gave. The entries end at the first failure
        that is not a reply: replay raises it at the same read."""
        self.ran, self.value, self.error = True, value, error
        expected = len(self.calls)
        entries = self._transaction(reads) if self.transaction else list(reads[:expected])
        for index, (_, failed) in enumerate(entries):
            if failed is not None and not _is_reply_error(failed):
                entries = entries[: index + 1]
                break
        else:
            if len(entries) < expected and error is not None:
                # The unit failed before it read this reply, as a send that failed.
                entries.append((None, error))
            elif len(reads) != expected:
                hook.mark_incomplete(f"redis read {len(reads)} replies for {expected} commands")
        self.entries = [
            _hash_object(entry, call) for entry, call in zip(entries, self.calls, strict=False)
        ]

    def _transaction(self, reads: list) -> list:
        """MULTI, each command, and EXEC. A command records its reply from
        the EXEC list, so seeded replay seeds what a read returned. It
        records null when nothing ran, and its error when it was refused."""
        count = len(self.calls) - 2
        if len(reads) != count + 2:
            return [
                read if read[1] is not None or index == 0 else (None, None)
                for index, read in enumerate(reads)
            ]
        exec_value, exec_error = reads[-1]
        queued = reads[1:-1]
        if exec_error is None and isinstance(exec_value, list) and len(exec_value) == count:
            done = [_exec_item(item) for item in exec_value]
            return [reads[0], *done, (len(exec_value), None)]
        return [reads[0], *(q if q[1] is not None else (None, None) for q in queued), reads[-1]]

    def take(self, index: int):
        """What effect `index` records: `(json, None)`, or it raises."""
        if index >= len(self.entries):
            return None, None
        value, error = self.entries[index]
        if error is not None:
            raise error
        return value, None

    def result(self):
        if self.error is not None:
            raise self.error
        return self.value

    def replies(self, outcomes: list, conn) -> collections.deque:
        """Strict replay: what the connection reads, from the outcome of
        each recorded call (a `_Replayed` or an error)."""
        pairs = zip(outcomes, self.calls, strict=False)
        values = [_outcome_json(out, call, conn) for out, call in pairs]
        if not self.transaction:
            return collections.deque(values)
        count = len(self.calls) - 2
        executed = len(values) == count + 2 and isinstance(values[-1][0], int)
        reads = values[:1]
        for value, error in values[1 : count + 1]:
            reads.append((value, error) if error is not None and not executed else (_QUEUED, None))
        if executed:
            items = [v if e is None else {"$error": _error_json(e)} for v, e in values[1:-1]]
            reads.append((items, None))
        elif len(values) == count + 2:
            reads.append(values[-1])
        return collections.deque(reads)


def _exec_item(item):
    if isinstance(item, dict) and len(item) == 1 and "$error" in item:
        return None, _error_from(item["$error"])
    return item, None


def _outcome_json(outcome, call: dict, conn) -> tuple:
    if isinstance(outcome, BaseException):
        return None, outcome
    value = outcome.value if isinstance(outcome, _Replayed) else outcome
    return _hash_list(value, call["call"]["command"], conn), None


def _canned_read(conn, canned: collections.deque, disable_decoding: bool):
    if not canned:
        raise _exceptions().ConnectionError("reproit: the recording has no more redis replies")
    value, error = canned.popleft()
    if error is not None:
        raise error
    encoder = getattr(conn, "encoder", None)
    text = bool(getattr(encoder, "decode_responses", False)) and not disable_decoding
    reply = _decode(value, text)
    if isinstance(reply, _exceptions().ResponseError):
        raise reply
    return reply


def _app_call() -> bool:
    """True when this unit is the app's: inside a client call that the app
    made, or reached with hooks on."""
    return _APP.get() or not hook.passthrough()


def _effect_args(unit: _Unit, index: int):
    return (lambda: unit.calls[index]), _Replayed, _error_json, _error_from


def _settle(unit: _Unit, outcomes: list, index: int, error: Exception) -> bool:
    """Handles an error of effect `index`. Returns False to stop the unit."""
    if isinstance(error, hook.Diverged):
        raise error
    if unit.ran:
        # Any other error is a fault of the SDK after the live run: the app keeps its result.
        return index < len(unit.entries) and unit.entries[index][1] is error
    outcomes.append(error)
    return _is_reply_error(error)


def _drive_sync(unit: _Unit, run, conn):
    outcomes: list = []
    token = _mode.set_quiet(False)
    try:
        for index in range(len(unit.calls)):
            if unit.ran and index >= len(unit.entries):
                break
            call, replayed, error_of, error_from = _effect_args(unit, index)
            try:
                got = hook.effect_sync(
                    call,
                    lambda i=index: _live_sync(unit, i, run),
                    replayed,
                    error_of=error_of,
                    error_from=error_from,
                )
            except Exception as error:  # noqa: BLE001 - a recorded error of the unit
                if _settle(unit, outcomes, index, error):
                    continue
                break
            if not unit.ran:
                outcomes.append(got)
    finally:
        _mode.reset_quiet(token)
    if unit.ran:
        return unit.result()
    with hook.driver_work():
        return _canned_sync(unit.replies(outcomes, conn), run)


async def _drive_async(unit: _Unit, run, conn):
    outcomes: list = []
    token = _mode.set_quiet(False)
    try:
        for index in range(len(unit.calls)):
            if unit.ran and index >= len(unit.entries):
                break
            call, replayed, error_of, error_from = _effect_args(unit, index)
            try:
                got = await hook.effect(
                    call,
                    lambda i=index: _live_async(unit, i, run),
                    replayed,
                    error_of=error_of,
                    error_from=error_from,
                )
            except Exception as error:  # noqa: BLE001 - a recorded error of the unit
                if _settle(unit, outcomes, index, error):
                    continue
                break
            if not unit.ran:
                outcomes.append(got)
    finally:
        _mode.reset_quiet(token)
    if unit.ran:
        return unit.result()
    with hook.driver_work():
        return await _canned_async(unit.replies(outcomes, conn), run)


def _live_sync(unit: _Unit, index: int, run):
    if not unit.ran:
        reads: list = []
        tokens = _CAPTURE.set(reads), _APP.set(False)
        try:
            value, error = run(), None
        except Exception as raised:  # noqa: BLE001 - the app gets it after the record
            value, error = None, raised
        finally:
            _APP.reset(tokens[1])
            _CAPTURE.reset(tokens[0])
        unit.finish(reads, value, error)
    return unit.take(index)


async def _live_async(unit: _Unit, index: int, run):
    if not unit.ran:
        reads: list = []
        tokens = _CAPTURE.set(reads), _APP.set(False)
        try:
            value, error = await run(), None
        except Exception as raised:  # noqa: BLE001 - the app gets it after the record
            value, error = None, raised
        finally:
            _APP.reset(tokens[1])
            _CAPTURE.reset(tokens[0])
        unit.finish(reads, value, error)
    return unit.take(index)


def _canned_sync(replies: collections.deque, run):
    tokens = _CANNED.set(replies), _APP.set(False)
    try:
        return run()
    finally:
        _APP.reset(tokens[1])
        _CANNED.reset(tokens[0])


async def _canned_async(replies: collections.deque, run):
    tokens = _CANNED.set(replies), _APP.set(False)
    try:
        return await run()
    finally:
        _APP.reset(tokens[1])
        _CANNED.reset(tokens[0])


def _transaction_calls(commands, empty_response) -> list[dict]:
    sent = [args for args, options in commands if empty_response not in options]
    return [_call(("MULTI",)), *(_call(args) for args in sent), _call(("EXEC",))]


# Client hooks ----------------------------------------------------------------


def _unit_hooks(client, pipeline, empty_response, asynchronous: bool) -> None:
    """Records each unit of the client and its pipeline."""
    drive = _drive_async if asynchronous else _drive_sync
    real_single = client._send_command_parse_response
    real_pipeline = pipeline._execute_pipeline
    real_transaction = pipeline._execute_transaction

    def single(self, conn, command_name, *args, **options):
        if not _app_call():
            return real_single(self, conn, command_name, *args, **options)
        run = lambda: real_single(self, conn, command_name, *args, **options)  # noqa: E731
        return drive(_Unit([_call(args)], False), run, conn)

    def execute_pipeline(self, connection, commands, raise_on_error):
        if not _app_call():
            return real_pipeline(self, connection, commands, raise_on_error)
        unit = _Unit([_call(args) for args, _ in commands], False)
        return drive(
            unit, lambda: real_pipeline(self, connection, commands, raise_on_error), connection
        )

    def execute_transaction(self, connection, commands, raise_on_error):
        if not _app_call():
            return real_transaction(self, connection, commands, raise_on_error)
        unit = _Unit(_transaction_calls(commands, empty_response), True)
        return drive(
            unit, lambda: real_transaction(self, connection, commands, raise_on_error), connection
        )

    client._send_command_parse_response = single
    pipeline._execute_pipeline = execute_pipeline
    pipeline._execute_transaction = execute_transaction


def _driver_call(real, asynchronous: bool):
    """A client call of the app. The library's own work in it (the pool, its
    clock reads) is driver work, and each unit in it is recorded."""
    if asynchronous:

        async def call(self, *args, **kwargs):
            if hook.passthrough():
                return await real(self, *args, **kwargs)
            token = _APP.set(True)
            try:
                with hook.driver_work():
                    return await real(self, *args, **kwargs)
            finally:
                _APP.reset(token)

        return call

    def call_sync(self, *args, **kwargs):
        if hook.passthrough():
            return real(self, *args, **kwargs)
        token = _APP.set(True)
        try:
            with hook.driver_work():
                return real(self, *args, **kwargs)
        finally:
            _APP.reset(token)

    return call_sync


# Connection hooks ------------------------------------------------------------


def _read_hook(real, asynchronous: bool):
    def before(self, disable_decoding):
        """`(done, reply)`: the reply when it comes from the recording."""
        canned = _CANNED.get()
        if canned is not None:
            return True, _canned_read(self, canned, disable_decoding)
        if _STATE["strict"]:
            raise _exceptions().ConnectionError("reproit: this redis read is not recorded")
        if _CAPTURE.get() is None and not hook.passthrough():
            hook.mark_incomplete(
                "a redis read outside a command: pub/sub, MONITOR, and "
                "cluster clients are not recorded"
            )
        return False, None

    if asynchronous:

        async def read_response(self, disable_decoding=False, *args, **kwargs):
            done, reply = before(self, disable_decoding)
            if done:
                return reply
            read = _CAPTURE.get()
            if read is None:
                return await real(self, disable_decoding, *args, **kwargs)
            try:
                reply = await real(self, disable_decoding, *args, **kwargs)
            except Exception as error:
                _kept_error(error, read)
                raise
            _keep(reply, read)
            return reply

        return read_response

    def read_response_sync(self, disable_decoding=False, *args, **kwargs):
        done, reply = before(self, disable_decoding)
        if done:
            return reply
        read = _CAPTURE.get()
        if read is None:
            return real(self, disable_decoding, *args, **kwargs)
        try:
            reply = real(self, disable_decoding, *args, **kwargs)
        except Exception as error:
            _kept_error(error, read)
            raise
        _keep(reply, read)
        return reply

    return read_response_sync


def _own_work(real, asynchronous: bool, replayed):
    """A connect, handshake, or health check: driver work whose replies are
    not the app's. In strict replay it does not run and gives `replayed`."""
    if asynchronous:

        async def work(self, *args, **kwargs):
            if _STATE["strict"]:
                return replayed
            tokens = _CAPTURE.set(None), _CANNED.set(None)
            try:
                with hook.driver_work():
                    return await real(self, *args, **kwargs)
            finally:
                _CANNED.reset(tokens[1])
                _CAPTURE.reset(tokens[0])

        return work

    def work_sync(self, *args, **kwargs):
        if _STATE["strict"]:
            return replayed
        tokens = _CAPTURE.set(None), _CANNED.set(None)
        try:
            with hook.driver_work():
                return real(self, *args, **kwargs)
        finally:
            _CANNED.reset(tokens[1])
            _CAPTURE.reset(tokens[0])

    return work_sync


def _connection_hooks(base, asynchronous: bool) -> None:
    names = ["connect", "connect_check_health", "check_health", "send_packed_command"]
    for name in names:
        real = getattr(base, name, None)
        if real is not None:
            setattr(base, name, _own_work(real, asynchronous, None))
    for name in ("can_read", "can_read_destructive"):
        real = getattr(base, name, None)
        if real is not None:
            setattr(base, name, _own_work(real, asynchronous, False))
    base.read_response = _read_hook(base.read_response, asynchronous)


def _seeded_pool(pool, unix_class, tcp_class, base) -> None:
    """Every pool connects to the bridge of the seeded Redis, database 0,
    with no credentials and no TLS, whatever the app's settings say. The
    rest (RESP version, decoding, timeouts) stays: it changes the replies."""
    real_init = pool.__init__
    signature = inspect.signature(real_init)
    extra_name = next(
        (p.name for p in signature.parameters.values() if p.kind is p.VAR_KEYWORD), None
    )
    takes = set(inspect.signature(base.__init__).parameters) - {"self"}
    dropped = {"db", "password", "username", "credential_provider", "host", "port", "path"}

    def init(self, *args, **kwargs):
        bound = signature.bind(self, *args, **kwargs)
        address = hook.seeded_address("redis")
        unix = os.path.isabs(address)
        target = unix_class if unix else tcp_class
        accepted = takes | set(inspect.signature(target.__init__).parameters)
        extra = bound.arguments.get(extra_name, {}) if extra_name else {}
        kept = {k: v for k, v in extra.items() if k in accepted and k not in dropped}
        if unix:
            kept.update(path=address, db=0)
        else:
            host, _, port = address.rpartition(":")
            kept.update(host=host, port=int(port), db=0)
        bound.arguments["connection_class"] = target
        if extra_name:
            bound.arguments[extra_name] = kept
        real_init(*bound.args, **bound.kwargs)

    pool.__init__ = init


# Install ---------------------------------------------------------------------


def _parts(prefix: str):
    """The classes this adapter patches. A missing one raises, so a library
    that changed installs nothing and the SDK warns."""
    client = importlib.import_module(f"{prefix}.client")
    connection = importlib.import_module(f"{prefix}.connection")
    parts = {
        "client": client.Redis,
        "pipeline": client.Pipeline,
        "base": connection.AbstractConnection,
        "pool": connection.ConnectionPool,
        "unix": connection.UnixDomainSocketConnection,
        "tcp": connection.Connection,
    }
    needed = {
        "client": ("execute_command", "_send_command_parse_response"),
        "pipeline": (
            "execute",
            "immediate_execute_command",
            "reset",
            "_execute_pipeline",
            "_execute_transaction",
        ),
        "base": ("connect", "check_health", "send_packed_command", "read_response"),
    }
    for part, names in needed.items():
        for name in names:
            if not callable(getattr(parts[part], name, None)):
                raise AttributeError(f"{prefix} has no {parts[part].__name__}.{name}")
    return parts


def _install_client(prefix: str, asynchronous: bool, empty_response) -> None:
    parts = _parts(prefix)
    client, pipeline, base = parts["client"], parts["pipeline"], parts["base"]
    _unit_hooks(client, pipeline, empty_response, asynchronous)
    client.execute_command = _driver_call(client.execute_command, asynchronous)
    for name in ("execute", "immediate_execute_command", "reset"):
        setattr(pipeline, name, _driver_call(getattr(pipeline, name), asynchronous))
    _connection_hooks(base, asynchronous)
    if hook.seeded_store("redis"):
        _seeded_pool(parts["pool"], parts["unix"], parts["tcp"], base)


def install(redis) -> None:
    empty_response = importlib.import_module("redis.client").EMPTY_RESPONSE
    _parts("redis")
    _parts("redis.asyncio")
    _STATE["strict"] = _mode.mode() == "replay" and not hook.seeded_store("redis")
    _install_client("redis", False, empty_response)
    _install_client("redis.asyncio", True, empty_response)
