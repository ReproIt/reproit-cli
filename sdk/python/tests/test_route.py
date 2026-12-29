"""HTTP calls that would go around the proxy of `reproit`: urllib3 and a direct connection."""

from __future__ import annotations

import http.client
import http.server
import threading
from collections.abc import Iterator
from typing import Any

import pytest
import urllib3

from reproit import _hooks, _op, _route

OP = "0123456789abcdef"


class Server(http.server.ThreadingHTTPServer):
    """A server or a proxy. It answers with its name and keeps the target of each request."""

    def __init__(self, name: str) -> None:
        self.name, self.targets = name, list[str]()
        super().__init__(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.serve_forever, daemon=True).start()

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.server_port}"


class Handler(http.server.BaseHTTPRequestHandler):
    server: Server

    def do_GET(self) -> None:
        self.server.targets.append(self.path)
        body = f"{self.server.name} {self.headers.get(_hooks.HEADER)}".encode()
        self.send_response(200)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_: Any) -> None:
        pass


@pytest.fixture
def servers(monkeypatch: pytest.MonkeyPatch) -> Iterator[tuple[Server, Server]]:
    _hooks.install_hooks()
    proxy, real = Server("proxy"), Server("real")
    monkeypatch.setenv("REPROIT_CONTROL", "127.0.0.1:1")
    monkeypatch.setenv("HTTP_PROXY", proxy.url)
    monkeypatch.setenv("NO_PROXY", "")
    monkeypatch.setenv("no_proxy", "")
    monkeypatch.setattr(_route, "_warned", False)
    yield proxy, real
    for server in (proxy, real):
        server.shutdown()
        server.server_close()


def in_op(replay: bool, call: Any) -> Any:
    token = _op.context.set(_op.Op(OP, {} if replay else None, "t" * 32))
    try:
        return call()
    finally:
        _op.context.reset(token)


@pytest.mark.parametrize("replay", [False, True])
def test_a_plain_urllib3_pool_goes_through_the_proxy(
    servers: tuple[Server, Server], replay: bool
) -> None:
    proxy, real = servers
    pool = urllib3.PoolManager(headers={"x-app": "1"})
    for _ in range(2):
        reply = in_op(replay, lambda: pool.request("GET", f"{real.url}/fx", fields={"ref": "a"}))
        assert reply.data.decode() == f"proxy {OP}"
    assert proxy.targets == [f"{real.url}/fx?ref=a"] * 2
    assert real.targets == []


def test_urllib3_keeps_its_route_without_reproit_and_for_no_proxy(
    servers: tuple[Server, Server], monkeypatch: pytest.MonkeyPatch
) -> None:
    proxy, real = servers
    pool = urllib3.PoolManager()
    monkeypatch.setenv("NO_PROXY", "127.0.0.1")
    monkeypatch.setenv("no_proxy", "127.0.0.1")
    assert pool.request("GET", real.url).data == b"real None"
    monkeypatch.delenv("REPROIT_CONTROL")
    monkeypatch.setenv("no_proxy", "")
    assert pool.request("GET", real.url).data == b"real None"
    assert proxy.targets == []


def test_an_own_proxy_of_the_app_stays(servers: tuple[Server, Server]) -> None:
    proxy, real = servers
    own = urllib3.ProxyManager(real.url)
    assert own.request("GET", "http://shop.test/a").data == b"real None"
    assert (proxy.targets, real.targets) == ([], ["http://shop.test/a"])


def direct(port: int) -> bytes:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        conn.request("GET", "/direct")
        return conn.getresponse().read()
    finally:
        conn.close()


def test_a_direct_call_warns_once_in_record(
    servers: tuple[Server, Server], capsys: pytest.CaptureFixture[str]
) -> None:
    _, real = servers
    for _ in range(2):
        assert in_op(False, lambda: direct(real.server_port)) == f"real {OP}".encode()
    err = capsys.readouterr().err
    assert err.count("WARNING: an HTTP call to 127.0.0.1 goes around the proxy") == 1


def test_a_direct_call_is_refused_in_replay(servers: tuple[Server, Server]) -> None:
    proxy, real = servers
    with pytest.raises(ConnectionRefusedError, match="replay refused a direct HTTP call"):
        in_op(True, lambda: direct(real.server_port))
    assert real.targets == []
    assert in_op(True, lambda: direct(proxy.server_port)) == f"proxy {OP}".encode()
