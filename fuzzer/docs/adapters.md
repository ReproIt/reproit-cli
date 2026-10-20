# Target adapters

The fuzzer engine uses one host-neutral `TargetAdapter` contract.
An adapter validates a campaign, restores a seed World, starts a case, applies
actions, observes signals, and cleans up.

The search backend is separate from the target adapter. The built-in backend
creates Repro Case Plans. AFL++ and libFuzzer generate inputs for a customer
fuzz harness. The adapter still controls the target environment and bounded
fault actions.

The engine calls cleanup after success, failure, timeout, cancellation, and process-start errors.
An adapter must treat repeated cleanup as a completed operation.
An adapter must return action errors to the engine.

## Native process

The native adapter starts only allowlisted relative programs.
It passes each argument as a separate process argument.
It does not evaluate shell text.
It limits process count, output, restarts, addresses, payloads, and case duration.

Linux, macOS, Windows, and FreeBSD use bounded host-specific pause and resume mechanisms.
The portable adapter owns all other process lifecycle rules.
The native adapter uses host loopback networking, so it declares shared
isolation. The coordinator runs its cases in series. Use OCI or Kubernetes when
each case needs a private network.

## HTTP and queue

HTTP requests use loopback addresses from the campaign service allowlist.
The adapter bounds request and response data.
It adds `ReproIt-Fuzz-Context` only when a valid opaque context exists.

Queue delivery uses `reproit.fuzz.context` metadata. Child work can also use the
bounded `reproit.parent.operation` metadata value. The queue boundary owns a
bounded delivered-work buffer. A broker integration can translate that value to
its native metadata map without changing the Case Plan contract. The adapter
supports controlled delivery, duplication, removal, and cleanup.

HTTP faults also support connection reset, bounded partial reads and writes,
response truncation, and bounded request timeout changes. Queue faults support
reordering and redelivery through bounded duplication. Each fault is an
explicit action with a campaign limit.

## OCI and Kubernetes

The OCI adapter accepts only digest-pinned service images. It invokes Docker or
Podman with separate arguments and a bounded command deadline. Each case gets a
private bridge network and loopback-only published ports. The adapter copies the
local seed World into a case directory and mounts it read-write at
`/reproit/world`. It sets `REPROIT_FUZZ_WORLD` to that path. Cleanup removes the
containers, network, queue state, and case directory.

The Kubernetes adapter accepts a validated namespace prefix and digest-pinned
service images. It uses the active `kubectl` context. Each case gets a generated
namespace whose name includes the local campaign ID, a same-namespace
NetworkPolicy, Deployments, Services, and bounded port-forward processes. The
local seed World must be empty. Each pod gets an `emptyDir` World at
`/reproit/world`, and the immutable image defines its initial filesystem.
Kubernetes campaigns reject `process-pause`. Cleanup deletes the namespace and
waits for confirmed removal.

The campaign file cannot contain provider credentials, arbitrary API
operations, shell commands, mutable image tags, or unrestricted host paths.

AWS and GCP are deployment contexts.
They do not change the engine algorithm or require provider SDKs.
