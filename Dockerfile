# ─── Steam SDK redistributable (independent — runs in parallel with build) ───
FROM steamcmd/steamcmd:ubuntu-24 AS steamcmd

RUN steamcmd \
    +@sSteamCmdForcePlatformType linux \
    +force_install_dir /opt/steam_redist \
    +login anonymous \
    +app_update 1007 validate \
    +quit

# ─── Build stage ───
FROM rust:1.94.1-slim-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config git ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# 1) Copy manifests + build script + proto (changes rarely)
COPY Cargo.toml Cargo.lock* build.rs ./
COPY proto/ proto/

# 2) Dummy source to pre-build dependencies (cached layer)
RUN mkdir src && echo "fn main() {}" > src/main.rs

RUN --mount=type=secret,id=git_token \
    --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    echo "machine github.com login x-access-token password $(cat /run/secrets/git_token)" > ~/.netrc && \
    chmod 600 ~/.netrc && \
    CARGO_NET_GIT_FETCH_WITH_CLI=true cargo build --release && \
    rm ~/.netrc

# 3) Copy real source and rebuild (only this layer invalidates on code changes)
COPY src/ src/
RUN touch src/main.rs

RUN --mount=type=secret,id=git_token \
    --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    echo "machine github.com login x-access-token password $(cat /run/secrets/git_token)" > ~/.netrc && \
    chmod 600 ~/.netrc && \
    CARGO_NET_GIT_FETCH_WITH_CLI=true cargo build --release && \
    rm ~/.netrc && \
    # Copy artifacts out of the cache mount (cache mounts are not part of the layer)
    cp target/release/sv-proxy /tmp/sv-proxy && \
    strip /tmp/sv-proxy && \
    find target/release/build -name "libsteam_api.so" -exec cp {} /tmp/libsteam_api.so \;

# ─── Runtime stage ───
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --no-create-home --shell /usr/sbin/nologin appuser

WORKDIR /app

# Compiled binary
COPY --from=builder /tmp/sv-proxy /app/sv-proxy

# Steamworks runtime libraries
COPY --from=builder /tmp/libsteam_api.so /usr/local/lib/
COPY --from=steamcmd /opt/steam_redist/linux64/steamclient.so /usr/local/lib/

# Steam SDK setup + directories + appid — single layer
RUN ldconfig && \
    mkdir -p /home/appuser/.steam/sdk64 && \
    ln -s /usr/local/lib/steamclient.so /home/appuser/.steam/sdk64/steamclient.so && \
    chown -R appuser:appuser /home/appuser && \
    echo "4000" > /app/steam_appid.txt && \
    mkdir -p /var/sv-proxy/logs /app/certs && chown -R appuser:appuser /var/sv-proxy /app/certs

# Default config — override at runtime by mounting /app/config.toml
COPY config.toml /app/config.toml

USER appuser

EXPOSE 27015/udp
VOLUME ["/var/sv-proxy/logs"]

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

ENTRYPOINT ["/app/sv-proxy"]
CMD ["--config", "/app/config.toml"]
