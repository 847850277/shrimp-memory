ARG RUST_BASE_IMAGE=docker.m.daocloud.io/library/rust:1.89-bookworm
ARG RUNTIME_BASE_IMAGE=docker.m.daocloud.io/library/debian:bookworm-slim

FROM ${RUST_BASE_IMAGE} AS builder

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY prompts ./prompts
COPY docs/schema.mysql.sql ./docs/schema.mysql.sql
COPY server ./server
COPY bin ./bin

RUN cargo build --locked --release -p shrimp-memory

FROM ${RUNTIME_BASE_IMAGE}

WORKDIR /app

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

COPY prompts ./prompts
COPY --from=builder /app/target/release/shrimp-memory /usr/local/bin/shrimp-memory

ENV SHRIMP_DB_WATCHDOG=restart
HEALTHCHECK --interval=30s --timeout=5s --start-period=120s --retries=3 \
    CMD ["curl", "--noproxy", "*", "--fail", "--silent", "--show-error", "--max-time", "3", "http://127.0.0.1:7879/health/db"]

CMD ["shrimp-memory"]
