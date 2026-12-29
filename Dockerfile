# =============================================================================
# Prism RPC Aggregator - Production Dockerfile
# Multi-stage build for minimal image size (~80-120MB)
# =============================================================================

# -----------------------------------------------------------------------------
# Stage 1: UI - Build the admin UI, which becomes a part of the server
# -----------------------------------------------------------------------------
# The files are the same for every platform
FROM --platform=$BUILDPLATFORM node:22-bookworm-slim AS ui

WORKDIR /ui
COPY ui/package.json ui/package-lock.json ./
RUN npm ci
COPY ui/ ./
RUN npm run build

# -----------------------------------------------------------------------------
# Stage 2: Builder - Compile Rust application
# -----------------------------------------------------------------------------
FROM rustlang/rust:nightly-bookworm AS builder

# Install build dependencies (no OpenSSL needed - using rustls)
RUN apt-get update && apt-get install -y \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Copy workspace manifests first for better layer caching
COPY Cargo.toml Cargo.lock ./
# rustup installs the compiler that the tests use
COPY rust-toolchain.toml ./
COPY crates/ ./crates/
# Compiled into the binaries, which create the API key database with it
COPY db/init.sql ./db/init.sql
# Compiled into prism-cli, which writes it with "config generate"
COPY config/example.toml ./config/example.toml

# Fetch dependencies (cached unless Cargo.toml changes)
RUN cargo fetch

# After the dependencies, so that a change of the UI does not fetch them again
COPY --from=ui /ui/dist ./ui/dist

# Shown in the settings of the admin UI. Without them, it says "Not recorded"
ARG GIT_COMMIT
ARG BUILD_DATE

# Build release binaries
# Profile settings from workspace Cargo.toml:
#   - opt-level = 3, lto = true, codegen-units = 1, strip = true
# Some ARM systems have memory pages of 64 KB, and the allocator has to be built for them
RUN if [ "$(uname -m)" = aarch64 ]; then export JEMALLOC_SYS_WITH_LG_PAGE=16; fi; \
    cargo build --release --bin server --bin cli

# -----------------------------------------------------------------------------
# Stage 3: Runtime - Minimal Debian image
# -----------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

# Install runtime dependencies
# - ca-certificates: For HTTPS upstream connections (rustls uses system certs)
# - curl: For health checks
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Create non-root user for security
RUN groupadd -r prism && useradd -r -g prism -u 1000 prism

# Create application directories
RUN mkdir -p /app/config /app/db /app/logs && \
    chown -R prism:prism /app

WORKDIR /app

# Copy binaries from builder
COPY --from=builder /build/target/release/server /usr/local/bin/prism-server
COPY --from=builder /build/target/release/cli /usr/local/bin/prism-cli

# Copy default configuration
COPY config/config.toml /app/config/config.toml

# Set ownership
RUN chown prism:prism /usr/local/bin/prism-server /usr/local/bin/prism-cli

# Switch to non-root user
USER prism

# Environment configuration
ENV PRISM_CONFIG=/app/config/config.toml

# RPC endpoint, also serves /health and /metrics
EXPOSE 3030

# Health check using the /health endpoint
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -sf http://localhost:3030/health || exit 1

# Run the server
ENTRYPOINT ["/usr/local/bin/prism-server"]

# Build metadata
LABEL org.opencontainers.image.title="Prism RPC Aggregator" \
      org.opencontainers.image.description="High-performance Ethereum RPC aggregator with intelligent caching and load balancing" \
      org.opencontainers.image.version="0.7.0" \
      org.opencontainers.image.vendor="Prism" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.source="https://github.com/prismrpc/prism"
