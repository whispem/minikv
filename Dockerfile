# One image for every node: `minikv coordinator` or `minikv volume`, with the
# settings in MINIKV_* environment variables (see docker-compose.yml).
FROM rust:1.100-slim AS builder

WORKDIR /app

# RocksDB is built from source; bindgen needs libclang.
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    clang \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src ./src

RUN cargo build --locked --release --bin minikv

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/minikv /usr/local/bin/minikv

RUN mkdir -p /data

ENTRYPOINT ["minikv"]
