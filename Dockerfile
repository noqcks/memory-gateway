# Multi-stage Dockerfile using Chainguard base images for every stage.
# Standard Dockerfile syntax is used intentionally (no external `# syntax=...`
# BuildKit frontend image pull from Docker Hub).
#
# Reproducibility note:
# - Chainguard's public free catalog (`cgr.dev/chainguard/*`) publishes floating
#   `:latest` / `:latest-dev` tags without authentication.
# - To pin immutable image digests after your first verified pull (or to use
#   versioned tags from a Chainguard Starter/commercial org registry), override
#   these build args with `--build-arg` or update the defaults to `@sha256:...`.
ARG CHAINGUARD_RUST_IMAGE=cgr.dev/chainguard/rust:latest-dev
ARG CHAINGUARD_WOLFI_IMAGE=cgr.dev/chainguard/wolfi-base:latest
ARG CHAINGUARD_RUNTIME_IMAGE=cgr.dev/chainguard/glibc-dynamic:latest

# ---- Stage 1: Compile the Rust memory-gateway binary ----
FROM ${CHAINGUARD_RUST_IMAGE} AS builder

USER root
# `build-base` supplies gcc/libc headers required by native build scripts (`ring` via `cc`).
RUN apk update && apk add --no-cache build-base \
    && mkdir -p /app \
    && chown 65532:65532 /app

USER 65532:65532
WORKDIR /app

COPY --chown=65532:65532 Cargo.toml Cargo.lock ./
COPY --chown=65532:65532 src ./src

# `--locked` fails closed if Cargo.lock drifts from Cargo.toml; only build the server binary.
RUN cargo build --release --locked --bin memory-gateway

# ---- Stage 2: Fetch & SHA-256-verify official DuckDB CLI (LTS v2.0.1) ----
FROM ${CHAINGUARD_WOLFI_IMAGE} AS duckdb-fetch

ARG TARGETARCH=amd64
ARG DUCKDB_VERSION=2.0.1
ARG DUCKDB_SHA256_AMD64=b676268be4d39e4e41a904442c9796c9914e645cc085c7505f048f2c992b5eca
ARG DUCKDB_SHA256_ARM64=84e37891fcc45c887e30220f51a4914995cd8174139e87f8efd311ac83c956a7

RUN apk update && apk add --no-cache curl gnutar \
    && case "${TARGETARCH}" in \
        amd64) EXPECTED_SHA256="${DUCKDB_SHA256_AMD64}" ;; \
        arm64) EXPECTED_SHA256="${DUCKDB_SHA256_ARM64}" ;; \
        *) echo "Unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
       esac \
    && curl -fsSL "https://github.com/duckdb/duckdb/releases/download/v${DUCKDB_VERSION}/duckdb-cli-linux-${TARGETARCH}.tar.gz" -o /tmp/duckdb.tar.gz \
    && echo "${EXPECTED_SHA256}  /tmp/duckdb.tar.gz" | sha256sum -c - \
    && mkdir -p /out/usr/local/bin /out/var/cache/memory-gateway/tmp \
    && tar -xzf /tmp/duckdb.tar.gz -C /out/usr/local/bin duckdb \
    && chmod 0755 /out/usr/local/bin/duckdb \
    && rm -f /tmp/duckdb.tar.gz

# ---- Stage 3: Distroless Chainguard glibc runtime (no shell, no apk, nonroot UID 65532) ----
FROM ${CHAINGUARD_RUNTIME_IMAGE} AS runtime

WORKDIR /app

COPY --from=builder --chown=65532:65532 /app/target/release/memory-gateway /usr/local/bin/memory-gateway
COPY --from=duckdb-fetch --chown=65532:65532 /out/usr/local/bin/duckdb /usr/local/bin/duckdb
COPY --from=duckdb-fetch --chown=65532:65532 /out/var/cache/memory-gateway /var/cache/memory-gateway

USER 65532:65532

ENV BIND_ADDR=0.0.0.0:8080 \
    DUCKDB_BIN=/usr/local/bin/duckdb \
    CACHE_DB_PATH=/var/cache/memory-gateway/cache.duckdb \
    DUCKDB_AGENT_MODE=0 \
    RUST_LOG=info

EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/memory-gateway"]
