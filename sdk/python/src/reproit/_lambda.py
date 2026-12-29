"""`wrap_lambda`: in process capture of a failed Lambda invocation, with no proxy sidecar.

The capture is redacted, sealed with `REPROIT_KEY`, and uploaded to Repro It Cloud before the
handler returns, because Lambda freezes the process after that. Every error here fails open: the
result or exception of the handler never changes."""

from __future__ import annotations

import contextlib
import contextvars
import json
import os
import threading
import time
from collections.abc import Callable, Iterable
from typing import Any
from urllib.error import HTTPError
from urllib.request import HTTPRedirectHandler, Request, build_opener

from . import _event, _http_tap, _op, _tape
from ._capture import TIMEZONE, body_of, dumps, metadata, route_shape, seal, valid
from ._client import VERSION
from ._error import error_identity, watch_frameworks
from ._hooks import install_hooks
from ._redact import Redactor, mask

DEFAULT_CLOUD = "https://cloud.reproit.com"
BATCH_REASON = "the batch response reports failed items"
FREEZE_MARGIN_S = 0.5
MAX_SHAPES = 1_000
# What to do when the Cloud API refuses the upload. Storage refusals are not about the API key.
REFUSALS = {
    401: "REPROIT_API_KEY is invalid or revoked (401). Create a new key at {url}/app/settings.",
    402: "this org has no Team subscription (402), so captures are not uploaded. "
    "Subscribe at {url}/app/settings.",
    403: "a ci key cannot upload captures (403). Use an ingest key in production.",
}
CONTEXT_FIELDS = [
    "aws_request_id",
    "function_name",
    "function_version",
    "invoked_function_arn",
    "memory_limit_in_mb",
    "log_group_name",
    "log_stream_name",
]

Handler = Callable[[Any, Any], Any]


def batch_failed(result: Any) -> bool:
    return isinstance(result, dict) and bool(result.get("batchItemFailures"))


def _shapes(url: str) -> str | None:
    """The scheme and database of a backend URL, as `Capture::backend_env` keeps them."""
    scheme, mark, rest = url.partition("://")
    if not mark:
        return None
    path = rest.split("?")[0].split("#")[0].partition("/")[2]
    return f"{scheme}:///{'' if ':' in path or '@' in path else path}"


class _NoRedirect(HTTPRedirectHandler):
    """A redirect would send the API key to another place, so a 3xx is a failed upload."""

    def redirect_request(self, *args: Any) -> None:
        return None


class _Recorder:
    """The options and the cooldown state of one wrapped handler."""

    def __init__(
        self,
        service: str | None,
        cloud_url: str | None,
        timeout_secs: float,
        cooldown_secs: float,
        ignore_paths: Iterable[str],
        internal_hosts: Iterable[str],
        headers: Iterable[str],
        fields: Iterable[str],
        job_name: str | None,
    ) -> None:
        self.service, self.timeout_secs, self.cooldown_secs = service, timeout_secs, cooldown_secs
        env = os.environ
        self.cloud = (cloud_url or env.get("REPROIT_CLOUD_URL") or DEFAULT_CLOUD).rstrip("/")
        self.api_key = _tape.secret("REPROIT_API_KEY")
        self.key = bytes.fromhex(_tape.secret("REPROIT_KEY"))
        self.ignore_paths = frozenset(ignore_paths)
        self.internal_hosts = frozenset(h.lower() for h in internal_hosts)
        self.headers, self.fields = list(headers), list(fields)
        name = job_name or env.get("AWS_LAMBDA_FUNCTION_NAME") or "lambda"
        self.job_name = name if _op.valid_value_name(name) else "lambda"
        self._seen: dict[tuple[Any, ...], float] = {}
        self._lock = threading.Lock()

    def begin(self, event: Any, context: Any) -> tuple[_tape.Tape, dict[str, Any]] | None:
        """The tape of an invocation and its inbound part, or None to run it unrecorded."""
        watch_frameworks()
        inbound: dict[str, Any]
        trace = parent = None
        if http := _event.is_http(event):
            request, body = _event.request_of(event)
            if request["target"].split("?")[0] in self.ignore_paths:
                return None
            if len(body) > _op.MAX_BODY_BYTES:
                return None
            headers = dict(request["headers"])
            trace = _op.valid_id(headers.get(_op.TRACE_HEADER))
            parent = _op.valid_id(headers.get(_op.PARENT_HEADER))
            inbound = {"request": {**request, "body": body_of(body)}}
        else:
            payload = json.dumps(event, allow_nan=False, ensure_ascii=False)
            if len(payload.encode()) > _op.MAX_BODY_BYTES:
                return None
            request = {"method": "JOB", "target": f"/{self.job_name}", "headers": []}
            inbound = {"request": {**request, "body": {"text": ""}}}
            inbound["job"] = {"name": self.job_name, "payload": {"text": payload}}
        if parent:
            inbound["parent_op_id"] = parent
        tape = _tape.Tape(trace or os.urandom(16).hex(), self.internal_hosts)
        if http:
            rest, names = _event.scrubbed(event)
            tape.record_value("lambda:event", lambda: rest)
            tape.record_value("lambda:header_names", lambda: names)
        fields = {f: getattr(context, f, None) for f in CONTEXT_FIELDS}
        tape.record_value("lambda:context", lambda: fields)
        return tape, inbound

    def _shape(self, capture: dict[str, Any]) -> tuple[Any, ...]:
        """Made before redaction, whose placeholders differ in every capture."""
        request, outcome = capture["request"], capture["outcome"]
        kind = outcome["error"]["kind"] if outcome["error"] else None
        reason = outcome.get("capture_reason")
        return request["method"], route_shape(request["target"]), outcome["status"], kind, reason

    def _cooling(self, shape: tuple[Any, ...]) -> bool:
        with self._lock:
            last = self._seen.get(shape, -self.cooldown_secs)
        return self.cooldown_secs > 0 and time.monotonic() - last < self.cooldown_secs

    def _admit(self, shape: tuple[Any, ...]) -> bool:
        """One capture for each failure shape in each cooldown window."""
        if self.cooldown_secs <= 0:
            return True
        now = time.monotonic()
        with self._lock:
            if now - self._seen.get(shape, -self.cooldown_secs) < self.cooldown_secs:
                return False
            if len(self._seen) >= MAX_SHAPES:
                old = [k for k, t in self._seen.items() if now - t >= self.cooldown_secs]
                for key in old:
                    del self._seen[key]
            if len(self._seen) < MAX_SHAPES:
                self._seen[shape] = now
        return True

    def _capture(
        self, tape: _tape.Tape, inbound: dict[str, Any], status: int, error: Any
    ) -> dict[str, Any] | None:
        for finish in tape.finishers:
            finish()
        effects = [*tape.effects, *tape.support]
        if tape.lost or any(e["reply"] is None for e in effects):
            return None
        now = int(_op.real_time() * 1000)
        outcome = {"status": status, "error": error}
        if tape.reason is not None:
            outcome["capture_reason"] = tape.reason
        capture = {
            "format": 1,
            "id": f"f-{now:013d}-{os.urandom(4).hex()}",
            "recorded_at_ms": now,
            "op_id": tape.id,
            "status": "failed",
            **inbound,
            "outcome": outcome,
            "effects": tape.effects,
            "boot": [],
            "support": tape.support,
            "ticks": tape.sent_ticks(),
            "trace_id": tape.trace,
        }
        if self.service is not None:
            capture["service"] = self.service
        urls = ((n, _shapes(os.environ.get(n, ""))) for n in ("DATABASE_URL", "REDIS_URL"))
        if backends := {name: shape for name, shape in urls if shape}:
            capture["backend_env"] = backends
        # Lambda sets `:UTC`. Replay runs the app in this timezone.
        timezone = os.environ.get("TZ", "").lstrip(":") or "UTC"
        if TIMEZONE.fullmatch(timezone):
            capture["timezone"] = timezone
        return json.loads(dumps(capture))  # type: ignore[no-any-return]  # A private copy.

    def finish(
        self,
        tape: _tape.Tape,
        inbound: dict[str, Any],
        result: Any,
        error: Exception | None,
        context: Any,
    ) -> None:
        job = "job" in inbound
        status = 500 if error else 200
        if not job and not error and isinstance(result, dict) and "statusCode" in result:
            status = int(result["statusCode"])
        if job and not error and batch_failed(result) and tape.reason is None:
            tape.reason = BATCH_REASON
        if status < 500 and not error and tape.reason is None:
            return
        unhandled = tape.unhandled if status >= 500 else None
        identity = error_identity(error) if error else unhandled
        # One limit covers the redaction and the upload.
        budget = self.timeout_secs
        if remaining := getattr(context, "get_remaining_time_in_millis", None):
            budget = min(budget, remaining() / 1000 - FREEZE_MARGIN_S)
        if budget <= 0:
            return
        until = time.monotonic() + budget
        capture = self._capture(tape, inbound, status, identity)
        if capture is None:
            return
        shape = self._shape(capture)
        if self._cooling(shape):
            return
        Redactor(self.headers, self.fields, until).redact(capture)
        if not valid(capture) or time.monotonic() >= until or not self._admit(shape):
            return
        sealed = seal(self.key, dumps(capture).encode("utf-8", "replace"))
        if (left := until - time.monotonic()) > 0:
            self._upload(capture, sealed, left)

    def _upload(self, capture: dict[str, Any], sealed: bytes, budget: float) -> None:
        """The three calls of the CLI, all within `budget` seconds. urllib limits each socket
        wait only, so a thread that may outlive the deadline does them."""
        deadline = time.monotonic() + budget

        def call(url: str, method: str, data: bytes, auth: bool) -> bytes:
            headers = {
                "content-type": "application/json" if auth else "application/octet-stream",
                # The bot filter in front of Cloud answers 403 to the default of urllib.
                "user-agent": f"reproit-python/{VERSION}",
            }
            if auth:
                headers["authorization"] = f"Bearer {self.api_key}"
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError
            request = Request(url, data=data, headers=headers, method=method)
            with build_opener(_NoRedirect).open(request, timeout=left) as response:
                return bytes(response.read(65536))

        def send() -> None:
            _tape.muted.set(True)
            step = "upload-url"
            try:
                size = {"id": capture["id"], "size": len(sealed)}
                first = call(f"{self.cloud}/v1/captures/upload-url", "POST", dumps(size).encode(),
                             True)  # fmt: skip
                url = json.loads(first)["url"]
                if not str(url).startswith(("http://", "https://")):
                    raise ValueError("no presigned URL")
                step = "PUT"
                call(url, "PUT", sealed, False)
                step = "metadata"
                meta = dumps(metadata(capture, mask)).encode("utf-8", "replace")
                call(f"{self.cloud}/v1/captures", "POST", meta, True)
            except Exception as err:  # Cloud being away must never affect the function.
                code = err.code if isinstance(err, HTTPError) else None
                if code != 409 or step == "PUT":  # 409: Cloud has this capture already.
                    status = f"HTTP {code}" if code else "no HTTP status"
                    line = f"capture upload failed at {step} ({status})"
                    if step != "PUT" and code in REFUSALS:
                        line = REFUSALS[code].format(url=self.cloud)
                    _tape.warn("upload", line)

        thread = threading.Thread(target=contextvars.Context().run, args=(send,), daemon=True)
        thread.start()
        thread.join(budget)


def wrap_lambda(
    handler: Handler,
    *,
    service: str | None = None,
    cloud_url: str | None = None,
    timeout_secs: float = 5.0,  # A cold start on 128 MB needs more than 2 s.
    cooldown_secs: float = 60,
    ignore_paths: Iterable[str] = (),
    internal_hosts: Iterable[str] = (),
    headers: Iterable[str] = (),
    fields: Iterable[str] = (),
    job_name: str | None = None,
) -> Handler:
    """Wrap a Lambda `handler(event, context)`. An exception, a status of 500 or more, a failed
    `assert_invariant`, or failed batch items make an encrypted capture in Repro It Cloud.

    Without `REPROIT_KEY`, `REPROIT_API_KEY`, or the `serverless` extra, and under `reproit`
    (`REPROIT_CONTROL`), it returns `handler` itself."""
    if not _tape.enabled():
        _tape.warn_key_off()
        return handler
    try:
        recorder = _Recorder(service, cloud_url, timeout_secs, cooldown_secs, ignore_paths,
                             internal_hosts, headers, fields, job_name)  # fmt: skip
        install_hooks()
        _http_tap.install()
    except Exception:
        return handler

    def wrapped(event: Any, context: Any) -> Any:
        try:
            started = recorder.begin(event, context)
        except Exception:
            started = None
        if started is None:
            return handler(event, context)
        tape, inbound = started
        token = _op.context.set(tape)
        _tape.active.append(tape)
        result, error = None, None
        try:
            result = handler(event, context)
            return result
        except Exception as exc:
            error = exc
            raise
        except BaseException:
            tape.lose()
            raise
        finally:
            _tape.active.remove(tape)
            _op.context.reset(token)
            with contextlib.suppress(Exception):  # Fail open.
                recorder.finish(tape, inbound, result, error, context)
            tape.close()

    return wrapped


with_lambda = wrap_lambda
