# syntax=docker/dockerfile:1

# Build arguments (declared globally so they're available to all stages)
ARG RUST_VERSION=1.100.1
ARG FALKORDB_VERSION=6.4.2

# --- Stage 1: Toolchain with cargo-chef ---
FROM rust:${RUST_VERSION}-slim-bookworm AS chef

RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    pkg-config \
    libssl-dev \
    libclang-dev \
    && rm -rf /var/lib/apt/lists/*

RUN cargo install cargo-chef --locked --version 0.1.79

WORKDIR /src

# --- Stage 2: Workspace sources ---
FROM chef AS sources

COPY Cargo.toml Cargo.lock ./
COPY parser/ parser/
COPY mapper/ mapper/
COPY storage/ storage/
COPY module/ module/
COPY sparql-http/ sparql-http/
COPY tests-e2e/Cargo.toml tests-e2e/Cargo.toml
COPY tests-compliance/Cargo.toml tests-compliance/Cargo.toml

# Create dummy sources for test crates (not built, but needed for workspace resolution)
RUN mkdir -p tests-e2e/src tests-compliance/src && \
    echo "pub fn _dummy() {}" > tests-e2e/src/lib.rs && \
    echo "" > tests-e2e/src/e2e.rs && \
    echo "" > tests-e2e/src/benchmarks.rs && \
    echo "" > tests-e2e/src/upgrade.rs && \
    echo "pub fn _dummy() {}" > tests-compliance/src/lib.rs

# --- Stage 3: Dependency recipe ---
FROM sources AS planner
RUN cargo chef prepare --recipe-path recipe.json

# --- Stage 4: Build the FalkorSemantic module ---
FROM chef AS builder

# Dependencies get their own layer, rebuilt only when manifests or Cargo.lock change
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json \
    --package falkorsemantic-module --package falkorsemantic-http

COPY --from=sources /src/ ./
RUN cargo build --release --package falkorsemantic-module --package falkorsemantic-http && \
    test -f target/release/libfalkorsemantic_module.so

# --- Stage 5: Production runtime ---
FROM falkordb/falkordb:${FALKORDB_VERSION}

LABEL org.opencontainers.image.title="FalkorSemantic" \
      org.opencontainers.image.description="FalkorDB with RDF and SPARQL support" \
      org.opencontainers.image.source="https://github.com/FalkorDB/FalkorSemantic" \
      org.opencontainers.image.licenses="AGPL-3.0"

# Copy the compiled module
COPY --from=builder /src/target/release/libfalkorsemantic_module.so \
     /var/lib/falkordb/bin/falkorsemantic.so
COPY --from=builder /src/target/release/falkorsemantic-http /usr/local/bin/falkorsemantic-http

# Copy custom entrypoint that loads both modules
COPY docker/run-semantic.sh /var/lib/falkordb/bin/run-semantic.sh
RUN chmod +x /var/lib/falkordb/bin/run-semantic.sh

# The base image lets FalkorDB return only the first 10,000 rows of a result. All else is as there.
ENV FALKORDB_ARGS="MAX_QUEUED_QUERIES 25 TIMEOUT 1000 RESULTSET_SIZE -1"

EXPOSE 6379

ENTRYPOINT ["/var/lib/falkordb/bin/run-semantic.sh"]
