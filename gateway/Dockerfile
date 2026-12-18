FROM rust:1.94.1-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY gateway/Cargo.toml gateway/Cargo.lock ./
COPY gateway/.cargo/ .cargo/
COPY gateway/src/ src/
RUN --mount=type=cache,id=rtp-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=rtp-cargo-target,target=/build/target \
    cargo build --locked --release && cp target/release/rtp-bridge /rtp-bridge

FROM debian:bookworm-slim AS runtime
RUN install -d -o 10001 -g 10001 /data
COPY --from=build /rtp-bridge /usr/local/bin/
USER 10001:10001
ENTRYPOINT ["rtp-bridge"]

FROM runtime AS migrate
COPY database/migrations/ /app/migrations/
ENV RTP_MIGRATIONS_DIR=/app/migrations
CMD ["migrate"]

FROM runtime AS gateway
COPY database/queries/ /app/queries/
COPY frontend/ /app/frontend/
ENV RTP_SQL_DIR=/app/queries RTP_FRONTEND_DIR=/app/frontend
