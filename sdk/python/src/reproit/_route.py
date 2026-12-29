"""Sends HTTP calls through the proxy that `reproit` gives in the environment. A call that goes
around it is not recorded, and in replay it would reach the real server."""

from __future__ import annotations

import os
import sys
import urllib.parse
import urllib.request
import weakref
from typing import Any

from . import _op

_warned = False


def _proxy(scheme: str) -> str | None:
    """The proxy that `reproit` set for `scheme`. An app without `reproit` keeps its own routes."""
    if "REPROIT_CONTROL" not in os.environ:
        return None
    return os.environ.get(f"{scheme.upper()}_PROXY") or None


def check_route(op: _op.Op, host: str, port: int | None) -> None:
    """Called before a request goes out to `host`. Raises in replay when that is not the proxy."""
    global _warned
    proxies = [urllib.parse.urlsplit(p) for s in ("http", "https") if (p := _proxy(s))]
    if not op.tagging or not proxies or (host, port) in [(p.hostname, p.port) for p in proxies]:
        return
    if op.replay:
        raise ConnectionRefusedError(
            f"reproit: replay refused a direct HTTP call to {host}. It goes around the proxy, "
            "so it was not recorded. Make the client use HTTP_PROXY and HTTPS_PROXY."
        )
    if _warned or urllib.request.proxy_bypass_environment(host):  # type: ignore[attr-defined]
        return
    _warned = True
    print(
        f"reproit: WARNING: an HTTP call to {host} goes around the proxy and is not recorded. "
        "Make the client use HTTP_PROXY and HTTPS_PROXY.",
        file=sys.stderr,
    )


def route_urllib3() -> None:
    """A plain `urllib3.PoolManager` reads no proxy variable, so its calls go to a
    `ProxyManager` with the same settings. A manager with a proxy of its own is not changed."""
    try:
        import urllib3
    except ImportError:
        return

    real = urllib3.PoolManager.urlopen
    proxied: weakref.WeakKeyDictionary[Any, dict[str, Any]] = weakref.WeakKeyDictionary()

    def route(manager: Any, url: str) -> Any:
        parts = urllib.parse.urlsplit(url)
        if manager.proxy is not None or not (proxy := _proxy(parts.scheme or "http")):
            return None
        if urllib.request.proxy_bypass_environment(parts.hostname or ""):  # type: ignore[attr-defined]
            return None
        known = proxied.setdefault(manager, {})
        if proxy not in known:
            settings = dict(manager.connection_pool_kw)
            if "ca_certs" in settings and (bundle := os.environ.get("SSL_CERT_FILE")):
                # The proxy checks the server. The app must trust the CA of the proxy.
                settings["ca_certs"] = bundle
            known[proxy] = urllib3.ProxyManager(
                proxy, manager.pools._maxsize, manager.headers, **settings
            )
        return known[proxy]

    def urlopen(self: Any, method: str, url: str, redirect: bool = True, **kw: Any) -> Any:
        if (other := route(self, url)) is not None:
            return other.urlopen(method, url, redirect=redirect, **kw)
        return real(self, method, url, redirect=redirect, **kw)

    urllib3.PoolManager.urlopen = urlopen  # type: ignore[method-assign]
