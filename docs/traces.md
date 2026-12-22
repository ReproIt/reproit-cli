# Multi-service traces

One request that crosses services shares one trace ID. The edge service makes the ID. The shims send `x-reproit-trace` and `x-reproit-parent` to hosts in `[trace] internal_hosts`. Each service writes its own encrypted capture with its own key. A full walkthrough is in [examples/multi-service](../examples/multi-service).

## Configure

```toml
# each service: .reproit/config.toml
[trace]
service = "gateway"                 # default: project folder name
internal_hosts = ["billing:8102"]   # host or host:port of peer services

# caller: .reproit/system.toml (or --service name=path[:command])
[[service]]
name = "gateway"
path = "."
[[service]]
name = "billing"
path = "../billing"                 # separate repo with its own .reproit/
```

## Replay and keep

```sh
reproit trace <trace_id>    # starts every service locally, each behind its own replay proxy
reproit keep <trace_id> --name "billing-outage"   # writes .reproit/checks/trace-<trace_id>/
reproit check
```

Internal hops run live against your local code. Databases, caches, and third-party HTTP replay offline (`upstream_sockets: 0`). Commit `.reproit/system.toml` with `.reproit/checks/`. A row that service A writes and B reads later stays pinned to what B recorded, unless you use `--answer` ([answers.md](answers.md)). `reproit trace` takes `--answer`, but `reproit keep <trace_id>` does not. A trace whose fix adds a call can be replayed with answers, but not kept.

## Tail capture

Service B can answer `200` with bad data that crashes A. B has no failure, so it writes no capture unless tail capture is on:

```toml
[trace]
tail_capture_secs = 30   # default 0 (off), max 300
tail_buffer_mb = 32      # default 32, range 1..1024
```

B keeps traced `2xx` ops in memory (no encryption, no I/O). When A writes a failure capture, B flushes that trace's ops as `success` captures.

| Sink | Flush signal |
|---|---|
| Local | Empty `.flush-<trace_id>` file in the shared `[sink] path` (all services must share it), pruned after 60 s |
| Cloud | `GET /v1/traces/flushes` ([protocol.md](protocol.md#tail-capture)) |
| S3 | None. Entries expire |

## Limits

- One capture per service per trace. A service that failed twice in one trace is refused.
- Hops match the callee's recorded `host` over HTTP/1.1. gRPC, HTTP/2, and queues replay from the caller's capture.
- Without tail capture, a service that succeeded replays from the caller's recorded reply.
- Lookup scans the newest 10,000 captures (local, S3) or 200 (Cloud, cached).
- A job can be the first service of a trace. It starts after the services it calls listen.
- All services run on one machine and each needs its key (`.reproit/local.key` or a shared `REPROIT_KEY`).
