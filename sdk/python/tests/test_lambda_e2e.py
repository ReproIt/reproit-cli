"""Lambda capture with real Postgres, Redis, an HTTP mock, and a fake Cloud, then replayed
offline by the real `reproit` binary."""

from __future__ import annotations

import json
import os
import re
import socket
import subprocess
import sys
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import pytest
import redis

from fake_cloud import API_KEY, FakeCloud
from test_e2e import LIMIT_S, SDK, capture_calls, offline, reproit, stack  # noqa: F401

Stack = tuple[dict[str, str], Callable[[], None]]

# Invokes the function as Lambda does: one process, one event at a time.
INVOKE = """
import json, sys, types, app
context = types.SimpleNamespace(
    aws_request_id="req-1", function_name="orders", function_version="1",
    invoked_function_arn="arn:aws:lambda:eu-west-1:1:function:orders", memory_limit_in_mb="128",
    log_group_name="/aws/lambda/orders", log_stream_name="s",
    get_remaining_time_in_millis=lambda: 30000,
)
for event in json.load(sys.stdin):
    try:
        result = app.handler(event, context)
        print(result.get("statusCode", 200) if isinstance(result, dict) else result)
    except Exception as err:
        print(type(err).__name__)
"""
SECRETS = ("secret-bearer-123456", "hunter2-password", "query-token-987654", "sqs-key-5550001")


@pytest.fixture
def cloud() -> Iterator[FakeCloud]:
    fake = FakeCloud()
    yield fake
    fake.close()


def api_event(order_id: int) -> dict[str, Any]:
    token, password, query = SECRETS[:3]
    return {
        "version": "2.0",
        "rawPath": f"/orders/{order_id}",
        "rawQueryString": f"token={query}&v=1",
        "headers": {"authorization": f"Bearer {token}", "content-type": "application/json"},
        "requestContext": {"http": {"method": "POST", "sourceIp": "203.0.113.9"}},
        "pathParameters": {"id": str(order_id)},
        "body": json.dumps({"order_id": order_id, "password": password}),
        "isBase64Encoded": False,
    }


def sqs_event(order_id: int) -> dict[str, Any]:
    body = json.dumps({"order_id": order_id, "api_key": SECRETS[3]})
    return {"Records": [{"messageId": "m-1", "eventSource": "aws:sqs", "body": body}]}


def project_of(tmp_path: Path, urls: dict[str, str], source: str) -> tuple[Path, dict[str, str]]:
    project = tmp_path / "project"
    project.mkdir()
    (project / "app.py").write_text(source)
    env = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy")}
    command = [sys.executable, "-m", "reproit.lambda_run", "app.handler"]
    assert reproit(project, "init", "--", *command, env=env).returncode == 0
    config = project / ".reproit/config.toml"
    pattern = r'(control|http|postgres|redis) = "127\.0\.0\.1:\d+"'
    config.write_text(re.sub(pattern, r'\1 = "127.0.0.1:0"', config.read_text()))
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    return project, {**env, **urls, "PORT": str(port)}


def invoke(
    project: Path, env: dict[str, str], cloud: FakeCloud, events: list[dict[str, Any]]
) -> list[str]:
    """Run the events in one process with the Lambda environment. Returns each outcome."""
    lambda_env = {
        **env,
        "REPROIT_KEY": (project / ".reproit/local.key").read_text().strip(),
        "REPROIT_API_KEY": API_KEY,
        "REPROIT_CLOUD_URL": cloud.url,
    }
    out = subprocess.run(
        [sys.executable, "-c", INVOKE], cwd=project, env=lambda_env, text=True,
        input=json.dumps(events), capture_output=True, timeout=LIMIT_S,
    )  # fmt: skip
    assert out.returncode == 0, out.stderr
    return out.stdout.split()


def only_capture(project: Path, cloud: FakeCloud) -> str:
    """Put the one uploaded blob where the CLI looks for it. Returns its ID."""
    [(cid, sealed)] = cloud.blobs.items()
    captures = project / ".reproit/captures"
    captures.mkdir(exist_ok=True)
    (captures / f"{cid}.cap").write_bytes(sealed)
    assert [m["id"] for m in cloud.metas] == [cid]
    return cid


def replay_fix_check(project: Path, env: dict[str, str], cid: str, buggy: str, fix: str) -> None:
    old, new = fix.split(" => ")

    def replay() -> dict[str, Any]:
        out = reproit(project, cid, "--json", env=offline(env))
        report: dict[str, Any] = json.loads(out.stdout)
        assert report["upstream_sockets"] == 0, (report, out.stderr)
        return report

    report = replay()
    assert report["result"] == "still_fails", report
    assert report["error"]["kind"] == "TypeError", report
    (project / "app.py").write_text(buggy.replace(old, new))
    report = replay()
    assert report["result"] == "fixed", report
    assert reproit(project, "keep", cid, env=offline(env)).returncode == 0
    check = reproit(project, "check", env=offline(env))
    assert check.returncode == 0 and "PASS" in check.stdout, check.stdout
    (project / "app.py").write_text(buggy)
    check = reproit(project, "check", env=offline(env))
    assert check.returncode == 1 and "REGRESSION" in check.stdout, check.stdout


def plain_capture(project: Path, cid: str) -> str:
    from nacl.bindings import crypto_aead_xchacha20poly1305_ietf_decrypt as xchacha_open

    key = bytes.fromhex((project / ".reproit/local.key").read_text().strip())
    sealed = (project / f".reproit/captures/{cid}.cap").read_bytes()
    assert sealed.startswith(b"RPIT1")
    return xchacha_open(sealed[29:], None, sealed[5:29], key).decode()


FIX = "row[2] * rate => (row[2] or 0) * rate"


@pytest.mark.parametrize(
    "events",
    [
        pytest.param([api_event(7)], id="api-gateway"),
        pytest.param([sqs_event(7)], id="sqs"),
        # A warm container: connections, statements, and the Redis HELLO of earlier invocations.
        pytest.param([api_event(8)] * 8 + [api_event(7)], id="warm"),
    ],
)
def test_lambda_capture_replays_offline(
    tmp_path: Path,
    stack: Stack,  # noqa: F811
    cloud: FakeCloud,
    events: list[dict[str, Any]],
) -> None:
    urls, stop_upstreams = stack
    buggy = (SDK / "tests/fixtures/lambda_app.py").read_text()
    project, env = project_of(tmp_path, urls, buggy)
    outcomes = invoke(project, env, cloud, events)
    assert outcomes == ["200"] * (len(events) - 1) + ["TypeError"]
    cid = only_capture(project, cloud)
    stop_upstreams()
    plain = plain_capture(project, cid)
    assert not [s for s in SECRETS if s in plain], plain
    assert "tok_" in plain
    calls = capture_calls(project, cid)
    assert {name for call in calls for name in call} == {"postgres", "redis", "http"}
    replay_fix_check(project, env, cid, buggy, FIX)


def test_warm_asyncpg_replays_offline(
    tmp_path: Path,
    stack: Stack,  # noqa: F811
    cloud: FakeCloud,
) -> None:
    urls, stop_upstreams = stack
    buggy = (SDK / "tests/fixtures/lambda_asyncpg_app.py").read_text()
    project, env = project_of(tmp_path, urls, buggy)

    def event(order_id: int) -> dict[str, Any]:
        return {
            "version": "2.0",
            "rawPath": f"/orders/{order_id}",
            "rawQueryString": "",
            "headers": {},
            "requestContext": {"http": {"method": "GET"}},
            "pathParameters": {"id": str(order_id)},
        }

    outcomes = invoke(project, env, cloud, [event(8)] * 7 + [event(7)])
    assert outcomes == ["200"] * 7 + ["TypeError"]
    cid = only_capture(project, cloud)
    stop_upstreams()
    calls = capture_calls(project, cid)
    assert {name for call in calls for name in call} == {"postgres", "redis", "http"}
    fix = 'row["price_cents"] * 1.5 => (row["price_cents"] or 0) * 1.5'
    replay_fix_check(project, env, cid, buggy, fix)


def test_mangum_app_replays_offline(
    tmp_path: Path,
    stack: Stack,  # noqa: F811
    cloud: FakeCloud,
) -> None:
    urls, stop_upstreams = stack
    buggy = (SDK / "tests/fixtures/lambda_mangum_app.py").read_text()
    project, env = project_of(tmp_path, urls, buggy)
    good, bad = api_event(8), api_event(7)
    for event in (good, bad):
        event["requestContext"]["http"]["path"] = event["rawPath"]
        event["requestContext"]["stage"] = "$default"
    assert invoke(project, env, cloud, [good, bad]) == ["200", "500"]
    cid = only_capture(project, cloud)
    stop_upstreams()
    assert not [s for s in SECRETS[:3] if s in plain_capture(project, cid)]

    def replay() -> dict[str, Any]:
        out = reproit(project, cid, "--json", env=offline(env))
        report: dict[str, Any] = json.loads(out.stdout)
        assert report["upstream_sockets"] == 0, (report, out.stderr)
        return report

    assert replay()["result"] == "still_fails"
    (project / "app.py").write_text(buggy.replace("rate / divisor", "rate / (divisor or 1)"))
    assert replay()["result"] == "fixed"


def test_batch_item_failures_replay_offline(
    tmp_path: Path,
    stack: Stack,  # noqa: F811
    cloud: FakeCloud,
) -> None:
    urls, stop_upstreams = stack
    source = (SDK / "tests/fixtures/lambda_app.py").read_text()
    buggy = source.replace(
        """            total(body["order_id"], body["api_key"])
        return {"batchItemFailures": []}""",
        """            try:
                total(body["order_id"], body["api_key"])
            except TypeError:
                return {"batchItemFailures": [{"itemIdentifier": record["messageId"]}]}
        return {"batchItemFailures": []}""",
    )
    assert buggy != source
    project, env = project_of(tmp_path, urls, buggy)
    assert invoke(project, env, cloud, [sqs_event(7)]) == ["200"]
    cid = only_capture(project, cloud)
    stop_upstreams()

    def replay() -> Any:
        out = reproit(project, cid, "--json", env=offline(env))
        report = json.loads(out.stdout)
        assert report["upstream_sockets"] == 0, (report, out.stderr)
        return report["result"]

    assert replay() == "still_fails"
    (project / "app.py").write_text(buggy.replace("row[2] * rate", "(row[2] or 0) * rate"))
    assert replay() == "fixed"


def test_psycopg_server_errors_and_open_transactions_replay_offline(
    tmp_path: Path,
    stack: Stack,  # noqa: F811
    cloud: FakeCloud,
) -> None:
    urls, stop_upstreams = stack
    buggy = (SDK / "tests/fixtures/lambda_pg_app.py").read_text()
    project, env = project_of(tmp_path, urls, buggy)
    lost = [{"mode": mode} for mode in ("many", "copy", "server")]
    assert invoke(project, env, cloud, lost) == ["KeyError"] * 3
    assert not cloud.blobs, "a call that cannot be recorded must not give a capture"
    events = [{"mode": "read"}] * 2 + [{"mode": "write", "id": 7}]
    assert invoke(project, env, cloud, events) == ["ok", "ok", "UniqueViolation"]
    cid = only_capture(project, cloud)
    stop_upstreams()

    def replay() -> dict[str, Any]:
        out = reproit(project, cid, "--json", env=offline(env))
        report: dict[str, Any] = json.loads(out.stdout)
        assert report["upstream_sockets"] == 0, (report, out.stderr)
        return report

    report = replay()
    assert (report["result"], report["error"]["kind"]) == ("still_fails", "UniqueViolation")
    statement = next(line for line in buggy.splitlines() if "INSERT INTO" in line)
    handled = f"    try:\n    {statement}\n    except Exception:\n        return 'exists'"
    fixed = buggy.replace(statement, handled)
    assert fixed != buggy
    (project / "app.py").write_text(fixed)
    assert replay()["result"] == "fixed", replay()


def test_redis_with_a_password_replays_offline(
    tmp_path: Path,
    stack: Stack,  # noqa: F811
    cloud: FakeCloud,
) -> None:
    urls, stop_upstreams = stack
    redis.Redis.from_url(urls["REDIS_URL"]).config_set("requirepass", "redis-pass-8812")
    urls = {**urls, "REDIS_URL": urls["REDIS_URL"].replace("//", "//:redis-pass-8812@")}
    buggy = (SDK / "tests/fixtures/lambda_app.py").read_text()
    project, env = project_of(tmp_path, urls, buggy)
    assert invoke(project, env, cloud, [api_event(8), api_event(7)]) == ["200", "TypeError"]
    cid = only_capture(project, cloud)
    stop_upstreams()
    assert "redis-pass-8812" not in plain_capture(project, cid)
    # The developer's shell has the password, so the replayed app sends it.
    replay_env = {**offline(env), "REDIS_URL": urls["REDIS_URL"]}
    out = reproit(project, cid, "--json", env=replay_env)
    report = json.loads(out.stdout)
    assert (report["result"], report["upstream_sockets"]) == ("still_fails", 0), report
