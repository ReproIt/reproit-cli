"""Outbound HTTP through httpx: `Client` and `AsyncClient`, and the
top-level functions, which make a `Client`.

The hook wraps the transport that a client picks for each request, so the
client's own work (auth, redirects, cookies, event hooks, `elapsed`) runs as
it does with no SDK. Each request that goes to the network is one `http`
call: the method, the URL, the headers, and the body. The response is read
in full and recorded as the Node.js fetch hook records it: the status, the
headers, and the decoded body. In replay the request never leaves the
process: the transport gives the recorded response, and an error gives the
httpx exception of the recording.

The body is recorded decoded, so masking can read it. The headers keep
`content-encoding`, so the app sees the same headers in both modes. The
response that the app gets has an identity decoder, so the client does not
decode the body again.

The library's own work is driver work (decision 251), so its reads of the
environment and the clock are not the app's calls: making a client (the
proxy and certificate settings), the cookie jar, and the time that a
request takes (`Response.elapsed`). Then a fix that adds a request stops at
that request in replay, not at a clock read.
"""

from __future__ import annotations

import asyncio
import functools
import sys
import time
from types import ModuleType

from .. import hook

LIBRARIES = ("httpx",)


def _headers(pairs) -> list[list[str]]:
    """Header pairs with lower-case names, as the Node.js hook stores them."""
    return [[name.lower(), value] for name, value in pairs]


def _call(request) -> dict:
    headers = sorted(_headers(request.headers.multi_items()))
    body = hook.capture_body(request.content, request.headers.get("content-type"))
    url = str(request.url)
    return {
        "kind": "http",
        "call": {"method": request.method.upper(), "url": url, "headers": headers, "body": body},
    }


class _Shapes:
    """The httpx types that the hook makes, from the loaded library."""

    def __init__(self, httpx: ModuleType) -> None:
        self.httpx = httpx
        self.identity = sys.modules["httpx._decoders"].IdentityDecoder

    def served(self, status: int, headers, body: bytes, extensions=None):
        """A transport response that holds a decoded body."""
        response = self.httpx.Response(
            status, headers=headers, stream=self.httpx.ByteStream(body), extensions=extensions
        )
        # The body is decoded already. Without this the client decodes it again.
        response._decoder = self.identity()
        return response

    def recorded(self, response) -> tuple[dict, object]:
        """The recorded value and the response for the app, from a response
        that the real transport gave and that is read in full."""
        body = response.content
        headers = _headers(response.headers.multi_items())
        stored = hook.capture_body(body, response.headers.get("content-type"))
        if stored.get("encoding") == "digest":
            hook.mark_incomplete("an outbound response body is above its limit")
        value = {"status": response.status_code, "headers": headers, "body": stored}
        raw = response.headers.raw
        return value, self.served(response.status_code, raw, body, response.extensions)

    def from_recorded(self, recorded):
        body = hook.body_bytes(recorded["body"]) or b""
        headers = [(name, value) for name, value in recorded["headers"]]
        return self.served(int(recorded["status"]), headers, body)

    def error_from(self, recorded) -> BaseException:
        """The httpx exception of the recording. The client adds the request."""
        if isinstance(recorded, dict):
            kind = getattr(self.httpx, str(recorded.get("name")), None)
            if isinstance(kind, type) and issubclass(kind, self.httpx.RequestError):
                return kind(str(recorded.get("message", "")))
        return hook.error_from_json(recorded)

    async def pending(self, request):
        """A request pending at the crash never answers. Its read timeout
        still ends it, on the real clock of the loop (decision 240)."""
        loop = asyncio.get_running_loop()
        never = loop.create_future()
        timeout = (request.extensions.get("timeout") or {}).get("read")
        if timeout is None:
            await never
        timer = loop.call_later(timeout, never.set_result, None)
        try:
            await never
        finally:
            timer.cancel()
        raise self.httpx.ReadTimeout("timed out")


class _LiveTime:
    """The `time` module for httpx itself, whose reads are driver work."""

    def perf_counter(self) -> float:
        with hook.driver_work():
            return time.perf_counter()

    def __getattr__(self, name: str):
        return getattr(time, name)


class _Transport:
    """The transport of a `Client` for one request, with the hook around it."""

    def __init__(self, real, shapes: _Shapes) -> None:
        self.real = real
        self.shapes = shapes

    def handle_request(self, request):
        def live():
            response = self.real.handle_request(request)
            try:
                response.read()
            finally:
                response.close()
            return self.shapes.recorded(response)

        def call():
            request.read()
            return _call(request)

        return hook.effect_sync(
            call, live, self.shapes.from_recorded, error_from=self.shapes.error_from
        )


class _AsyncTransport:
    """The transport of an `AsyncClient` for one request, with the hook around it."""

    def __init__(self, real, shapes: _Shapes) -> None:
        self.real = real
        self.shapes = shapes

    async def handle_async_request(self, request):
        async def live():
            response = await self.real.handle_async_request(request)
            try:
                await response.aread()
            finally:
                await response.aclose()
            return self.shapes.recorded(response)

        await request.aread()
        return await hook.effect(
            lambda: _call(request),
            live,
            self.shapes.from_recorded,
            error_from=self.shapes.error_from,
            while_pending=lambda: self.shapes.pending(request),
        )


def _quiet(owner: type, name: str) -> None:
    """Runs a method of httpx as driver work."""
    real = getattr(owner, name)

    @functools.wraps(real)
    def quiet(*args, **kwargs):
        with hook.driver_work():
            return real(*args, **kwargs)

    setattr(owner, name, quiet)


def _hook_client(client: type, wrap: type, shapes: _Shapes) -> None:
    real_transport = client._transport_for_url

    def transport_for_url(self, url):
        transport = real_transport(self, url)
        return transport if hook.passthrough() else wrap(transport, shapes)

    client._transport_for_url = transport_for_url
    _quiet(client, "__init__")


def install(httpx: ModuleType) -> None:
    shapes = _Shapes(httpx)
    # The cookie jar of the standard library reads the clock for each request
    # and response. That is the library's work too.
    _quiet(httpx.Cookies, "extract_cookies")
    _quiet(httpx.Cookies, "set_cookie_header")
    # httpx 0.28 and later time a request in `_client`, earlier ones in `_utils`.
    for name in ("httpx._client", "httpx._utils"):
        module = sys.modules.get(name)
        if module is not None and getattr(module, "time", None) is time:
            module.time = _LiveTime()
    _hook_client(httpx.Client, _Transport, shapes)
    _hook_client(httpx.AsyncClient, _AsyncTransport, shapes)
