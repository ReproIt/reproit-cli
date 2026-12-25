"""Replays a Lambda capture: `python -m reproit.lambda_run app.handler`, as the `[app] command`
that `reproit` runs. An HTTP capture is served on `$PORT`, and a job runs once."""

from __future__ import annotations

import base64
import http
import importlib
import io
import json
import os
import sys
import traceback
from collections.abc import Iterable
from types import SimpleNamespace
from typing import Any
from wsgiref.simple_server import WSGIRequestHandler, make_server

from . import ReproItWsgiMiddleware, _event, _job, _tape, capture_now, install, record_value
from ._asgi import NO_REPLAY_DATA
from ._jobs import _exit
from ._lambda import BATCH_REASON, CONTEXT_FIELDS, Handler, batch_failed

_REPLAY_TIME_LEFT_MS = 300_000  # Fixed, so that a handler takes the same path in each replay.


def _context() -> SimpleNamespace:
    fields = record_value("lambda:context", lambda: dict.fromkeys(CONTEXT_FIELDS))
    return SimpleNamespace(
        **fields,
        client_context=None,
        identity=None,
        get_remaining_time_in_millis=lambda: _REPLAY_TIME_LEFT_MS,
    )


def _response(result: Any) -> tuple[int, list[tuple[str, str]], bytes]:
    """The HTTP response that API Gateway makes of a handler result."""
    if not (isinstance(result, dict) and "statusCode" in result):
        body = result if isinstance(result, str) else json.dumps(result)
        return 200, [("content-type", "application/json")], body.encode()
    headers = [(str(k), str(v)) for k, v in (result.get("headers") or {}).items()]
    multi = (result.get("multiValueHeaders") or {}).items()
    headers += [(str(k), str(v)) for k, values in multi for v in values]
    headers += [("set-cookie", str(c)) for c in result.get("cookies") or []]
    text = result.get("body") or ""
    data = base64.b64decode(text) if result.get("isBase64Encoded") else str(text).encode()
    hop = {"connection", "keep-alive", "transfer-encoding", "upgrade", "content-length"}
    return int(result["statusCode"]), [h for h in headers if h[0].lower() not in hop], data


def _app(handler: Handler) -> Any:
    def app(environ: dict[str, Any], start_response: Any) -> Iterable[bytes]:
        rest: dict[str, Any] = record_value("lambda:event", dict)
        names: list[str] = record_value("lambda:header_names", list)
        headers = {
            k.removeprefix("HTTP_").lower().replace("_", "-"): str(v)
            for k, v in environ.items()
            if k.startswith("HTTP_") or k in ("CONTENT_TYPE", "CONTENT_LENGTH")
        }
        body = environ["wsgi.input"].read(int(environ.get("CONTENT_LENGTH") or 0))
        event = _event.rebuild(rest, names, headers, environ.get("QUERY_STRING", ""), body)
        status, sent, data = _response(handler(event, _context()))
        phrase = next((s.phrase for s in http.HTTPStatus if s == status), "Status")
        start_response(f"{status} {phrase}", sent)
        return [data]

    return app


def _run_job(name: str, handler: Handler) -> None:
    run, event = _job._begin(name, None, {}, lambda payload: payload)
    if run is None:
        raise SystemExit(f"reproit: replay of job {name!r} failed: {NO_REPLAY_DATA}")
    # The engine has the outcome of a failed job, so the process still ends with 0.
    try:
        with _job._in_op(run) as done:
            done(result := handler(event, _context()))
            if batch_failed(result):
                capture_now(BATCH_REASON)
    except BaseException:
        traceback.print_exc()


class _Quiet(WSGIRequestHandler):
    def parse_request(self) -> bool:
        """`wsgiref` does not decode a chunked body, which replay sends when the event had one."""
        if not super().parse_request():
            return False
        if "chunked" in self.headers.get("Transfer-Encoding", "").lower():
            body = b""
            while size := int(self.rfile.readline().split(b";")[0], 16):
                body += self.rfile.read(size)
                self.rfile.readline()
            self.rfile = io.BufferedReader(io.BytesIO(body))
            self.headers["Content-Length"] = str(len(body))
        return True

    def log_message(self, *args: Any) -> None:
        pass


def _load(target: str) -> Handler:
    module, _, name = target.rpartition(".")
    handler = getattr(importlib.import_module(module.replace("/", ".")), name)
    return handler  # type: ignore[no-any-return]


def main() -> None:
    if len(sys.argv) != 2 or "." not in sys.argv[1]:
        raise SystemExit("usage: python -m reproit.lambda_run module.handler")
    _tape.runner = True
    install()  # Before the import, which may bind `time` or `uuid4`.
    # Replay answers AWS calls, so the SDK needs no real credentials and must trust the proxy.
    for name in ("AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"):
        os.environ.setdefault(name, "reproit")
    if bundle := os.environ.get("SSL_CERT_FILE"):
        os.environ.setdefault("AWS_CA_BUNDLE", bundle)
    sys.path.insert(0, os.getcwd())
    handler = _load(sys.argv[1])
    if job := os.environ.get("REPROIT_REPLAY_JOB"):
        _run_job(job, handler)
        _exit(0)
    app = ReproItWsgiMiddleware(_app(handler))
    with make_server("127.0.0.1", int(os.environ["PORT"]), app, handler_class=_Quiet) as server:
        server.serve_forever()


if __name__ == "__main__":
    main()
