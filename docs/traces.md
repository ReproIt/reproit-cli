# Multi-Service Trace Replay

A request crossing several services shares one trace ID. The edge service mints it and the shims forward `x-reproit-trace` and `x-reproit-parent` to hosts listed in `[trace] internal_hosts`. Each service records its own redacted, encrypted capture in its own sink with its own key — no central coordinator is needed.

## Configuration

In each service's `.reproit/config.toml`:

```toml
[trace]
service = "gateway"                     # default: project folder name
internal_hosts = ["billing:8102"]       # host or host:port of peer services
```

Map the services in `.reproit/system.toml` (or pass `--service name=path[:command]` on the CLI):

```toml
[[service]]
name = "gateway"
path = "."

[[service]]
name = "billing"
path = "../billing"                     # separate repo with its own .reproit/
```

## Replaying and keeping a trace

```sh
reproit trace <trace_id>
reproit keep <trace_id> [--name "billing-outage"]
reproit check
```

`reproit trace <trace_id>` loads each service's capture for that trace and boots those services locally behind their own replay proxies:
- Internal hops (`gateway -> billing`) run **live** against your local code.
- All external dependencies (Postgres, MySQL, MongoDB, Redis, third-party HTTP) replay offline (`upstream_sockets: 0`).

```text
trace 4bf92f35...: still_fails (2 services, upstream_sockets 0)
client -> gateway: 500 -> still_fails
gateway -> billing: 500 -> still_fails
```

After fixing `billing`, both hops report `200 -> fixed`. `reproit keep <trace_id>` stores the trace under `.reproit/checks/trace-<trace_id>/` (commit `.reproit/system.toml` alongside `.reproit/checks/`).

**Shared databases:** If service A writes a row that service B later reads, replay does not propagate A's write into B's offline proxy; B's read stays pinned to what B recorded unless overridden with `--answer`.

## Tail capture: when an upstream service answered `200`

Sometimes Service B returns `200 OK` with bad data and Service A crashes on it. Because B did not fail, B normally writes no capture.

Enable tail buffering on B:

```toml
[trace]
tail_capture_secs = 30   # default 0 (off), max 300
tail_buffer_mb = 32      # default 32, 1..1024
```

Completed traced `2xx` ops stay in a bounded in-memory ring buffer (zero encryption or disk/network I/O on normal traffic). When Service A fails and writes a capture for `trace_id`, it signals peers to flush any buffered `2xx` ops for that trace as `success` captures (with their response and DB calls), so `reproit trace <trace_id>` replays both services offline:

- **Local sink:** Writes an empty `.flush-<trace_id>` marker in the shared `[sink] path` (pruned after 60 s). Services must share `[sink] path` for local signaling.
- **Cloud sink:** Streams/polls `GET /v1/traces/flushes` across pods (see [protocol.md](protocol.md#tail-capture)).
- **S3 sink:** No flush signal; buffered entries expire in memory.

See [demo.md](demo.md) for a 3-minute walkthrough of `examples/multi-service` (Node.js + Python).

## Trace limits

- One capture per service per trace (a service that failed twice in the same trace is refused).
- Hops match the callee's recorded `host` header over HTTP/1.1. gRPC, HTTP/2, and message queues between services replay from the caller's capture.
- Without tail capture enabled, a service that succeeded has no capture and replays from the caller's recorded reply.
- Lookup scans the newest 10,000 captures on local/S3 sinks or the newest 200 captures on Cloud (cached locally).
- All services in a trace run on one machine during replay and need access to their capture keys (`.reproit/local.key` per project or one shared `REPROIT_KEY`).
