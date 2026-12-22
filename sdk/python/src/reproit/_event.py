"""Lambda events: which are HTTP requests, the request each one holds, and its rebuild for replay.
API Gateway REST (v1), HTTP API (v2), Function URL, and ALB events are HTTP."""

from __future__ import annotations

import base64
import binascii
from typing import Any
from urllib.parse import parse_qsl, quote, urlencode

_PATH_SAFE = "/%:@!$&'()*+,;=-._~"
# The capture holds these as the request, where redaction reads them by their structure.
_INBOUND = [
    "body",
    "headers",
    "multiValueHeaders",
    "cookies",
    "rawQueryString",
    "queryStringParameters",
    "multiValueQueryStringParameters",
]


def is_http(event: Any) -> bool:
    if not isinstance(event, dict) or not isinstance(context := event.get("requestContext"), dict):
        return False
    if event.get("version") == "2.0":
        http = context.get("http")
        return isinstance(http, dict) and isinstance(http.get("method"), str)
    return isinstance(event.get("httpMethod"), str) and isinstance(event.get("path"), str)


def _headers(event: dict[str, Any]) -> list[tuple[str, str]]:
    """The header pairs with the names as the event has them."""
    if multi := event.get("multiValueHeaders"):
        return [(k, v) for k, values in multi.items() for v in values]
    pairs = list((event.get("headers") or {}).items())
    if cookies := event.get("cookies"):
        pairs.append(("cookie", "; ".join(cookies)))
    return pairs


def _query(event: dict[str, Any]) -> str:
    if event.get("version") == "2.0":
        return str(event.get("rawQueryString") or "")
    multi = event.get("multiValueQueryStringParameters")
    params = multi or event.get("queryStringParameters") or {}
    if "elb" in event["requestContext"]:  # ALB passes them as received, still encoded.
        pairs = [(k, v) for k, vs in params.items() for v in (vs if multi else [vs])]
        return "&".join(f"{k}={v}" for k, v in pairs)
    return urlencode(params, doseq=True)


def request_of(event: dict[str, Any]) -> tuple[dict[str, Any], bytes]:
    """The capture request without its body, and the body bytes. Raises on a malformed event."""
    if event.get("version") == "2.0":
        method, path = event["requestContext"]["http"]["method"], event["rawPath"]
    else:
        method, path = event["httpMethod"], quote(event["path"], safe=_PATH_SAFE)
    body = event.get("body") or ""
    try:
        data = base64.b64decode(body) if event.get("isBase64Encoded") else body.encode()
    except (binascii.Error, AttributeError) as err:
        raise ValueError("malformed event body") from err
    query = _query(event)
    request = {
        "method": str(method).upper(),
        "target": f"{path}?{query}" if query else path,
        "headers": [[str(k).lower(), str(v)] for k, v in _headers(event)],
    }
    return request, data


def scrubbed(event: dict[str, Any]) -> tuple[dict[str, Any], list[str]]:
    """The rest of the event, and the header names, both kept as recorded values."""
    rest = {k: v for k, v in event.items() if k not in _INBOUND}
    return rest, list(dict.fromkeys(str(k) for k, _ in _headers(event)))


def rebuild(
    rest: dict[str, Any],
    names: list[str],
    headers: dict[str, str],
    query: str,
    body: bytes,
) -> dict[str, Any]:
    """The event again, from the recorded rest and the replayed HTTP request. `headers` has
    lowercase names."""
    event = dict(rest)
    v2 = event.get("version") == "2.0"
    kept = {n: headers[n.lower()] for n in names if n.lower() in headers}
    if v2:
        if cookie := kept.pop("cookie", None):
            event["cookies"] = cookie.split("; ")
        event["headers"] = kept
        event["rawQueryString"] = query
    else:
        event["headers"] = kept
        event["multiValueHeaders"] = {k: [v] for k, v in kept.items()}
    if query:
        alb = "elb" in event.get("requestContext", {})
        pairs = (
            [(k, v) for k, _, v in (p.partition("=") for p in query.split("&"))]
            if alb
            else parse_qsl(query, keep_blank_values=True)
        )
        multi: dict[str, list[str]] = {}
        for key, value in pairs:
            multi.setdefault(key, []).append(value)
        event["queryStringParameters"] = {k: ",".join(v) if v2 else v[-1] for k, v in multi.items()}
        if not v2:
            event["multiValueQueryStringParameters"] = multi
    if body:
        binary = bool(event.get("isBase64Encoded"))
        try:
            text = None if binary else body.decode()
        except UnicodeDecodeError:
            text = None
        event["isBase64Encoded"] = text is None
        event["body"] = base64.b64encode(body).decode() if text is None else text
    return event
