# Repro It Fuzzer

Repro It Fuzzer runs bounded distributed campaigns in customer infrastructure.
It does not run application workloads in Repro It Cloud.

The built-in engine generates bounded Case Plans from a campaign seed.
Campaigns can also use AFL++ or libFuzzer as an external search engine.
Target adapters control allowlisted processes, HTTP endpoints, queues, OCI
workloads, or Kubernetes workloads. The application SDK captures eligible
failures and sends them through the existing Repro It capture path.

## Safety boundary

Campaigns use test targets by default.
Production targets require a separate authorization capability.
Campaign files cannot contain absolute paths, shell programs, unrestricted
addresses, or unknown actions.
All case, process, action, payload, output, fault, restart, and cleanup work has explicit limits.

## Validate a campaign

Run this command from the campaign workspace:

```sh
cargo run --locked -- validate campaign.toml
```

Validation does not start a subject or contact a target environment.

Use `search` when the campaign selects AFL++ or libFuzzer:

```sh
cargo run --locked -- search campaign.toml
```

## Run a campaign

The `run` operation reads a local launch document from standard input. The
document contains a local signed context key. Do not add it to the campaign
file or tracked source configuration.

```sh
cargo run --locked -- run campaign.toml < launch.json
```

The coordinator restores a seed World, runs bounded cases in series when the
adapter uses shared host state, minimizes each found case, and replays the
minimized plan. It reports a changed replay as `UNSTABLE`. It cleans up each
case before it reports the result.

Add a search section to use an external engine:

```toml
[search]
engine = "afl-plus-plus"
program = "bin/fuzz-target"
corpus = "corpus"
dictionary = ["dictionary.txt"]
```

Use `afl-plus-plus` for process targets. Use `lib-fuzzer` for an instrumented
in-process target. The target program must read the input format expected by
the selected engine.

## Select an adapter

Use `adapter = "native-process"` for relative host programs. The native adapter
uses loopback addresses and shared host network state. It runs cases in series.

Use `adapter = "oci"` with Docker or Podman. Each service image must use an
immutable SHA-256 digest. The adapter creates one private bridge network per
case. It publishes campaign ports only on a loopback address. It copies the seed
World into a case directory and mounts it at `/reproit/world`.

Use `adapter = "kubernetes"` with an active `kubectl` context. Each service image
must use an immutable SHA-256 digest. The adapter creates one namespace,
NetworkPolicy, Deployment, Service, and port-forward process per case. The local
seed World must be empty. The immutable image supplies initial files, and each
pod receives an empty case World at `/reproit/world`. Kubernetes campaigns do
not support `process-pause`.

Read [docs/adapters.md](docs/adapters.md) before you grant Docker, Podman, or
Kubernetes access.

## Build a release package

Use a supported Rust target from `docs/release-targets.json`:

```sh
python3 tools/package.py aarch64-apple-darwin
```

The command writes the archive and its SHA-256 checksum to `target/dist/`.

## Verify the repository

Run this command from the workspace root:

```sh
./tools/test.sh
```

The command checks formatting, strict Clippy, tests, protocol schemas, and the release catalog.

Run deployment conformance with immutable test images:

```sh
REPROIT_TEST_OCI_IMAGE='registry.example/service@sha256:HEX' \
REPROIT_TEST_KUBERNETES_IMAGE='registry.example/service@sha256:HEX' \
./tools/test-deployments.sh
```

Replace `HEX` with one 64-character lowercase hexadecimal digest. The OCI image
must serve the mounted `/reproit/world` directory. The Kubernetes image must
serve HTTP on its configured container port. The Kubernetes test uses the
active `kubectl` context and creates only task-owned `rf-*` namespaces.

## Architecture

The engine owns search policy, mutation, corpus selection, and minimization.
The coordinator owns workload and fault action selection. The adapter owns
process, network, dependency, and World control.
The SDK owns application observation, Failure capture, and fuzz-context
propagation. Cloud owns the existing Repro record and its discovery label.

Read [docs/support-matrix.md](docs/support-matrix.md) for release targets and packaging.
