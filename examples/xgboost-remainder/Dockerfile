# ---- Stage 1: Build --------------------------------------------------------
# Keep in sync with RUST_VERSION in .github/workflows/rust-ci.yml
FROM rust:1.92-bookworm AS builder

WORKDIR /build

# Copy manifest + lockfile first for layer caching
COPY Cargo.toml Cargo.lock ./

# Copy source code (benches/ too: Cargo.toml declares a [[bench]] target and
# cargo rejects the manifest when its source file is missing)
COPY src/ src/
COPY benches/ benches/
# Vendored Remainder shared-types (Cargo.toml [patch] points here)
COPY third_party/ third_party/

# Build in release mode (only the main binary)
RUN cargo build --release --bin xgboost-remainder

# ---- Stage 2: Runtime ------------------------------------------------------
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

RUN adduser --disabled-password --gecos "" appuser

COPY --from=builder /build/target/release/xgboost-remainder /usr/local/bin/xgboost-remainder
COPY sample_model.json /app/model.json

RUN chown -R appuser:appuser /app

USER appuser

EXPOSE 3000

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD curl -fsS http://localhost:3000/health || exit 1

ENTRYPOINT ["xgboost-remainder"]
CMD ["--model", "/app/model.json", "--serve", "--host", "0.0.0.0", "--port", "3000"]
