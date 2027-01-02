"""The messages of an asyncpg connection to the proxy. A relay to a real Postgres stands in for the
proxy and notes them, because Postgres ignores the hold too."""

# ruff: noqa: F811  (the `server` fixture is imported and then named)
from __future__ import annotations

import asyncio
import json
import re
import struct
from collections.abc import AsyncIterator, Awaitable, Callable
from concurrent.futures import ThreadPoolExecutor
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

import asyncpg
import pytest
from nacl.bindings import crypto_aead_xchacha20poly1305_ietf_decrypt as xchacha_open

import reproit
from reproit import _op
from test_carry_over import readable
from test_django_db import configure, server  # noqa: F401
from test_e2e import SDK, fetch, init_project, offline, record_stats, run_proxy, stack
from test_e2e import reproit as reproit_cli

__all__ = ["stack"]  # A fixture.

Server = tuple[str, Any]
SQL = "SELECT $1::text || 'x'"
A, B = "aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb"


@pytest.fixture(autouse=True, scope="module")
def django_settings() -> None:
    configure()  # The `server` fixture closes the Django connections.


class Relay:
    """`sent` has each message of the app after its startup, as a tag and a body."""

    def __init__(self, dsn: str) -> None:
        self._dsn = urlsplit(dsn)
        self.sent: list[tuple[str, bytes]] = []
        self.address = self.dsn = ""

    async def __aenter__(self) -> Relay:
        self._server = await asyncio.start_server(self._serve, "127.0.0.1", 0)
        self.address = f"127.0.0.1:{self._server.sockets[0].getsockname()[1]}"
        netloc = f"{self._dsn.netloc.rsplit('@', 1)[0]}@{self.address}"
        self.dsn = self._dsn._replace(netloc=netloc, query="sslmode=disable").geturl()
        return self

    async def __aexit__(self, *error: object) -> None:
        self._server.close()

    async def _serve(self, reader: Any, writer: Any) -> None:
        up_reader, up_writer = await asyncio.open_connection(self._dsn.hostname, self._dsn.port)
        await asyncio.gather(self._app(reader, up_writer), self._back(up_reader, writer))

    async def _back(self, reader: Any, writer: Any) -> None:
        while data := await reader.read(65536):
            writer.write(data)
        writer.close()

    async def _app(self, reader: Any, writer: Any) -> None:
        try:
            head = await reader.readexactly(4)
            writer.write(head + await reader.readexactly(struct.unpack("!I", head)[0] - 4))
            while True:
                head = await reader.readexactly(5)
                body = await reader.readexactly(struct.unpack("!I", head[1:])[0] - 4)
                self.sent.append((chr(head[0]), body))
                writer.write(head + body)
        except (asyncio.IncompleteReadError, ConnectionError):
            writer.close()

    def take(self) -> list[tuple[str, bytes]]:
        taken, self.sent = self.sent, []
        return taken


def tags(messages: list[tuple[str, bytes]]) -> str:
    return "".join(tag for tag, _ in messages)


def holds(messages: list[tuple[str, bytes]]) -> list[str]:
    return [
        body.decode().removeprefix("reproit:hold=")
        for tag, body in messages
        if tag == "d" and body.startswith(b"reproit:")
    ]


@asynccontextmanager
async def in_op(op_id: str) -> AsyncIterator[None]:
    token = _op.context.set(_op.Op(op_id, None, "t" * 32))
    try:
        yield
    finally:
        _op.context.reset(token)


def run(
    server: Server,
    monkeypatch: pytest.MonkeyPatch,
    body: Callable[[Relay, Any], Awaitable[None]],
    proxy: str | None = None,
    loop: Callable[[], asyncio.AbstractEventLoop] | None = None,
) -> None:
    async def main() -> None:
        async with Relay(server[0]) as relay:
            monkeypatch.setenv("REPROIT_POSTGRES_PROXY", relay.address if proxy is None else proxy)
            kind = reproit.AsyncpgConnection  # type: ignore[attr-defined]
            conn = await asyncpg.connect(relay.dsn, connection_class=kind)
            relay.take()
            try:
                await body(relay, conn)
            finally:
                await conn.close()

    with asyncio.Runner(loop_factory=loop) as runner:
        runner.run(main())


def test_a_warm_statement_is_one_round_trip_for_each_op(
    server: Server, monkeypatch: pytest.MonkeyPatch
) -> None:
    async def body(relay: Relay, conn: Any) -> None:
        async with in_op(A):
            assert await conn.fetchval(SQL, "a") == "ax"
        cold = relay.take()
        assert (tags(cold), holds(cold)) == ("dPDHBES", [A]) and b"reproit:" not in cold[1][1]
        for op in (B, A):  # The same statement, with no prepare.
            async with in_op(op):
                assert await conn.fetchval(SQL, "b") == "bx"
                warm = relay.take()
                assert (tags(warm), holds(warm)) == ("dBES", [op])
                assert await conn.fetchrow(SQL, "c")
                assert tags(relay.take()) == "BES"  # The hold is set already.
        assert await conn.fetchval(SQL, "d") == "dx"
        outside = relay.take()
        assert (tags(outside), holds(outside)) == ("dBES", [""])
        await conn.fetchval(SQL, "e")
        assert tags(relay.take()) == "BES"

    run(server, monkeypatch, body)


def test_a_shared_prepared_statement_and_its_cursor_name_each_op(
    server: Server, monkeypatch: pytest.MonkeyPatch
) -> None:
    async def body(relay: Relay, conn: Any) -> None:
        stmt = await conn.prepare("SELECT generate_series(1, $1::int)")
        assert tags(relay.take()) == "PDH"
        for op in (A, B):
            async with in_op(op):
                assert len(await stmt.fetch(3)) == 3
                ran = relay.take()
                assert (tags(ran), holds(ran)) == ("dBES", [op])
                async with conn.transaction():
                    cursor = await stmt.cursor(3)
                    assert len(await cursor.fetch(2)) == 2
                    async for _ in stmt.cursor(2, prefetch=1):
                        pass
                inside = relay.take()
                assert "P" not in tags(inside) and holds(inside) == []
                # BEGIN and COMMIT are simple queries, which keep their tag.
                queries = [text for tag, text in inside if tag == "Q"]
                assert [q.startswith(f"/*reproit:{op}*/ ".encode()) for q in queries] == [True] * 2

    run(server, monkeypatch, body)


@pytest.mark.parametrize("proxy", ["", "127.0.0.1:1"])
def test_another_server_gets_the_tag_in_the_sql(
    server: Server, monkeypatch: pytest.MonkeyPatch, proxy: str
) -> None:
    async def body(relay: Relay, conn: Any) -> None:
        stmt = None
        for op in (A, B):
            async with in_op(op):
                assert await conn.fetchval(SQL, "a") == "ax"
                stmt = stmt or await conn.prepare("SELECT 1")
                await stmt.fetch()
                sent = relay.take()
                parsed = [text for tag, text in sent if tag == "P"]
                assert "d" not in tags(sent) and len(parsed) == 2
                assert all(f"/*reproit:{op}*/ ".encode() in text for text in parsed)

    run(server, monkeypatch, body, proxy=proxy)


def test_no_hold_goes_out_while_a_reply_is_due(
    server: Server, monkeypatch: pytest.MonkeyPatch
) -> None:
    async def body(relay: Relay, conn: Any) -> None:
        gate = asyncio.Event()

        async def rows() -> AsyncIterator[bytes]:
            yield b"1\n"
            await gate.wait()
            yield b"2\n"

        async def copy() -> str:
            async with in_op(A):
                return await conn.copy_to_table("held", source=rows())

        async with in_op(A):
            await conn.execute("CREATE TEMP TABLE held (n int)")
            await conn.fetchval(SQL, "a")
        running = asyncio.create_task(copy())
        while "d" not in tags(relay.sent[-2:]):
            await asyncio.sleep(0.01)
        async with in_op(B):
            for call in (conn.fetchval(SQL, "b"), conn.execute("SELECT 1")):
                with pytest.raises(asyncpg.InterfaceError, match="another operation"):
                    await call
        gate.set()
        assert await running == "COPY 2"
        sent = relay.take()
        copied = sent[tags(sent).index("Q", tags(sent).index("BES") + 3) :]
        assert holds(copied) == [] and "P" not in tags(copied)
        async with in_op(B):
            assert await conn.copy_records_to_table("held", records=[(3,)]) == "COPY 1"
            out: list[bytes] = []

            async def sink(data: bytes) -> None:
                out.append(data)

            await conn.copy_from_query("SELECT n FROM held ORDER BY n", output=sink)
            assert b"".join(out) == b"1\n2\n3\n"
            assert await conn.fetchval(SQL, "c") == "cx"

    run(server, monkeypatch, body)


def test_the_hold_after_a_cancelled_statement_waits_for_its_replies(
    server: Server, monkeypatch: pytest.MonkeyPatch
) -> None:
    async def body(relay: Relay, conn: Any) -> None:
        async with in_op(A):
            with pytest.raises(TimeoutError):
                await conn.fetch("SELECT pg_sleep($1)", 5, timeout=0.2)
        relay.take()
        async with in_op(B):
            assert await conn.fetchval(SQL, "b") == "bx"
        assert holds(relay.take()) == [B]

    run(server, monkeypatch, body)


def test_type_lookups_schema_reload_and_pool_release(
    server: Server, monkeypatch: pytest.MonkeyPatch
) -> None:
    async def main() -> None:
        async with Relay(server[0]) as relay:
            monkeypatch.setenv("REPROIT_POSTGRES_PROXY", relay.address)
            kind = reproit.AsyncpgConnection  # type: ignore[attr-defined]
            async with asyncpg.create_pool(
                relay.dsn, min_size=1, max_size=1, connection_class=kind
            ) as pool:
                for op in (A, B):
                    async with in_op(op), pool.acquire() as conn:
                        relay.take()
                        await conn.reload_schema_state()
                        assert await conn.fetchval("SELECT $1::int[]", [1]) == [1]
                        looked_up = relay.take()
                        # No op owns the lookup of `int[]`. The statement after it has one.
                        lookup = next(i for i, (_, b) in enumerate(looked_up) if b"pg_type" in b)
                        assert holds(looked_up[:lookup])[-1:] in ([""], [])
                        assert holds(looked_up[lookup:]) == [op]
                    reset = relay.take()
                    assert "d" not in tags(reset)
                    assert reset[-1][1].startswith(f"/*reproit:{op}*/ ".encode())
                async with pool.acquire() as conn:  # No op: the hold of B ends.
                    await conn.fetchval("SELECT 1")
                    assert holds(relay.take()) == [""]

    asyncio.run(main())


def test_uvloop_connections_hold_too(server: Server, monkeypatch: pytest.MonkeyPatch) -> None:
    uvloop = pytest.importorskip("uvloop")

    async def body(relay: Relay, conn: Any) -> None:
        async with in_op(A):
            assert await conn.fetchval(SQL, "a") == "ax"
        assert holds(relay.take()) == [A]

    run(server, monkeypatch, body, loop=uvloop.new_event_loop)


def capture_text(project: Path, cid: str) -> tuple[str, list[dict[str, Any]]]:
    """All of a capture as readable text, and its effects."""
    key = bytes.fromhex((project / ".reproit/local.key").read_text().strip())
    sealed = (project / f".reproit/captures/{cid}.cap").read_bytes()
    capture = json.loads(xchacha_open(sealed[29:], None, sealed[5:29], key))
    return readable(capture), capture["effects"]


@pytest.mark.parametrize("tls", ["disable", "require"])
def test_shared_statements_keep_the_rows_of_their_own_request(
    tmp_path: Path, stack: tuple[dict[str, str], Callable[[], None]], tls: str
) -> None:
    urls, stop_upstreams = stack
    source = (SDK / "tests/fixtures/hold_app.py").read_text()
    project, env = init_project(tmp_path, urls, source, dedup=False)
    env = {**env, "PG_SSL": tls}
    if tls == "require":
        # The test Postgres has no TLS. The proxy then offers it to the app only with this.
        config = project / ".reproit/config.toml"
        config.write_text(config.read_text().replace("[proxy]", '[proxy]\npostgres_tls = "off"'))
    count = 120

    def drive(port: int) -> None:
        with ThreadPoolExecutor(16) as pool:
            codes = list(pool.map(lambda n: fetch(port, f"/r/{n}"), range(count)))
        assert codes == [500 if n % 3 == 0 else 200 for n in range(count)], codes

    stats = record_stats(run_proxy(project, env, drive))
    dropped = {k: v for k, v in stats.items() if k.startswith("dropped") and v}
    assert (stats["captures"], dropped) == (count // 3, {}), stats
    bugs = json.loads(reproit_cli(project, "bugs", "--json", env=env).stdout)["bugs"]
    runs: list[bool] = []  # For each run of the pooled statement, whether it had a prepare.
    for bug in bugs:
        n = bug["target"].rsplit("/", 1)[1]
        text, effects = capture_text(project, bug["id"])
        assert set(re.findall(r"m\d+x", text)) == {f"m{n}x"}, bug["target"]
        for row in ("pooled", "cursor1", "cursor3", "shared"):
            assert f"m{n}x:{row}" in text, (bug["target"], row)
        for effect in effects:
            steps = effect["call"]["postgres"]["steps"]
            if any(s["execute"] and ":pooled" in s["sql"] for s in steps):
                runs.append(any(not s["execute"] for s in steps))
    # Three runs in each request. Only a new connection or a schema reload prepares.
    assert len(runs) == count and sum(runs) < len(runs) // 4, (sum(runs), len(runs))
    stop_upstreams()
    offline_env = {**offline(env), "PG_SSL": "disable"}  # Replay offers no TLS.
    for bug in bugs[:3]:
        out = reproit_cli(project, bug["id"], "--json", env=offline_env)
        report = json.loads(out.stdout)
        assert (report["result"], report["upstream_sockets"]) == ("still_fails", 0), report
