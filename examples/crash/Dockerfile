# syntax=docker/dockerfile:1
# Images of the example apps for the crash acceptance test (examples/crash.sh).
# Build from the repository root. Each image has the app and `reproit` for
# `reproit run`.

FROM rust:1-bookworm AS rust
WORKDIR /src
COPY . .
ARG REPROIT_REVISION
ENV REPROIT_REVISION=${REPROIT_REVISION}
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release -p reproit-cli -p todo-axum -p reproit-node \
    && mkdir /out \
    && cp target/release/reproit target/release/todo-axum target/release/libreproit_node.so /out/

FROM debian:bookworm-slim AS axum
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=rust /out/reproit /out/todo-axum /usr/local/bin/
WORKDIR /app
COPY examples/crash/reproit-axum.toml /app/reproit.toml
ENV REPROIT_JOURNAL_DIR=/journal
CMD ["reproit", "run", "--", "todo-axum"]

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
COPY --from=rust /out/reproit /usr/local/bin/
COPY --from=node-build /src/sdk-ts /src/sdk-ts
COPY --from=node-build /src/examples/todo-express /src/examples/todo-express
WORKDIR /src/examples/todo-express
COPY examples/crash/reproit-express.toml reproit.toml
ENV REPROIT_JOURNAL_DIR=/journal
CMD ["reproit", "run", "--", "node", "src/server.ts"]
