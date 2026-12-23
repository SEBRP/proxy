# sv-proxy

> **AI usage:** All code in this project was written by hand. The commits that removed the private-token usage from CI/Docker builds and that cleaned up this README were made with AI assistance (Claude). Design docs and research notes for this project were created with AI.

Transparent UDP proxy for Garry's Mod that routes players between multiple SRCDS backends. Players connect to a single address and are transferred between backends with a brief loading screen.

```mermaid
graph LR
    A[GMod Client] -->|UDP| P[sv-proxy :27015]
    P -->|UDP| B1[Backend :27016]
    P -->|UDP| B2[Backend :27017]
    P -->|UDP| B3[Backend :27018]
```

During normal gameplay the proxy is a zero-inspection UDP relay — raw bytes copied between client and backend without touching the payload.

## Features

- Transparent UDP relay with per-session backend sockets
- Player transfers via `retry` injection — see [STEAM_AUTH.md](STEAM_AUTH.md)
- SteamID-based routing rules and transfer intents
- Password injection into `C2S_CONNECT` (hides backend passwords from clients)
- Offline rejection with configurable message
- Steam server browser registration via Steamworks SDK (proxy appears as the server)
- `A2S_INFO` answered directly with live player counts
- Daemon integration via gRPC — server list, routing rules, transfer commands, real IP forwarding
- Rate limiting per IP on new connection handshakes
- TUI dashboard (auto-detected TTY) — servers, players, transfer trigger
- Prometheus metrics endpoint
- Daily file logging, hot config reload (SIGHUP), graceful shutdown

## Architecture

| Component | Source | Description |
| --- | --- | --- |
| Relay workers | [src/relay.rs](src/relay.rs) | `recv_from`/`send_to` loop; multiple workers share the listener socket |
| OOB handler | [src/proxy/handlers.rs](src/proxy/handlers.rs) | Connection handshakes, A2S queries, transfer intent lookup on reconnect |
| Transfer engine | [src/session/transfer_intent.rs](src/session/transfer_intent.rs) | Retry injection, intent store with TTL |
| Daemon client | [src/daemon/](src/daemon/) | gRPC client; auto-reconnects with cached state |
| Session store | [src/session/](src/session/) | `DashMap` of client address → backend socket + auth state |
| Rate limiter | [src/rate_limiter.rs](src/rate_limiter.rs) | Per-IP sliding window on handshakes |

## Deployment

Run with `--network host` to avoid Docker bridge NAT overhead on per-player ephemeral sockets — see the comment in the [Dockerfile](Dockerfile).

```bash
docker build -t sv-proxy .
docker run --network host -v ./config.toml:/app/config.toml sv-proxy
```

Configure via [config.toml](config.toml). Backend servers are managed dynamically by the daemon — no restart needed when backends change.

**Backend hiding:** set a `password` on each backend server in the daemon config. The proxy injects it into every `C2S_CONNECT`, so players connect transparently while direct joins are blocked by `sv_password`.

**Server browser:** the proxy registers with Steam's master servers via the Steamworks SDK. Backends do not need GSLTs or `+hostport`.

## Building

```bash
cargo build --release
```

Requires Rust 1.85+ (2024 edition). The binary auto-detects TTY — launches TUI with one, headless otherwise.

## Metrics

Set `metrics_bind` in `config.toml` to enable the Prometheus endpoint. Grafana dashboard at `grafana/dashboards/proxy.json`.

## Known Limitations

- Player count in the proxy hostname reflects only this proxy, not the whole network
- Transfer intents are keyed by client IP — clients behind NAT sharing an IP may collide (last intent wins)

## Related projects

- [multi-server-stack](https://github.com/SEBRP/multi-server-stack): guide for connecting all of the projects below, with an example compose file.
- [gRPC-connector](https://github.com/SEBRP/gRPC-connector): the daemon that manages backends and routing rules for the proxy, plus the GMod module and addon.
- [multi-server-common](https://github.com/SEBRP/multi-server-common): shared library, fetched automatically by Cargo.
- [game-server](https://github.com/SEBRP/game-server): Docker stack for the backend servers.
- [voice-relay](https://github.com/SEBRP/voice-relay): cross-server voice chat.

## License

[MITNC-1.0](LICENSE) (MIT with an exclusion for Anthropic and its affiliates, source-available).
