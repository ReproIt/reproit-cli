"""The Postgres server in the app for plain replay of psycopg (decision 403).

psycopg builds its connection, cursor, and row objects only from a real
libpq connection, so plain replay gives psycopg a server: this module, on a
socket in the replay directory. The adapter `psycopg` gives each connection
its recorded answers just before the real call, and the server sends them
over the wire. So the app gets psycopg's own rows, types, row factories,
and errors. The server answers the driver's own statements (`BEGIN`,
`COMMIT`, a `SAVEPOINT`, the first-connect queries of SQLAlchemy) itself,
and tracks the transaction status as Postgres does.

The server knows no SQL. A statement that has no answer and is not a
driver statement gets an error, so replay never invents a result.
"""

from __future__ import annotations

import contextlib
import errno
import itertools
import os
import re
import socket
import struct
import sys
import threading
from collections import deque
from dataclasses import dataclass, field

# Postgres 17, the version of the seeded server (decision 403).
SERVER_VERSION = "17.0"
# Limits: a client message, the open connections, and the socket names tried.
MESSAGE_BYTES = 64 << 20
CONNECTIONS = 256
NAMES_TRIED = 100
TEXT_OID = 25

SETTINGS = {
    "server_version": SERVER_VERSION,
    "server_encoding": "UTF8",
    "client_encoding": "UTF8",
    "DateStyle": "ISO, MDY",
    "IntervalStyle": "postgres",
    "TimeZone": "UTC",
    "integer_datetimes": "on",
    "standard_conforming_strings": "on",
    "is_superuser": "off",
    "in_hot_standby": "off",
    "default_transaction_read_only": "off",
}
# `SHOW` answers that are no reported parameter.
SHOWN = {
    "transaction isolation level": "read committed",
    "default_transaction_isolation": "read committed",
    "search_path": '"$user", public',
    "max_identifier_length": "63",
}


@dataclass
class Result:
    """One result: `fields` is None for a command with no rows, and `tag`
    is None for an empty query."""

    fields: list[tuple[str, int]] | None
    rows: list[list[bytes | None]]
    tag: str | None


@dataclass
class Answer:
    """What one statement gets: its results, then an error or none."""

    results: list[Result]
    error: dict | None = None
    timezone: str | None = None
    text: str = ""


@dataclass
class Session:
    pid: int
    armed: deque = field(default_factory=deque)
    status: bytes = b"I"
    timezone: str = "UTC"
    lock: threading.Lock = field(default_factory=threading.Lock)


def _message(kind: bytes, body: bytes = b"") -> bytes:
    return kind + struct.pack("!i", len(body) + 4) + body


def _text(value: str) -> bytes:
    return value.encode() + b"\0"


def _status(name: str, value: str) -> bytes:
    return _message(b"S", _text(name) + _text(value))


def _description(fields: list[tuple[str, int]]) -> bytes:
    body = struct.pack("!h", len(fields))
    for name, oid in fields:
        body += _text(name) + struct.pack("!ihihih", 0, 0, oid, -1, -1, 0)
    return _message(b"T", body)


def _row(cells: list[bytes | None]) -> bytes:
    body = struct.pack("!h", len(cells))
    for cell in cells:
        body += struct.pack("!i", -1) if cell is None else struct.pack("!i", len(cell)) + cell
    return _message(b"D", body)


def _error(error: dict) -> bytes:
    code = str(error.get("code") or "XX000")
    severity = str(error.get("severity") or "ERROR")
    message = str(error.get("message") or "")
    parts = [b"S" + _text(severity), b"V" + _text(severity), b"C" + _text(code)]
    return _message(b"E", b"".join(parts) + b"M" + _text(message) + b"\0")


def _words(sql: str) -> str:
    return " ".join(sql.replace(";", " ").split()).lower()


_COMMANDS = re.compile(
    r"^(begin|start transaction|commit|end|rollback|abort|savepoint|release"
    r"|deallocate|set|reset|discard|close all|listen|unlisten)\b"
)
_TAGS = {"start transaction": "BEGIN", "end": "COMMIT", "abort": "ROLLBACK", "close all": "CLOSE"}


def is_command(sql: str) -> bool:
    """A statement that a driver sends on its own, which the server answers."""
    return _COMMANDS.match(_words(sql)) is not None


def _command(words: str, session: Session) -> Answer:
    verb = _COMMANDS.match(words).group(1)
    tag = _TAGS.get(verb, verb.upper())
    if tag == "COMMIT" and session.status == b"E":
        tag = "ROLLBACK"
    if verb == "discard" or verb == "deallocate":
        tag = f"{tag} ALL" if words.endswith(" all") else tag
    return Answer([Result(None, [], tag)])


def _one(name: str, value: str) -> Answer:
    return Answer([Result([(name, TEXT_OID)], [[value.encode()]], "SELECT 1")])


def driver_answer(sql: str, session: Session) -> Answer:
    """The answer to a statement that the driver or the pool sends itself.
    Anything else is an error: replay has no result for it."""
    words = _words(sql)
    if not words:
        return Answer([Result(None, [], None)])
    if _COMMANDS.match(words):
        return _command(words, session)
    if words in ("select pg_catalog.version()", "select version()"):
        return _one("version", f"PostgreSQL {SERVER_VERSION} (reproit replay)")
    if words in ("select current_schema()", "select pg_catalog.current_schema()"):
        return _one("current_schema", "public")
    if words.startswith("show "):
        name = words[5:]
        known = {key.lower(): value for key, value in SETTINGS.items()}
        known["timezone"] = session.timezone
        value = SHOWN.get(name, known.get(name))
        if value is not None:
            return _one(name, value)
    # psycopg's TypeInfo.fetch: a type that the server does not have.
    if "from pg_type" in words or "from pg_catalog.pg_type" in words:
        return Answer([Result([("name", TEXT_OID)], [], "SELECT 0")])
    reason = f"reproit replay has no recorded result for this statement: {sql[:200]}"
    return Answer([], {"code": "XX000", "message": reason})


def _after(session: Session, sql: str, failed: bool) -> None:
    """The transaction status after a statement, as Postgres reports it."""
    words = _words(sql)
    if failed:
        session.status = b"E" if session.status != b"I" else b"I"
    elif re.match(r"^(begin|start transaction)\b", words) or re.match(
        r"^rollback( work| transaction)? to\b", words
    ):
        session.status = b"T"
    elif re.match(r"^(commit|end|rollback|abort|prepare transaction)\b", words):
        session.status = b"I"


class Connection:
    """One client connection, served on its own thread."""

    def __init__(self, server: Server, sock: socket.socket) -> None:
        self.server, self.sock = server, sock
        self.session: Session | None = None
        self.statements: dict[bytes, str] = {}
        self.portals: dict[bytes, tuple[str, Answer]] = {}
        self.skipping = False

    def read(self, count: int) -> bytes:
        data = b""
        while len(data) < count:
            chunk = self.sock.recv(count - len(data))
            if not chunk:
                raise EOFError
            data += chunk
        return data

    def body(self) -> bytes:
        size = struct.unpack("!i", self.read(4))[0] - 4
        if size < 0 or size > MESSAGE_BYTES:
            raise EOFError
        return self.read(size)

    def run(self) -> None:
        try:
            if self.start():
                while self.handle(self.read(1), self.body()):
                    pass
        except (EOFError, OSError):
            pass
        finally:
            self.server.forget(self.session)
            with contextlib.suppress(OSError):
                self.sock.close()

    def start(self) -> bool:
        while True:
            body = self.body()
            code = struct.unpack("!i", body[:4])[0]
            if code in (80877103, 80877104):  # SSL or GSS encryption: not offered
                self.sock.sendall(b"N")
                continue
            if code >> 16 != 3:
                return False
            break
        parts = body[4:].split(b"\0")
        params = {
            parts[i].decode(): parts[i + 1].decode()
            for i in range(0, len(parts) - 1, 2)
            if parts[i]
        }
        self.session = self.server.open()
        settings = {**SETTINGS, "session_authorization": params.get("user", "reproit")}
        for name in ("client_encoding", "application_name"):
            if params.get(name):
                settings[name] = params[name]
        out = _message(b"R", struct.pack("!i", 0))
        out += b"".join(_status(name, value) for name, value in settings.items())
        out += _message(b"K", struct.pack("!ii", self.session.pid, 0))
        self.sock.sendall(out + _message(b"Z", b"I"))
        return True

    def resolve(self, sql: str) -> Answer:
        """The armed answer when this is the app's statement, else the
        driver's answer."""
        session = self.session
        with session.lock:
            armed = session.armed
            if armed and (armed[0].text == sql or not is_command(sql)):
                return armed.popleft()
        return driver_answer(sql, session)

    def timezone(self, answer: Answer) -> bytes:
        if answer.timezone and answer.timezone != self.session.timezone:
            self.session.timezone = answer.timezone
            return _status("TimeZone", answer.timezone)
        return b""

    def results(self, answer: Answer, sql: str, describe: bool) -> bytes:
        out = self.timezone(answer)
        for result in answer.results:
            if result.tag is None:
                out += _message(b"I")
                continue
            if describe and result.fields is not None:
                out += _description(result.fields)
            out += b"".join(_row(cells) for cells in result.rows)
            out += _message(b"C", _text(result.tag))
        if answer.error is not None:
            out += _error(answer.error)
        _after(self.session, sql, answer.error is not None)
        return out

    def handle(self, kind: bytes, body: bytes) -> bool:
        if kind == b"X":
            return False
        if kind == b"S":
            self.skipping = False
            self.sock.sendall(_message(b"Z", self.session.status))
            return True
        if kind == b"Q":
            sql = body.rstrip(b"\0").decode()
            out = self.results(self.resolve(sql), sql, describe=True)
            self.sock.sendall(out + _message(b"Z", self.session.status))
            return True
        if self.skipping or kind == b"H":
            return True
        out = self.extended(kind, body)
        if out:
            self.sock.sendall(out)
        return True

    def extended(self, kind: bytes, body: bytes) -> bytes:
        """One message of the extended protocol. After an error the server
        skips each message until the next Sync, as Postgres does."""
        if kind == b"P":
            name, rest = body.split(b"\0", 1)
            self.statements[name] = rest.split(b"\0", 1)[0].decode()
            return _message(b"1")
        if kind == b"B":
            portal, rest = body.split(b"\0", 1)
            sql = self.statements.get(rest.split(b"\0", 1)[0], "")
            self.portals[portal] = (sql, self.resolve(sql))
            return _message(b"2")
        if kind == b"D":
            return self.describe(body[:1], body[1:].split(b"\0", 1)[0])
        if kind == b"E":
            missing = ("", Answer([], {"code": "34000", "message": "no such portal"}))
            sql, answer = self.portals.pop(body.split(b"\0", 1)[0], missing)
            out = self.results(answer, sql, describe=False)
            self.skipping = answer.error is not None
            return out
        if kind == b"C":
            return _message(b"3")
        self.skipping = True
        return _error({"code": "0A000", "message": "reproit replay does not serve this message"})

    def describe(self, what: bytes, name: bytes) -> bytes:
        if what == b"S":
            return _message(b"t", struct.pack("!h", 0)) + _message(b"n")
        _sql, answer = self.portals.get(name, ("", Answer([])))
        first = answer.results[0] if answer.results else None
        out = self.timezone(answer)
        if first is None or first.fields is None:
            return out + _message(b"n")
        return out + _description(first.fields)


class Server:
    """The server of one process, started on first use."""

    def __init__(self, listener: socket.socket, conninfo: dict) -> None:
        self.listener = listener
        self.conninfo = conninfo
        self.sessions: dict[int, Session] = {}
        self.pids = itertools.count(1)
        self.lock = threading.Lock()
        threading.Thread(target=self.accept, name="reproit-psycopg", daemon=True).start()

    def accept(self) -> None:
        while True:
            try:
                sock, _ = self.listener.accept()
            except OSError:
                return
            with self.lock:
                full = len(self.sessions) >= CONNECTIONS
            if full:
                sock.close()
                continue
            serve = Connection(self, sock).run
            threading.Thread(target=serve, name="reproit-psycopg-conn", daemon=True).start()

    def open(self) -> Session:
        with self.lock:
            session = Session(next(self.pids))
            self.sessions[session.pid] = session
            return session

    def forget(self, session: Session | None) -> None:
        if session is not None:
            with self.lock:
                self.sessions.pop(session.pid, None)

    def session(self, pid: int) -> Session | None:
        with self.lock:
            return self.sessions.get(pid)

    def arm(self, pid: int, answers: list[Answer]) -> bool:
        """Gives a connection its next answers, in order. False when the
        connection is not one of this server."""
        session = self.session(pid)
        if session is None:
            return False
        with session.lock:
            session.armed.clear()
            session.armed.extend(answers)
        return True

    def disarm(self, pid: int) -> None:
        session = self.session(pid)
        if session is not None:
            with session.lock:
                session.armed.clear()


_server: list[Server] = []
_start = threading.Lock()


def _listen(folder: str) -> tuple[socket.socket, dict]:
    """A socket that libpq finds as `<folder>/.s.PGSQL.<port>`, or loopback
    on Windows, where Python has no Unix sockets."""
    if sys.platform == "win32":
        listener = socket.create_server(("127.0.0.1", 0))
        return listener, {"host": "127.0.0.1", "port": str(listener.getsockname()[1])}
    first = 20_000 + os.getpid() % 20_000
    for port in range(first, first + NAMES_TRIED):
        path = os.path.join(folder, f".s.PGSQL.{port}")
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            listener.bind(path)
        except OSError as error:
            listener.close()
            if error.errno == errno.EADDRINUSE:
                continue
            raise
        listener.listen(CONNECTIONS)
        return listener, {"host": folder, "port": str(port)}
    raise OSError(f"no free socket name in {folder}")


def server(folder: str) -> Server:
    """The server of this process, which listens in `folder`."""
    with _start:
        if not _server:
            listener, conninfo = _listen(folder)
            _server.append(Server(listener, conninfo))
        return _server[0]


def running() -> Server | None:
    return _server[0] if _server else None
