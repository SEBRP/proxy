# ─── Build stage ───
FROM rust:1.93-slim AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    openssh-client pkg-config git \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY Cargo.toml Cargo.lock* ./
COPY src/ src/

# Set up SSH for private repos
RUN --mount=type=secret,id=ssh_key \
    mkdir -p ~/.ssh && \
    ssh-keyscan -H github.com >> ~/.ssh/known_hosts && \
    cp /run/secrets/ssh_key ~/.ssh/id_rsa && \
    chmod 600 ~/.ssh/id_rsa && \
    git config --global url."git@github.com:".insteadOf "https://github.com/" && \
    git config --global url.ssh://git@github.com/.insteadOf https://github.com/

# Build in release mode with LTO
RUN --mount=type=secret,id=ssh_key \
    CARGO_NET_GIT_FETCH_WITH_CLI=true \
    cargo build --release && strip target/release/sv-proxy

# ─── Runtime stage ───
FROM debian:trixie-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/sv-proxy /usr/local/bin/sv-proxy
COPY config.toml /etc/sv-proxy/config.toml

# The proxy port — expose as UDP only. The actual port depends on config.toml.
EXPOSE 27015/udp
# Prometheus metrics (HTTP) — scraped by Prometheus on the internal network.
EXPOSE 9100/tcp

# Log files are written here (→ mount a volume or host path).
VOLUME ["/logs"]

# ──────────────────────────────────────────────────────────────────────────
# IMPORTANT: Run with --network host in production!
#
# sv-proxy binds one ephemeral UDP socket per player (for backend comms).
# Docker's bridge networking NATs every ephemeral port, adding:
#   - ~50-100µs of extra latency per packet (conntrack lookup)
#   - Port mapping table bloat under high player counts
#   - Risk of conntrack table exhaustion (default 65536 entries)
#
# With --network host the container shares the host's network stack
# directly — zero NAT overhead, full ephemeral port range, and
# accurate client source IPs in logs.
#
#   docker run --network host -v ./config.toml:/etc/sv-proxy/config.toml sv-proxy
#
# If you must use bridge networking (e.g. orchestration constraints),
# increase the conntrack table size:
#   sysctl -w net.netfilter.nf_conntrack_max=262144
# ──────────────────────────────────────────────────────────────────────────

ENTRYPOINT ["sv-proxy"]
CMD ["--config", "/etc/sv-proxy/config.toml"]
