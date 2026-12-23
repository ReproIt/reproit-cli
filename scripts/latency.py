# /// script
# requires-python = ">=3.12"
# dependencies = ["psycopg[binary]>=3.2", "redis>=5"]
# ///
"""Measure the record-mode latency overhead of the reproit proxies, p50 and p99.

Run: uv run scripts/latency.py [--calls N] [--reproit PATH]

Without --reproit it builds the release binary first.

The script starts a real Postgres and Redis (scripts/e2e-services.sh), a local HTTP server, and
`reproit proxy` in a temporary project. It then acts as a shim: it opens an operation on the
control socket, so every proxied call takes the full record path (parse, attribute, record),
and times each call direct and through the proxy, alternating the two.
"""

import argparse
import http.client
import http.server
import json
import os
import pathlib
import shutil
import socket
import statistics
import subprocess
import tempfile
import threading
import time

import psycopg
import redis

ROOT = pathlib.Path(__file__).resolve().parent.parent
OPS_PER_BATCH = 500  # stay under the per-operation effect limit


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    # Headers and body go out in two writes. With Nagle on, Linux holds the second write for the
    # client's delayed ACK (about 40 ms), which makes the direct baseline wrong there.
    disable_nagle_algorithm = True

    def do_GET(self) -> None:
        body = b'{"rate": 1.5}'
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args: object) -> None:
        pass


class Control:
    """A minimal shim: start and end operations on the reproit control socket."""

    def __init__(self, addr: str) -> None:
        host, port = addr.rsplit(":", 1)
        self.sock = socket.create_connection((host, int(port)))
        self.file = self.sock.makefile("rwb")
        self.next_id = 0
        self.send({"t": "hello", "sdk": "latency", "version": "0"})

    def send(self, msg: dict[str, object]) -> dict[str, object]:
        self.next_id += 1
        self.file.write(json.dumps({"id": self.next_id, **msg}).encode() + b"\n")
        self.file.flush()
        reply: dict[str, object] = json.loads(self.file.readline())
        return reply

    def start(self, op: str) -> None:
        req = {"method": "GET", "target": "/bench", "headers": [], "body": {"text": ""}}
        self.send({"t": "start", "op": op, "req": req})

    def end(self, op: str) -> None:
        self.send({"t": "end", "op": op, "outcome": {"status": 200, "error": None}})


def percentile(samples: list[float], q: float) -> float:
    return (
        statistics.quantiles(samples, n=100, method="inclusive")[q - 1] if q < 100 else max(samples)
    )


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--calls", type=int, default=2000)
    parser.add_argument("--reproit", help="a reproit binary (default: build the release one)")
    args = parser.parse_args()
    if args.reproit is None:
        # Build first, so the numbers always come from the current source, not a stale binary.
        build = ["cargo", "build", "--release", "-p", "reproit-cli"]
        subprocess.run(build, cwd=ROOT, check=True)
        args.reproit = str(ROOT / "target/release/reproit")

    work = pathlib.Path(tempfile.mkdtemp(prefix="reproit-latency-"))
    svc = work / "svc"
    env_lines = subprocess.run(
        [ROOT / "scripts/e2e-services.sh", "start", svc], check=True, capture_output=True, text=True
    ).stdout
    upstream = dict(line.split("=", 1) for line in env_lines.split())
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    http_port = server.server_address[1]
    proxy = None
    try:
        project = work / "app"
        project.mkdir()
        subprocess.run(
            [args.reproit, "init", "--", "true"], cwd=project, check=True, capture_output=True
        )
        config = project / ".reproit/config.toml"
        text = config.read_text()
        for port in ("7410", "7411", "7412", "7413"):
            text = text.replace(f"127.0.0.1:{port}", "127.0.0.1:0")
        config.write_text(text)
        proxy = subprocess.Popen(
            [args.reproit, "proxy"],
            cwd=project,
            env={**os.environ, **upstream},
            stdout=subprocess.PIPE,
            text=True,
        )
        proxied: dict[str, str] = {}
        needed = {"REPROIT_CONTROL", "HTTP_PROXY", "DATABASE_URL", "REDIS_URL"}
        while not needed <= proxied.keys():
            line = proxy.stdout.readline() if proxy.stdout else ""
            if not line:
                raise SystemExit("reproit proxy exited before printing its environment")
            if "=" in line:
                name, value = line.strip().split("=", 1)
                proxied[name] = value
        results = measure(args.calls, upstream, proxied, http_port)
    finally:
        if proxy:
            proxy.terminate()
            proxy.wait(timeout=30)
        server.shutdown()
        subprocess.run([ROOT / "scripts/e2e-services.sh", "stop", svc], check=False)
        shutil.rmtree(work, ignore_errors=True)
    report(results, args.calls)


def measure(
    calls: int, upstream: dict[str, str], proxied: dict[str, str], http_port: int
) -> dict[str, dict[str, list[float]]]:
    control = Control(proxied["REPROIT_CONTROL"])
    proxy_host, proxy_port = proxied["HTTP_PROXY"].removeprefix("http://").rsplit(":", 1)
    clients = {
        "direct": (
            psycopg.connect(upstream["DATABASE_URL"], autocommit=True),
            redis.Redis.from_url(upstream["REDIS_URL"]),
            http.client.HTTPConnection("127.0.0.1", http_port),
            "/rates",
        ),
        "proxied": (
            psycopg.connect(proxied["DATABASE_URL"], autocommit=True),
            redis.Redis.from_url(proxied["REDIS_URL"]),
            http.client.HTTPConnection(proxy_host, int(proxy_port)),
            f"http://127.0.0.1:{http_port}/rates",
        ),
    }
    results: dict[str, dict[str, list[float]]] = {
        p: {"direct": [], "proxied": []} for p in ("postgres", "redis", "http")
    }
    op = ""
    for i in range(calls + 100):
        if i % OPS_PER_BATCH == 0:
            if op:
                control.end(op)
            op = f"bench{i:08d}"
            control.start(op)
        for mode, (pg, rd, web, target) in clients.items():
            sql = f"/*reproit:{op}*/ SELECT %s::int" if mode == "proxied" else "SELECT %s::int"
            calls_by_protocol = (
                ("postgres", pg.execute, (sql, (i,))),
                ("redis", rd.get, ("bench",)),
                ("http", fetch, (web, target, op)),
            )
            for protocol, call, call_args in calls_by_protocol:
                start = time.perf_counter()
                call(*call_args)
                elapsed_us = (time.perf_counter() - start) * 1e6
                if i >= 100:  # warmup
                    results[protocol][mode].append(elapsed_us)
    control.end(op)
    return results


def fetch(conn: http.client.HTTPConnection, target: str, op: str) -> None:
    conn.request("GET", target, headers={"x-reproit-op": op})
    conn.getresponse().read()


def report(results: dict[str, dict[str, list[float]]], calls: int) -> None:
    print(f"Record-mode overhead, {calls} calls per protocol, microseconds, loopback")
    print(
        "| Protocol | Direct p50 | Proxied p50 | Overhead p50 | Direct p99 | Proxied p99 | Overhead p99 |"
    )
    print("|---|---:|---:|---:|---:|---:|---:|")
    for protocol, modes in results.items():
        d50, p50 = percentile(modes["direct"], 50), percentile(modes["proxied"], 50)
        d99, p99 = percentile(modes["direct"], 99), percentile(modes["proxied"], 99)
        print(
            f"| {protocol} | {d50:.0f} | {p50:.0f} | {p50 - d50:+.0f} | {d99:.0f} | {p99:.0f} | {p99 - d99:+.0f} |"
        )


if __name__ == "__main__":
    main()
