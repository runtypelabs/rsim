# Multi-stage container image for the hosted `rsim-runner` HTTP/NDJSON server.
# Build from the repository root:
#   docker build -f containers/rsim-runner/Dockerfile -t rsim-runner:local .

FROM rust:1-slim-bookworm AS builder
WORKDIR /build
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config libssl-dev && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p rsim-runner --bin rsim-runner && strip /build/target/release/rsim-runner

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git python3 curl && rm -rf /var/lib/apt/lists/*
RUN mkdir -p /var/lib/rsim
COPY --from=builder /build/target/release/rsim-runner /usr/local/bin/rsim-runner
RUN /usr/local/bin/rsim-runner --version

ENV RSIM_DATA_DIR=/var/lib/rsim
EXPOSE 8080
HEALTHCHECK --interval=10s --timeout=3s --start-period=5s --retries=3 \
  CMD curl -fsS http://127.0.0.1:8080/health || exit 1

ENTRYPOINT ["/usr/local/bin/rsim-runner"]
CMD ["--host", "0.0.0.0", "--port", "8080", "--data-dir", "/var/lib/rsim"]
