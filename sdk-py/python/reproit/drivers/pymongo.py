"""PyMongo 4.18 and later, the sync and the async API (see "Driver adapters"
in the design).

The hook point is the wire. From 4.18 every command of PyMongo goes through
`send_message` and `receive_message` of its connection classes: each
Collection method, each cursor batch (find, aggregate, getMore,
killCursors), bulk writes, transactions, and index and admin commands. The
hook records one OP_MSG request and its reply as one call, and replay gives
the recorded reply to the driver's own code. So the app gets the driver's
own result types: cursors, InsertOneResult, BulkWriteResult, and
OperationFailure with its code and details.

A call is `system: "mongodb"`, as in the Node.js adapter. Its statement
names the database, the collection, and the command. The one parameter is
the command document, without the fields that the session, the topology,
and the clock add at the send (`lsid`, `txnNumber`, `$clusterTime`, and the
others in SESSION_FIELDS), so redaction reads the values in filters,
updates, and documents. Values are Extended JSON in canonical mode, except
three forms: an Int32 is a JSON integer, a double with a fraction is a JSON
number, and a date from 1970 to 9999 is an ISO string. An object whose keys
are not in sorted order keeps its order in `$keys`. Replay writes the same
BSON bytes again.

The driver's own work is not the app's: server selection, the pool, the
handshake, authentication, sessions, monitors, and its clock and random
reads. In replay no connection reaches a network. Each connection is one
end of a local socket pair, the handshake gets a stand-in primary, and the
topology is one direct server. In seeded replay (decision 228) the client
connects to the seeded MongoDB through its bridge, with no TLS and no
credentials, whatever the app's URL says.
"""

from __future__ import annotations

import asyncio
import datetime
import functools
import importlib
import inspect
import json
import math
import random
import re
import socket
import struct
import sys
import time
import types
import weakref
from typing import Any

from .. import _mode, _seeded, hook
from ..hooks import clock, rand

LIBRARIES = ("pymongo",)
OLDEST = (4, 18)

OP_MSG = 2013
OP_COMPRESSED = 2012
CHECKSUM_PRESENT = 1
MORE_TO_COME = 1 << 1
# Added at the send by the session, the topology, the server API, or the
# clock. They change from run to run, so they are not in the call.
SESSION_FIELDS = (
    "$db",
    "lsid",
    "txnNumber",
    "$clusterTime",
    "autocommit",
    "startTransaction",
    "$readPreference",
    "apiVersion",
    "apiStrict",
    "apiDeprecationErrors",
)
# Gossip about the cluster, not part of the result.
CLUSTER_FIELDS = ("$clusterTime", "operationTime")
HELLO = ("hello", "isMaster", "ismaster")
WRAPPERS = frozenset(
    {
        "$oid", "$date", "$numberLong", "$numberDouble", "$numberDecimal", "$numberInt",
        "$binary", "$regularExpression", "$timestamp", "$minKey", "$maxKey", "$code",
        "$symbol", "$dbPointer", "$uuid",
    }
)  # fmt: skip
MASK = re.compile(r'redacted-([0-9a-f]{15})?[^"]*')
MAX_ISO_MS = 253_402_300_799_999
INT32 = 2**31
# Deeper values are not read: the server stops nesting at 100 levels.
DEPTH = 256
MAX_MESSAGE_BYTES = 48_000_000
EPOCH = datetime.datetime(1970, 1, 1, tzinfo=datetime.timezone.utc)
# A stand-in host for an SRV URL in replay, which resolves no name.
SRV_STAND_IN = ("reproit-srv.invalid", 27017)
_REQUEST = "_reproit_request"


class _Lib:
    """The parts of PyMongo and bson that the hook uses, set at install."""

    bson: Any = None
    errors: Any = None
    op_msg: Any = None
    decompress: Any = None
    lossless: Any = None
    json_options: Any = None
    json_util: Any = None
    max_wire: int = 0


# Replay: the far end of each stand-in socket, kept as long as its near end.
_PAIRS: weakref.WeakKeyDictionary = weakref.WeakKeyDictionary()


# Values --------------------------------------------------------------------


def to_json(value: Any, depth: int = 0) -> Any:
    """The JSON form of a decoded BSON value, as the file comment says."""
    if depth > DEPTH:
        raise ValueError(f"a value nests more than {DEPTH} levels")
    bson = _Lib.bson
    # Code is a str, so the plain types match by their exact type.
    if value is None or type(value) in (bool, str):
        return value
    if isinstance(value, bson.Int64):
        return {"$numberLong": str(int(value))}
    if isinstance(value, int):
        return value if -INT32 <= value < INT32 else {"$numberLong": str(value)}
    if isinstance(value, float):
        return _double(value)
    if isinstance(value, list):
        return [to_json(item, depth + 1) for item in value]
    if isinstance(value, bson.DatetimeMS):
        return _date(int(value))
    if isinstance(value, dict):
        out = {str(key): to_json(item, depth + 1) for key, item in value.items()}
        keys = list(value)
        if any(keys[at - 1] >= keys[at] for at in range(1, len(keys))):
            out["$keys"] = keys
        return out
    return json.loads(_Lib.json_util.dumps(value, json_options=_Lib.json_options))


def _double(value: float) -> Any:
    if math.isfinite(value) and not value.is_integer():
        return value
    if math.isnan(value):
        return {"$numberDouble": "NaN"}
    if math.isinf(value):
        return {"$numberDouble": "Infinity" if value > 0 else "-Infinity"}
    return {"$numberDouble": repr(value)}


def _date(ms: int) -> dict:
    if not 0 <= ms <= MAX_ISO_MS:
        return {"$date": {"$numberLong": str(ms)}}
    at = EPOCH + datetime.timedelta(milliseconds=ms)
    return {"$date": f"{at.strftime('%Y-%m-%dT%H:%M:%S')}.{ms % 1000:03d}Z"}


def from_json(value: Any, depth: int = 0) -> Any:
    """The value with the BSON types that `to_json` wrote. A wrapper that
    redaction masked inside gives the mask, as a masked Postgres value
    does."""
    if depth > DEPTH:
        raise hook.Diverged(f"a recorded mongodb value nests more than {DEPTH} levels")
    if value is None or isinstance(value, (bool, str)):
        return value
    if isinstance(value, (int, float)):
        whole = float(value).is_integer() and -INT32 <= value < INT32
        return int(value) if whole else float(value)
    if isinstance(value, list):
        return [from_json(item, depth + 1) for item in value]
    first = next((key for key in value if key != "$keys"), "")
    if first in WRAPPERS or ("$ref" in value and "$id" in value):
        return _wrapped(value, first)
    listed = value.get("$keys")
    order = [key for key in listed if isinstance(key, str)] if isinstance(listed, list) else []
    out = {}
    for key in [*order, *value]:
        if key != "$keys" and key in value and key not in out:
            out[key] = from_json(value[key], depth + 1)
    return out


def _wrapped(value: dict, first: str) -> Any:
    text = json.dumps(value)
    mask = MASK.search(text)
    # A cursor id can pass the card rule. The driver needs an id that is not
    # 0 (0 ends the cursor), and the matcher takes any value there.
    if mask and mask.group(1) and first == "$numberLong":
        return _Lib.bson.Int64(int(mask.group(1), 16) | 1)
    if mask:
        return mask.group(0)
    try:
        return _Lib.json_util.loads(text, json_options=_Lib.json_options)
    except Exception:  # noqa: BLE001 - any parse error is the same divergence
        raise hook.Diverged(
            f"a recorded mongodb value is not Extended JSON: {text[:200]}"
        ) from None


# Messages ------------------------------------------------------------------


def _body(message: bytes) -> bytes:
    """The OP_MSG body after the header, uncompressed."""
    opcode = int.from_bytes(message[12:16], "little")
    if opcode == OP_COMPRESSED:
        opcode, _, compressor = struct.unpack_from("<iiB", message, 16)
        body = _Lib.decompress(message[25:], compressor, MAX_MESSAGE_BYTES)
    else:
        body = message[16:]
    if opcode != OP_MSG:
        raise ValueError(f"opcode {opcode} is not OP_MSG")
    return bytes(body)


def _flags(message: bytes) -> int:
    return int.from_bytes(_body(message)[:4], "little")


def _command(message: bytes) -> dict:
    """The command of an OP_MSG request: its body with each document
    sequence (the documents of an insert) as an array."""
    body = _body(message)
    flags = int.from_bytes(body[:4], "little")
    end = len(body) - (4 if flags & CHECKSUM_PRESENT else 0)
    at, command, sequences = 4, None, {}
    while at < end:
        kind, size = body[at], int.from_bytes(body[at + 1 : at + 5], "little")
        if kind == 0:
            command = _Lib.bson.decode(body[at + 1 : at + 1 + size], _Lib.lossless)
        elif kind == 1:
            named = body.index(b"\0", at + 5)
            name = body[at + 5 : named].decode()
            sequences[name] = _Lib.bson.decode_all(body[named + 1 : at + 1 + size], _Lib.lossless)
        else:
            raise ValueError(f"OP_MSG section kind {kind}")
        at += 1 + size
    if command is None:
        raise ValueError("OP_MSG has no body")
    command.update(sequences)
    return command


def statement(message: bytes) -> dict:
    """The call of a request: the database, the collection, and the command
    name as the statement, and the command document as the one parameter."""
    command = _command(message)
    database = command.get("$db")
    for field in SESSION_FIELDS:
        command.pop(field, None)
    concern = command.get("readConcern")
    if isinstance(concern, dict):
        concern.pop("afterClusterTime", None)
        concern.pop("atClusterTime", None)
        if not concern:
            del command["readConcern"]
    # A client timeout (CSOT) sets maxTimeMS from the time that is left.
    if sys.modules["pymongo._csot"].get_timeout() is not None:
        command.pop("maxTimeMS", None)
    name = next(iter(command), "")
    target = command[name] if isinstance(command.get(name), str) else command.get("collection")
    collection = target if isinstance(target, str) else None
    sql = json.dumps({"collection": collection, "db": database, "op": name}, separators=(",", ":"))
    return {
        "kind": "database",
        "call": {"system": "mongodb", "sql": sql, "params": [to_json(command)]},
    }


def _recorded(reply: Any) -> dict:
    """The recorded form of a reply: the BSON document as JSON. A reply that
    cannot be recorded leaves the capture incomplete, never the app."""
    if reply.more_to_come:
        hook.mark_incomplete("mongodb exhaust cursors are not recorded")
    try:
        document = _Lib.bson.decode(reply.raw_command_response(), _Lib.lossless)
        for field in CLUSTER_FIELDS:
            document.pop(field, None)
        return {"reply": to_json(document)}
    except Exception as error:  # noqa: BLE001 - fail open
        hook.mark_incomplete(f"a mongodb reply is not recorded: {error}")
        return {"reply": None}


def _reply(document: dict) -> Any:
    return _Lib.op_msg(0, _Lib.bson.encode(document))


def _replayed(ok: Any) -> Any:
    """Replay: the recorded reply as the driver's own reply message."""
    found = ok.get("reply") if isinstance(ok, dict) else None
    document = from_json(found) if isinstance(found, dict) else None
    if not isinstance(document, dict):
        raise hook.Diverged("a recorded mongodb call has no reply")
    return _reply(document)


def _error_json(error: BaseException) -> Any:
    found = hook.error_json(error)
    found["labels"] = [str(label) for label in getattr(error, "_error_labels", ())]
    code = getattr(error, "code", None)
    if isinstance(code, int):
        found["code"] = code
    return found


def _error_from(recorded: Any) -> BaseException:
    """The driver's own error class for a recorded error of the connection
    (AutoReconnect, NetworkTimeout, DocumentTooLarge), with its labels."""
    json_error = recorded if isinstance(recorded, dict) else {}
    name = json_error.get("name")
    found = getattr(_Lib.errors, name, None) if isinstance(name, str) else None
    if not (isinstance(found, type) and issubclass(found, _Lib.errors.PyMongoError)):
        return hook.error_from_json(recorded)
    try:
        error = found(str(json_error.get("message", "")))
    except TypeError:
        return hook.error_from_json(recorded)
    for label in json_error.get("labels") or ():
        error._add_error_label(str(label))
    return error


def _stand_in(conn: Any, message: bytes) -> Any:
    """Replay: the driver's own work gets a stand-in reply. The handshake
    and each heartbeat find one writable primary of a replica set, so
    sessions, transactions, and retryable writes work as in production."""
    try:
        name = next(iter(_command(message)), "")
    except ValueError:
        name = ""
    if name not in HELLO:
        return _reply({"ok": 1.0})
    host, port = conn.address
    return _reply(
        {
            "helloOk": True,
            "isWritablePrimary": True,
            "ismaster": True,
            "setName": "reproit",
            "setVersion": 1,
            "hosts": [host if port is None else f"{host}:{port}"],
            "maxBsonObjectSize": 16_777_216,
            "maxMessageSizeBytes": MAX_MESSAGE_BYTES,
            "maxWriteBatchSize": 100_000,
            "logicalSessionTimeoutMinutes": 30,
            "connectionId": 1,
            "minWireVersion": 0,
            "maxWireVersion": _Lib.max_wire,
            "ok": 1.0,
        }
    )


# Routes --------------------------------------------------------------------


def _seeded_store() -> bool:
    return _seeded.store("mongodb")


def _route() -> str:
    """`live`, `stand_in` (replay: the driver's own work), or `hooked`."""
    if _mode.mode() != "replay":
        return "live" if hook.passthrough() else "hooked"
    if not _mode.quiet() and _mode.current() is not None:
        return "hooked"
    return "live" if _seeded_store() else "stand_in"


def _call_or_reason(message: bytes) -> dict | str:
    """The call, or why it cannot be recorded."""
    try:
        return statement(message)
    except Exception as error:  # noqa: BLE001 - fail open
        return f"a mongodb command is not recorded: {error}"


def _unrecorded(reason: str) -> None:
    """A command that the hook cannot describe: live and incomplete, or
    diverged in replay."""
    if _mode.mode() == "replay":
        raise hook.Diverged(reason)
    hook.mark_incomplete(reason)


def _hook_sync(cls: type) -> None:
    real_send, real_receive = cls.send_message, cls.receive_message

    def send_message(self, message, max_doc_size):
        route = _route()
        if route == "live":
            return real_send(self, message, max_doc_size)
        if not _flags(message) & MORE_TO_COME:
            # The send waits for the reply: one call is one request and reply.
            setattr(self, _REQUEST, (message, max_doc_size))
            return None
        if route == "stand_in":
            return None
        call = _call_or_reason(message)
        if isinstance(call, str):
            _unrecorded(call)
            return real_send(self, message, max_doc_size)

        def live():
            real_send(self, message, max_doc_size)
            return None, None

        return hook.effect_sync(lambda: call, live, lambda _: None, _error_json, _error_from)

    def receive_message(self, request_id):
        request = vars(self).pop(_REQUEST, None)
        if request is None:
            return _unpaired(lambda: real_receive(self, request_id))
        route = _route()
        if route == "stand_in":
            return _stand_in(self, request[0])
        call = _call_or_reason(request[0]) if route == "hooked" else "live"
        if isinstance(call, str):
            if route == "hooked":
                _unrecorded(call)
            real_send(self, *request)
            return real_receive(self, request_id)

        def live():
            real_send(self, *request)
            reply = real_receive(self, request_id)
            return _recorded(reply), reply

        return hook.effect_sync(lambda: call, live, _replayed, _error_json, _error_from)

    cls.send_message = send_message
    cls.receive_message = receive_message


def _hook_async(cls: type) -> None:
    real_send, real_receive = cls.send_message, cls.receive_message

    async def send_message(self, message, max_doc_size):
        route = _route()
        if route == "live":
            return await real_send(self, message, max_doc_size)
        if not _flags(message) & MORE_TO_COME:
            setattr(self, _REQUEST, (message, max_doc_size))
            return None
        if route == "stand_in":
            return None
        call = _call_or_reason(message)
        if isinstance(call, str):
            _unrecorded(call)
            return await real_send(self, message, max_doc_size)

        async def live():
            await real_send(self, message, max_doc_size)
            return None, None

        return await hook.effect(lambda: call, live, lambda _: None, _error_json, _error_from)

    async def receive_message(self, request_id):
        request = vars(self).pop(_REQUEST, None)
        if request is None:
            return await _unpaired_async(lambda: real_receive(self, request_id))
        route = _route()
        if route == "stand_in":
            return _stand_in(self, request[0])
        call = _call_or_reason(request[0]) if route == "hooked" else "live"
        if isinstance(call, str):
            if route == "hooked":
                _unrecorded(call)
            await real_send(self, *request)
            return await real_receive(self, request_id)

        async def live():
            await real_send(self, *request)
            reply = await real_receive(self, request_id)
            return _recorded(reply), reply

        return await hook.effect(lambda: call, live, _replayed, _error_json, _error_from)

    cls.send_message = send_message
    cls.receive_message = receive_message


def _no_request() -> None:
    """A reply with no request: the next batch of an exhaust cursor, or a
    streaming heartbeat. Replay has no recording of it."""
    if _mode.mode() == "replay" and not _seeded_store():
        raise hook.Diverged("mongodb exhaust cursors are not recorded")
    if _route() == "hooked":
        hook.mark_incomplete("mongodb exhaust cursors are not recorded")


def _unpaired(receive):
    _no_request()
    return receive()


async def _unpaired_async(receive):
    _no_request()
    return await receive()


# Driver work ---------------------------------------------------------------


def _quiet(real):
    """`real` as driver work: live and unrecorded (decision 251)."""
    if inspect.iscoroutinefunction(real):

        @functools.wraps(real)
        async def quiet_async(*args, **kwargs):
            with hook.driver_work():
                return await real(*args, **kwargs)

        return quiet_async

    @functools.wraps(real)
    def quiet(*args, **kwargs):
        with hook.driver_work():
            return real(*args, **kwargs)

    return quiet


class _Asyncio(types.ModuleType):
    """`asyncio` with the real `sleep`, for the driver's own waits."""

    def __getattr__(self, name: str) -> Any:
        return getattr(asyncio, name)


def _real_sources() -> None:
    """The driver's clock reads, random draws, and sleeps are its own: each
    module of PyMongo gets the real sources. A request ID, a retry jitter,
    or a wait in server selection is not the app's doing."""
    real_time = types.ModuleType("time")
    real_time.__dict__.update(vars(time))
    real_time.__dict__.update(
        time=lambda: clock.REAL.time_ns() / 1e9,
        time_ns=clock.REAL.time_ns,
        monotonic=clock.REAL.monotonic,
        monotonic_ns=clock.REAL.monotonic_ns,
        perf_counter=lambda: clock.REAL.perf_counter_ns() / 1e9,
        perf_counter_ns=clock.REAL.perf_counter_ns,
        sleep=clock.REAL.sleep,
    )
    real_asyncio = _Asyncio("asyncio")
    real_asyncio.sleep = clock.REAL.asyncio_sleep
    draws = random.Random()  # noqa: S311 - request IDs and jitter, as PyMongo draws them
    for name, module in list(sys.modules.items()):
        if not name.startswith("pymongo.") or module is None:
            continue
        if getattr(module, "time", None) is time:
            module.time = real_time
        if getattr(module, "random", None) is random:
            module.random = draws
        if getattr(module, "asyncio", None) is asyncio:
            module.asyncio = real_asyncio
        if getattr(module, "sample", None) is random.sample:
            module.sample = draws.sample


def _hook_object_id(object_id: type) -> None:
    """A new ObjectId is random to the app: its counter and process bytes
    depend on the history of the process. Its 12 bytes are one random
    draw."""
    real_init = object_id.__init__

    def __init__(self, oid=None):  # noqa: N807 - the method that it replaces
        if oid is not None:
            return real_init(self, oid)

        def made(count: int) -> bytes:
            fresh = object_id.__new__(object_id)
            real_init(fresh, None)
            return fresh.binary[:count]

        return real_init(self, rand.draw(12, "ObjectId", made))

    object_id.__init__ = __init__


# Replay and seeded replay --------------------------------------------------


def _seeded_seed() -> tuple[str, int | None]:
    """The address of the seeded MongoDB's bridge. A bridge that does not
    start gives an address that no connection reaches, as a server that is
    down."""
    try:
        address = hook.seeded_address("mongodb")
    except Exception as error:  # noqa: BLE001 - the driver fails to connect
        print(f"reproit: the seeded MongoDB is not reachable: {error}", file=sys.stderr)
        return SRV_STAND_IN
    host, colon, port = address.rpartition(":")
    if colon and port.isdigit() and not address.endswith(".sock"):
        return host, int(port)
    return address, None


def _hook_settings(cls: type) -> None:
    """Replay: one direct server, so no replica set name, SRV poll, or load
    balancer waits for a server that replay does not have."""
    real_init = cls.__init__

    def __init__(self, *args, **kwargs):  # noqa: N807 - the method that it replaces
        if _mode.mode() == "replay" and not args:
            seeds = sorted(kwargs.get("seeds") or [SRV_STAND_IN], key=str)
            kwargs.update(
                seeds=[_seeded_seed() if _seeded_store() else seeds[0]],
                replica_set_name=None,
                direct_connection=True,
                load_balanced=False,
                fqdn=None,
                srv_max_hosts=0,
            )
        with hook.driver_work():
            real_init(self, *args, **kwargs)

    cls.__init__ = __init__


def _hook_pool(cls: type) -> None:
    """Replay: no TLS, no credentials, and no load balancer. The seeded
    server has none, and strict replay has no server."""
    real_init = cls.__init__

    def __init__(self, *args, **kwargs):  # noqa: N807 - the method that it replaces
        real_init(self, *args, **kwargs)
        if _mode.mode() == "replay":
            for name, value in (("credentials", None), ("ssl_context", None)):
                setattr(self.opts, f"_PoolOptions__{name}", value)
            self.opts._PoolOptions__load_balanced = False

    cls.__init__ = __init__
    cls.connect = _quiet(cls.connect)


def _socket_pair(address, options) -> socket.socket:
    near, far = socket.socketpair()
    _PAIRS[near] = far
    return near


async def _async_socket_pair(address, options) -> socket.socket:
    near = _socket_pair(address, options)
    near.setblocking(False)
    return near


def _hook_srv(cls: type) -> None:
    """Resolving an SRV name is driver work. In replay no name resolves:
    the client gets a stand-in host, and the topology is direct."""
    hosts = cls.get_hosts
    if inspect.iscoroutinefunction(hosts):

        async def stand_in_hosts(self):
            return [SRV_STAND_IN]

        async def stand_in_options(self):
            return None

        async def stand_in_ttl(self):
            return [SRV_STAND_IN], 60

    else:

        def stand_in_hosts(self):
            return [SRV_STAND_IN]

        def stand_in_options(self):
            return None

        def stand_in_ttl(self):
            return [SRV_STAND_IN], 60

    replay = _mode.mode() == "replay"
    cls.get_hosts = stand_in_hosts if replay else _quiet(hosts)
    cls.get_options = stand_in_options if replay else _quiet(cls.get_options)
    cls.get_hosts_and_min_ttl = stand_in_ttl if replay else _quiet(cls.get_hosts_and_min_ttl)


# Install -------------------------------------------------------------------


def _parts() -> dict:
    """The modules that the hook patches. A missing one is a PyMongo that
    the hook does not fit."""
    names = (
        "bson",
        "bson.json_util",
        "pymongo.common",
        "pymongo.errors",
        "pymongo.message",
        "pymongo.compression_support",
        "pymongo.pool_shared",
        "pymongo.periodic_executor",
        "pymongo.client_session_shared",
        "pymongo.synchronous.pool",
        "pymongo.asynchronous.pool",
        "pymongo.synchronous.settings",
        "pymongo.asynchronous.settings",
        "pymongo.synchronous.srv_resolver",
        "pymongo.asynchronous.srv_resolver",
        "pymongo.synchronous.mongo_client",
        "pymongo.asynchronous.mongo_client",
    )
    return {name: importlib.import_module(name) for name in names}


def _set_lib(parts: dict) -> None:
    bson, json_util = parts["bson"], parts["bson.json_util"]
    options = bson.codec_options
    _Lib.bson = bson
    _Lib.json_util = json_util
    _Lib.errors = parts["pymongo.errors"]
    _Lib.op_msg = parts["pymongo.message"]._OpMsg
    _Lib.decompress = parts["pymongo.compression_support"].decompress
    _Lib.max_wire = parts["pymongo.common"].MAX_SUPPORTED_WIRE_VERSION
    unspecified = bson.binary.UuidRepresentation.UNSPECIFIED
    _Lib.lossless = options.CodecOptions(
        document_class=dict,
        uuid_representation=unspecified,
        datetime_conversion=options.DatetimeConversion.DATETIME_MS,
    )
    _Lib.json_options = json_util.JSONOptions(
        json_mode=json_util.JSONMode.CANONICAL,
        uuid_representation=unspecified,
        datetime_conversion=options.DatetimeConversion.DATETIME_AUTO,
        tz_aware=True,
    )


def install(pymongo) -> None:
    version = tuple(pymongo.version_tuple[:2])
    if version < OLDEST:
        raise RuntimeError(f"pymongo {pymongo.__version__} is older than 4.18")
    parts = _parts()
    _set_lib(parts)
    sync_pool, async_pool = parts["pymongo.synchronous.pool"], parts["pymongo.asynchronous.pool"]
    _hook_sync(sync_pool.Connection)
    _hook_async(async_pool.AsyncConnection)
    for pool in (sync_pool, async_pool):
        _hook_pool(pool.Pool)
        connection = pool.Connection if pool is sync_pool else pool.AsyncConnection
        connection.authenticate = _quiet(connection.authenticate)
    for side in ("synchronous", "asynchronous"):
        _hook_settings(parts[f"pymongo.{side}.settings"].TopologySettings)
        _hook_srv(parts[f"pymongo.{side}.srv_resolver"]._SrvResolver)
        client = parts[f"pymongo.{side}.mongo_client"]
        client = client.MongoClient if side == "synchronous" else client.AsyncMongoClient
        for name in ("__init__", "_get_topology", "close"):
            setattr(client, name, _quiet(getattr(client, name)))
    executors = parts["pymongo.periodic_executor"]
    for executor in (executors.PeriodicExecutor, executors.AsyncPeriodicExecutor):
        executor._run = _quiet(executor._run)
    sessions = parts["pymongo.client_session_shared"]._ServerSession
    sessions.__init__ = _quiet(sessions.__init__)
    if _mode.mode() == "replay" and not _seeded_store():
        shared = parts["pymongo.pool_shared"]
        shared._create_connection = _socket_pair
        shared._async_create_connection = _async_socket_pair
    _hook_object_id(parts["bson"].ObjectId)
    _real_sources()
