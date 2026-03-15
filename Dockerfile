# ─── Build stage ───
FROM rust:1.93-slim AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config git ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY Cargo.toml Cargo.lock* ./
COPY src/ src/

# Build with .netrc for GitHub authentication
RUN --mount=type=secret,id=git_token \
    echo "machine github.com login x-access-token password $(cat /run/secrets/git_token)" > ~/.netrc && \
    chmod 600 ~/.netrc && \
    CARGO_NET_GIT_FETCH_WITH_CLI=true cargo build --release && \
    strip target/release/sv-proxy && \
    rm ~/.netrc

# ─── Steam SDK redistributable ───
# Download steamclient.so via SteamCMD (app 1007).
FROM steamcmd/steamcmd:ubuntu-24 AS steamcmd

RUN steamcmd \
    +@sSteamCmdForcePlatformType linux \
    +force_install_dir /opt/steam_redist \
    +login anonymous \
    +app_update 1007 validate \
    +quit

# ─── Runtime stage ───
FROM debian:trixie-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/sv-proxy /usr/local/bin/sv-proxy

# Steamworks runtime libraries — required for Steam Game Server registration.
# libsteam_api.so is bundled by steamworks-sys at build time.
COPY --from=builder /build/target/release/libsteam_api.so /usr/local/lib/
# steamclient.so is the core Steam engine, loaded at runtime.
COPY --from=steamcmd /opt/steam_redist/linux64/steamclient.so /usr/local/lib/
RUN ldconfig

COPY config.toml /app/config.toml

# The proxy port — expose as UDP only. The actual port depends on config.toml.
EXPOSE 27015/udp
# Prometheus metrics (HTTP) — scraped by Prometheus on the internal network.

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
#   docker run --network host -v ./config.toml:/app/config.toml sv-proxy
#
# If you must use bridge networking (e.g. orchestration constraints),
# increase the conntrack table size:
#   sysctl -w net.netfilter.nf_conntrack_max=262144
# ──────────────────────────────────────────────────────────────────────────

ENTRYPOINT ["sv-proxy"]
CMD ["--config", "/app/config.toml"]
