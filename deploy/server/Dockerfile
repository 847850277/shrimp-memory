ARG RUST_BASE_IMAGE=docker.m.daocloud.io/library/rust:1.89-bookworm
ARG RUNTIME_BASE_IMAGE=docker.m.daocloud.io/library/debian:bookworm-slim

FROM ${RUST_BASE_IMAGE} AS builder

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY prompts ./prompts
COPY server ./server
COPY bin ./bin

RUN cargo build --locked --release -p shrimp-memory-rs

FROM ${RUNTIME_BASE_IMAGE}

WORKDIR /app

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

COPY prompts ./prompts
COPY --from=builder /app/target/release/shrimp-memory-rs /usr/local/bin/shrimp-memory-rs

CMD ["shrimp-memory-rs"]
