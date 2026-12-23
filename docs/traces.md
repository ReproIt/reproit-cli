# Multi-service traces

```sh
reproit trace <trace_id>
reproit keep <trace_id> --name "billing-outage"
reproit check
```

One request that crosses services shares one trace ID. The edge service makes the ID, and each service writes its own encrypted capture with its own key. A full walkthrough is in [examples/multi-service](../examples/multi-service).

## Configure

In each service, in `.reproit/config.toml`:

```toml
[trace]
service = "gateway"                 # default: project folder name
internal_hosts = ["billing:8102"]   # host or host:port of peer services
```

In the caller, in `.reproit/system.toml`:

```toml
[[service]]
name = "gateway"
path = "."

[[service]]
name = "billing"
path = "../billing"                 # separate repo with its own .reproit/
```

The shims send `x-reproit-trace` and `x-reproit-parent` to hosts in `[trace] internal_hosts`. Instead of the file, you can pass `--service name=path[:command]`. A system has 1 to 32 services.

## Replay and keep

| Command | What it does |
|---|---|
| `reproit trace <trace_id>` | Starts every service locally, each behind its own replay proxy |
| `reproit keep <trace_id> --name "..."` | Writes `.reproit/checks/trace-<trace_id>/` when the trace is fixed |
| `reproit check` | Replays kept checks and kept traces |

- Internal hops run live against your local code.
- Databases, caches, and third-party HTTP replay offline (`upstream_sockets: 0`).
- Commit `.reproit/system.toml` with `.reproit/checks/`.
- A row that service A writes and B reads later stays pinned to what B recorded, unless you use `--answer` ([answers.md](answers.md)).
- `reproit trace` takes `--answer`, but `reproit keep <trace_id>` does not. You can replay with answers a trace whose fix adds a call, but you cannot keep it.

## Tail capture

```toml
[trace]
tail_capture_secs = 30   # default 0 (off), max 300
tail_buffer_mb = 32      # default 32, range 1..1024
```

Service B can answer `200` with bad data that crashes A. B has no failure, so it writes no capture unless tail capture is on.

B keeps traced `2xx` ops in memory (no encryption, no I/O). When A writes a failure capture, B flushes the ops of that trace as `success` captures.

| Sink | Flush signal |
|---|---|
| Local | Empty `.flush-<trace_id>` file in the shared `[sink] path` (all services must share it), pruned after 60 s |
| Cloud | `GET /v1/traces/flushes` ([protocol.md](protocol.md#tail-capture)) |
| S3 | None. Entries expire |

## Limits

| Limit | Detail |
|---|---|
| Captures per trace | One per service. A service that failed twice in one trace is refused |
| Hops | Match the recorded `host` of the callee over HTTP/1.1. gRPC, HTTP/2, and queues replay from the capture of the caller |
| No tail capture | A service that succeeded replays from the recorded reply in the caller |
| Lookup | Local and S3 scan the newest 10,000 captures. Cloud finds the trace by its ID |
| Jobs | A job can be the first service of a trace. It starts after the services that it calls listen |
| Machine | All services run on one machine. Each needs its key (`.reproit/local.key` or a shared `REPROIT_KEY`) |
