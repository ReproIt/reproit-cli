# syntax=docker/dockerfile:1
# Images of the example apps for the crash acceptance test (examples/crash.sh).
# Build from the repository root. Each image has the app and its journal
# directory, which compose.yml keeps on a volume.

FROM rust:1-bookworm AS rust
WORKDIR /src
COPY . .
ARG REPROIT_REVISION
ENV REPROIT_REVISION=${REPROIT_REVISION}
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release -p todo-axum -p reproit-node \
    && mkdir /out \
    && cp target/release/todo-axum target/release/libreproit_node.so /out/

FROM debian:bookworm-slim AS axum
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=rust /out/todo-axum /usr/local/bin/
WORKDIR /app
COPY examples/crash/reproit-axum.toml /app/reproit.toml
ENV REPROIT_JOURNAL_DIR=/journal
CMD ["todo-axum"]

FROM node:26-bookworm AS node-build
WORKDIR /src
COPY sdk-ts sdk-ts
COPY examples/todo-express examples/todo-express
COPY --from=rust /out/libreproit_node.so /tmp/
RUN cp /tmp/libreproit_node.so "sdk-ts/native/reproit.linux-$(node -p process.arch)-gnu.node" \
    && cd sdk-ts && npm ci && npm run build \
    && cd ../examples/todo-express && npm ci --omit=dev

FROM node:26-bookworm-slim AS express
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=node-build /src/sdk-ts /src/sdk-ts
COPY --from=node-build /src/examples/todo-express /src/examples/todo-express
WORKDIR /src/examples/todo-express
COPY examples/crash/reproit-express.toml reproit.toml
ENV REPROIT_JOURNAL_DIR=/journal
CMD ["node", "src/server.ts"]

# uv builds the Python SDK from this checkout with maturin and installs the
# app's locked dependencies. Python comes from uv, in /python, so the
# virtual environment works in the slim image at the same paths.
FROM rust:1-bookworm AS python-build
COPY --from=ghcr.io/astral-sh/uv:0.13.10 /uv /usr/local/bin/uv
ENV UV_PYTHON_INSTALL_DIR=/python UV_PYTHON_PREFERENCE=only-managed \
    UV_LINK_MODE=copy UV_COMPILE_BYTECODE=1
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    --mount=type=cache,target=/root/.cache/uv \
    cd examples/todo-fastapi \
    && uv sync --frozen --no-dev --python 3.12 --reinstall-package reproit-sdk

FROM debian:bookworm-slim AS fastapi
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=python-build /python /python
COPY --from=python-build /src/examples/todo-fastapi /src/examples/todo-fastapi
WORKDIR /src/examples/todo-fastapi
COPY examples/crash/reproit-fastapi.toml reproit.toml
ENV REPROIT_JOURNAL_DIR=/journal PATH=/src/examples/todo-fastapi/.venv/bin:$PATH
CMD ["python", "-m", "reproit.serve", "main:app", "--host", "0.0.0.0", "--port", "8080"]
