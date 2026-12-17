FROM rust:1.98.1-slim-bookworm AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock rust-toolchain.toml pyth_lazer_list.json ./
COPY src ./src
COPY program/ephemeral-oracle/programs/ephemeral-oracle/src/wire.rs program/ephemeral-oracle/programs/ephemeral-oracle/src/wire.rs
RUN cargo build --locked --release

FROM debian:bookworm-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && \
    apt-get clean && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=builder /app/target/release/ephemeral-pricing-oracle /usr/local/bin/

CMD ["/usr/local/bin/ephemeral-pricing-oracle"]
