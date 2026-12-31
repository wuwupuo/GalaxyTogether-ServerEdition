# syntax=docker/dockerfile:1
#
# Build from the rust/ workspace directory:
#   docker build -f deploy/Dockerfile -t galaxy-server .
#
# The server is UDP-only (QUIC). Only UDP 4433 is exposed; no TCP port is
# published or listened on.

# ---- build stage -----------------------------------------------------------
FROM rust:1.100-slim-bookworm AS builder

# ring and zstd-sys compile C/asm sources, so a C toolchain is required.
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# Copy the workspace manifests and sources. (No Windows artifacts are needed.)
COPY Cargo.toml Cargo.lock ./
COPY galaxy-proto ./galaxy-proto
COPY galaxy-client ./galaxy-client
COPY galaxy-client-ffi ./galaxy-client-ffi
COPY galaxy-server ./galaxy-server
COPY deploy ./deploy

RUN cargo build --release --locked --bin galaxy-server

# ---- runtime stage ---------------------------------------------------------
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends libgcc-s1 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --user-group --home-dir /var/lib/galaxy --shell /usr/sbin/nologin galaxy \
    && install -d -o galaxy -g galaxy -m 0700 /var/lib/galaxy

COPY --from=builder /src/target/release/galaxy-server /usr/local/bin/galaxy-server
# Example configuration. The default has create_key="" for easy local testing;
# mount a production config over this path (or pass --create-key) before
# exposing the server, and set public_host.
COPY deploy/server.example.json /etc/galaxy/server.json

USER 10001:10001
VOLUME ["/var/lib/galaxy"]
EXPOSE 4433/udp
ENV RUST_LOG=info

ENTRYPOINT ["/usr/local/bin/galaxy-server"]
CMD ["--config", "/etc/galaxy/server.json", "--data-dir", "/var/lib/galaxy"]
