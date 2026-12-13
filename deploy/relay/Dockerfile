FROM rust:1-bookworm AS builder

RUN cargo install iroh-relay --version 1.7.0 --locked --features server

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/local/cargo/bin/iroh-relay /usr/local/bin/iroh-relay

EXPOSE 80/tcp 443/tcp 7842/udp

ENTRYPOINT ["/usr/local/bin/iroh-relay"]
CMD ["--config-path", "/etc/iroh-relay/iroh-relay.toml"]
