# Release support matrix

The machine-readable catalog is [release-targets.json](release-targets.json).
It is the source of truth for release conformance and packaging.

| Host | Architecture | Package | Distributed context runtimes | Deployment modes |
| --- | --- | --- | --- | --- |
| Linux | ARM64 | tar.gz | Python, Go, .NET, Node.js, Rust | Native, OCI, Kubernetes |
| Linux | x86_64 | tar.gz | Python, Go, .NET, Node.js, Rust | Native, OCI, Kubernetes |
| macOS | ARM64 | tar.gz | Python, Go, .NET, Node.js, Rust | Native, OCI, Kubernetes |
| Windows | x86_64 | zip | Python, Go, .NET, Node.js, Rust | Native, OCI, Kubernetes |

The runtime column means that each SDK passes the common HTTP and delivered-work
context vectors. Automatic capture still requires the native coverage support
listed by that SDK release.

AWS, GCP, Kubernetes, and bare metal use the same campaign and Case Plan
contracts. Kubernetes uses its workload adapter. AWS and GCP need no provider
SDK for local process or container control.

FreeBSD remains an extension target.
It is not a supported release row because the SDK release catalog does not package it.

Each supported row must pass deterministic plan, native adapter, HTTP
propagation, delivered-work propagation, cleanup, and packaging checks. OCI and
Kubernetes deployment conformance also require an installed runtime and an
immutable test image. The catalog lists supported adapter modes, not a promise
that Docker, Podman, or Kubernetes is installed on every host.
