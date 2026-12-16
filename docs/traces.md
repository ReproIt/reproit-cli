# Multi-Service Trace Replay

A request that crosses several services shares one trace ID.

- The edge service mints the ID.
- The shims forward `x-reproit-trace` and `x-reproit-parent` to hosts in `[trace] internal_hosts`.
- Each service records its own redacted, encrypted capture, in its own sink, with its own key. There is no central coordinator.

## Configuration

In each service's `.reproit/config.toml`:

```toml
[trace]
service = "gateway"                     # default: project folder name
internal_hosts = ["billing:8102"]       # host or host:port of peer services
```

Map the services in `.reproit/system.toml`, or pass `--service name=path[:command]` on the CLI:

```toml
[[service]]
name = "gateway"
path = "."

[[service]]
name = "billing"
path = "../billing"                     # separate repo with its own .reproit/
```

## Replay and keep a trace

```sh
reproit trace <trace_id>
reproit keep <trace_id> [--name "billing-outage"]
reproit check
```

`reproit trace <trace_id>` loads each service's capture for that trace.
It starts those services locally, each behind its own replay proxy.

- Internal hops (`gateway -> billing`) run **live** against your local code.
- External dependencies (Postgres, MySQL, MongoDB, Redis, third-party HTTP) replay offline (`upstream_sockets: 0`).

```text
trace 4bf92f35...: still_fails (2 services, upstream_sockets 0)
client -> gateway: 500 -> still_fails
gateway -> billing: 500 -> still_fails
```

After you fix `billing`, both hops report `200 -> fixed`.
`reproit keep <trace_id>` stores the trace under `.reproit/checks/trace-<trace_id>/`. Commit `.reproit/system.toml` with `.reproit/checks/`.

**Shared databases:** if service A writes a row that service B reads later, replay does not pass A's write to B's offline proxy.
B's read stays pinned to what B recorded, unless you override it with `--answer`.

## Tail capture: when an upstream service answered `200`

Service B can return `200 OK` with bad data, and Service A crashes on it.
B did not fail, so B normally writes no capture.

Turn on tail buffering on B:

```toml
[trace]
tail_capture_secs = 30   # default 0 (off), max 300
tail_buffer_mb = 32      # default 32, 1..1024
```

Completed traced `2xx` ops stay in a bounded in-memory ring buffer. Normal traffic gets no encryption and no disk or network I/O.
When A fails and writes a capture for `trace_id`, it signals peers to flush buffered `2xx` ops for that trace.
They flush as `success` captures, with their response and DB calls, so `reproit trace <trace_id>` replays both services offline.

| Sink | Flush signal |
|---|---|
| Local | An empty `.flush-<trace_id>` marker in the shared `[sink] path`, pruned after 60 s. Services must share `[sink] path`. |
| Cloud | Streams or polls `GET /v1/traces/flushes` across pods ([protocol.md](protocol.md#tail-capture)). |
| S3 | None. Buffered entries expire in memory. |

[demo.md](demo.md) walks through `examples/multi-service` (Node.js + Python) in 3 minutes.

## Trace limits

- One capture per service per trace. A service that failed twice in the same trace is refused.
- Hops match the callee's recorded `host` header over HTTP/1.1. gRPC, HTTP/2, and message queues between services replay from the caller's capture.
- Without tail capture, a service that succeeded has no capture. It replays from the caller's recorded reply.
- Lookup scans the newest 10,000 captures on local and S3 sinks, or the newest 200 on Cloud (cached locally).
- All services in a trace run on one machine during replay. Each needs its capture key (`.reproit/local.key` per project, or one shared `REPROIT_KEY`).
