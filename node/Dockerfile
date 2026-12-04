# Build stage
# The image is the toolchain rust-toolchain.toml pins. Pin the -bookworm variant so the binary
# links against the same glibc as the bookworm runtime stage below (the default rust:slim tracks
# Debian trixie, whose newer glibc is absent on bookworm → GLIBC_2.38 not found).
FROM rust:1.100.1-slim-bookworm AS builder
# Build with the image's own toolchain as shipped. Without this, rustup reads the copied-in
# rust-toolchain.toml and downloads the components and cross targets it lists for local
# development (rust-src, rust-analyzer, wasm, windows, musl, aarch64), which the build doesn't
# use. scripts/check_toolchain_pin.sh keeps this, the image tag and the toolchain file in step.
ENV RUSTUP_TOOLCHAIN=1.100.1
WORKDIR /app
RUN apt-get update && apt-get install -y \
    pkg-config \
    libssl-dev \
    git \
    && rm -rf /var/lib/apt/lists/*

# Copy manifests and cargo config
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY .cargo ./.cargo

# Copy workspace crates
COPY router ./router
COPY common ./common
COPY scripts ./scripts
COPY node ./node

# Prefetch dependencies to warm cargo cache
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo fetch

# Build release binary and copy it out of the cache-mounted target dir
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo build --release -p gas-killer-node && \
    cp /app/target/release/gas-killer-node /usr/local/bin/gas-killer-node

# Runtime stage
FROM debian:bookworm-slim

# Install runtime dependencies
RUN apt-get update && apt-get install -y \
    ca-certificates \
    libssl3 \
    curl \
    procps \
    && rm -rf /var/lib/apt/lists/*

# Create a non-root user
RUN useradd -m -u 1000 -s /bin/bash appuser

# Copy the binary from builder
COPY --from=builder /usr/local/bin/gas-killer-node /usr/local/bin/gas-killer-node

# Set ownership and working directory. /app/data is the runtime storage directory
# (STORAGE_DIR); creating it owned by appuser here means a named volume mounted there inherits
# writable ownership.
WORKDIR /app
RUN mkdir -p /app/data && chown -R appuser:appuser /app

# Switch to non-root user
USER appuser

# Expose port for P2P
EXPOSE 3001

# Run the binary
ENTRYPOINT ["gas-killer-node"]
