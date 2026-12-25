# syntax=docker/dockerfile:1.7

# Genshin Map Cloud — Rust backend image.
#
# Multi-stage: a `rust:1` builder compiles the `_router` and `_migration`
# binaries with LTO, then a `debian:bookworm-slim` runtime ships only those two
# binaries + ca-certificates + tini. BuildKit cache mounts (registry + target)
# keep rebuilds fast.
#
# `_migration` rides along so deployments can run schema migrations from the
# image itself (no toolchain on the target host):
#   docker compose run --rm --entrypoint /usr/local/bin/_migration gcs-backend status
# Its default subcommand is the read-only `status`; pass `up` to apply.

# ── Builder ──────────────────────────────────────────────────────────────────
FROM rust:1-bookworm AS builder

WORKDIR /app

# Copy only manifests + lockfile first so the dependency-fetch layer is cached
# independently of source changes.
COPY Cargo.toml Cargo.lock ./
COPY packages/utils/Cargo.toml      packages/utils/Cargo.toml
COPY packages/database/Cargo.toml   packages/database/Cargo.toml
COPY packages/functions/Cargo.toml  packages/functions/Cargo.toml
COPY packages/migration/Cargo.toml  packages/migration/Cargo.toml
COPY packages/router/Cargo.toml     packages/router/Cargo.toml
COPY tests/rust/Cargo.toml          tests/rust/Cargo.toml

# Stub member sources so cargo can resolve the workspace without the real code,
# then fetch all dependencies. The stubs are overwritten when real sources land.
# The bench stub is required too: cargo validates [[bench]] target paths when
# parsing the manifest, so `cargo fetch` fails without a file there. The router
# lib stub follows the same rule — the crate is lib+bin, so its [lib] target
# path must exist before the real sources are copied in. The migration stubs
# (lib + baseline module + bin) follow it as well — same manifest-path
# validation, and the stub lib must not declare the real `mod`s so no
# include_str!/dependency resolution happens in the fetch layer.
RUN mkdir -p packages/utils/src packages/database/src packages/functions/src \
        packages/functions/benches packages/migration/src packages/router/src \
        tests/rust/src \
 && printf 'pub fn _stub() {}\n' > packages/utils/src/lib.rs \
 && printf 'pub fn _stub() {}\n' > packages/database/src/lib.rs \
 && printf 'pub fn _stub() {}\n' > packages/functions/src/lib.rs \
 && printf 'fn main() {}\n' > packages/functions/benches/diff_snapshot.rs \
 && printf 'pub fn _stub() {}\n' > packages/migration/src/lib.rs \
 && printf 'pub fn _stub() {}\n' > packages/migration/src/m20260927_000001_baseline.rs \
 && printf 'fn main() {}\n'        > packages/migration/src/main.rs \
 && printf 'fn main() {}\n'        > packages/router/src/main.rs \
 && printf 'pub fn _stub() {}\n' > packages/router/src/lib.rs \
 && printf ''                       > tests/rust/src/lib.rs \
 && cargo fetch --locked

# Real sources + release build. The cache mounts keep cargo registry and the
# target dir out of the image layers; the binary is copied to a stable path so
# it survives the cache mount being unmounted.
# indexes_dev.sql is embedded by the migration crate's baseline via
# include_str! (and from there into the init_db binary).
COPY packages/                     packages/
COPY tests/                        tests/
COPY scripts/indexes_dev.sql       scripts/indexes_dev.sql
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/app/target,sharing=locked \
    cargo build --release --package _router --package _migration \
 && cp target/release/_router /usr/local/bin/_router \
 && cp target/release/_migration /usr/local/bin/_migration

# ── Runtime ──────────────────────────────────────────────────────────────────
FROM debian:bookworm-slim AS runtime

# ca-certificates: reqwest loads the system root store via rustls-native-certs
# for outbound HTTPS (CDN proxy, OAuth, etc.).
# tini: reaps zombies and forwards SIGTERM to tokio for graceful shutdown.
# wget: container healthcheck (jwks probe).
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        tini \
        wget \
    && rm -rf /var/lib/apt/lists/*

# Non-root runtime user. LOG_DIR 若在容器内启用，目录需对该 UID 可写。
RUN groupadd --system --gid 10001 app && useradd --system --uid 10001 --gid app --no-create-home app
USER app

WORKDIR /app
COPY --from=builder /usr/local/bin/_router /usr/local/bin/_router
COPY --from=builder /usr/local/bin/_migration /usr/local/bin/_migration

# The router listens on port 80 by default (see packages/router/src/main.rs);
# override with the PORT env var if needed. The runtime user is unprivileged
# (uid 10001), so binding 80 relies on the runtime's
# net.ipv4.ip_unprivileged_port_start=0 (Docker's default; podman/rootless does
# not set it) — deployments that may run outside Docker set PORT to an
# unprivileged port such as 8080 (deploy/docker-compose.yml does).
ENV RUST_LOG=info
EXPOSE 80

# Pure-compute probe: JWKS needs no DB, so it isolates "process alive".
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 CMD wget -q --spider "http://127.0.0.1:${PORT:-80}/.well-known/jwks.json" || exit 1

ENTRYPOINT ["/usr/bin/tini", "--", "_router"]

