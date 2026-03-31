# sv-proxy

A transparent UDP proxy for the Source Engine (Garry's Mod) that enables seamless player transfers between backend SRCDS instances. Players see a brief loading screen instead of a full disconnect and reconnect.

> **Status:** Proxy relay, session management, Steam server browser registration, health checking, and daemon integration are implemented and validated in production. Transfers use the `retry` concommand approach — the proxy injects a `NET_StringCmd("retry")` packet, causing the client to cleanly disconnect and reconnect with a fresh Steam auth ticket, routed to the target backend via transfer intents. No sequence translation or auth ticket reuse needed.

---

## Table of Contents

- [Overview](#overview)
- [Why a Proxy?](#why-a-proxy)
- [Architecture](#architecture)
- [How Transfers Work](#how-transfers-work)
- [Transfer Speed](#transfer-speed)
- [Features](#features)
- [Remaining Risks](#remaining-risks)
- [Configuration](#configuration)
- [Deployment](#deployment)
- [Building](#building)
- [Metrics](#metrics)

---

## Overview

sv-proxy sits between Garry's Mod clients and multiple SRCDS backend servers. Clients connect to the proxy's address and are transparently routed to a default backend. When a transfer is triggered, the proxy swaps the underlying backend connection while keeping the client's UDP session alive.

### What's Implemented

- Transparent UDP relay — clients connect through the proxy and play normally
- Steam server browser registration via Steamworks SDK (proxy appears as a server, no SRCDS `+hostport` needed)
- A2S query handling (`A2S_INFO` answered directly by the proxy with live player counts)
- Steam authentication (auth ticket forwarded to backend, `BeginAuthSession()` succeeds)
- Session management, rate limiting, graceful shutdown, config hot-reload
- Offline rejection flow (S2C_CHALLENGE with S2C_MAGICVERSION → C2S_CONNECT → reject popup)
- Password injection on initial connections and transfers
- Daemon integration via gRPC — server list, routing rules, transfer commands, health status, real IP forwarding
- Transfer via `retry` concommand — fresh auth ticket per backend, no sequence translation needed
- SteamID-based routing with transfer intents and triage-based redirect

```mermaid
graph LR
    A[GMod Client] -->|UDP| P[sv-proxy :27015]
    P -->|UDP| B1[Backend: lobby :27016]
    P -->|UDP| B2[Backend: darkrp-1 :27017]
    P -->|UDP| B3[Backend: darkrp-2 :27018]
```

During normal gameplay the proxy is a zero-inspection UDP relay --- it copies raw bytes between the client socket and the backend socket without touching the payload. Protocol awareness is limited to the brief transfer window.

---

## Why a Proxy?

Several approaches were evaluated before settling on a transparent proxy:

### Server Interconnection

Backend SRCDS instances communicate with each other and redirect players directly. When a transfer is needed, the source server triggers a client redirect via `permissions.AskToConnect`, which prompts the client with a connection permission dialog. If the player accepts, the client disconnects from server A and connects to server B as a fresh connection. A client-side binary module could keep GMA addons mounted across the reconnect so content does not need to be re-downloaded, but the player still goes through the full Steam authentication handshake, string table download, and entity baseline phase on the new server.

- **Complexity:** Medium. No protocol parsing or proxy layer needed. Server-side logic coordinates transfers between backends and triggers the redirect.
- **Transfer experience:** Full disconnect/reconnect cycle. The client closes its connection to server A, performs a fresh Steam auth handshake with server B, downloads string tables and the entity baseline from scratch. A client-side content caching module can avoid re-downloading addons, but the connection setup overhead remains. The player also sees a permission prompt before the transfer begins.
- **What it gives us:** Simple architecture with no intermediary process. But every transfer is a visible disconnect/reconnect with a permission dialog, and the player can decline.

### SRCDS Rewrite

Writing a custom game server from scratch that speaks the Source Engine network protocol, replacing Valve's SRCDS entirely. Vanilla GMod clients must be able to connect, which means the server must correctly implement the full connection handshake (`A2S_GETCHALLENGE`, `S2C_CHALLENGE`, `C2S_CONNECT`, `S2C_CONNECTION`), the signon state machine (states 0--6), string table creation and replication, delta-compressed entity networking (`svc_PacketEntities` with `SendTable` encoding), and all the SVC/CLC message types the client expects. Essentially reimplementing the networking half of `CBaseServer`, `CBaseClient`, and `CNetChan` from the Source Engine.

- **Complexity:** Extreme. The Source Engine protocol is only partially documented; the rest must be reverse-engineered from the SDK 2013 source and live packet captures. Entity delta compression alone (SendTables, DataTables, property encoding) is thousands of lines of code. Any protocol mismatch causes the client to silently disconnect or crash. GMod updates can change message IDs, entity encodings, or handshake behavior at any time.
- **Transfer experience:** Full control. Since the server is custom, it could load multiple maps simultaneously within a single process and transfer players between them internally --- no external proxy, no reconnect. The server would hold the client connection, send a signon reset with the new map's data, and continue the session. It could also run multiple game instances (different gamemodes, different maps) in isolated contexts while sharing the networking layer, making transfers an internal state swap rather than a network event.
- **What it gives us:** Complete flexibility over the server architecture, networking, and game logic. But the effort to reach a working state that is compatible with vanilla GMod clients is prohibitive, and the maintenance burden of tracking engine updates makes it impractical.

### Full Protocol Proxy

A proxy that fully parses every Source Engine message at the bit level. Maintains complete entity state tables, string table caches, and delta compression baselines per client. During a transfer it could stitch entity state from the new backend onto the client's existing baseline, theoretically allowing a transfer with zero loading screen (no signon reset, no map reload). This is conceptually equivalent to what BungeeCord does for Minecraft, but the Source Engine's delta-compressed entity networking, client-side prediction, and bit-packed message format make it orders of magnitude more complex.

- **Complexity:** Extreme (multiple person-months, 2+ developers). Requires reimplementing `CNetChan`, `CBaseClient` signon state machine, `SendTable` delta encoding, and all ~30 SVC/CLC message types. Maintenance burden is high --- any GMod update that changes message IDs or entity encoding breaks the proxy.
- **Transfer experience:** Could potentially avoid the loading screen entirely by stitching entity state seamlessly. The client would not need a signon reset at all.
- **What it gives us:** The ideal user experience, but at a cost that is not feasible for a small team and with ongoing maintenance risk.

### Thin Relay Proxy (This Project)

A UDP relay that forwards packets between client and backend without inspecting the payload during normal gameplay. Protocol awareness is limited to:

1. **OOB packet detection** (4-byte `0xFFFFFFFF` prefix check) for connection handshakes and server queries.
2. **One injected packet** (`NET_StringCmd("retry")`) that triggers the client to disconnect and reconnect with a fresh Steam auth ticket.
3. **Transfer intent routing** — on reconnect, the proxy routes the client to the target backend instead of the default.

The client performs a standard full reconnect (OOB handshake, signon, content loading) against the new backend through the proxy. No sequence translation or signon state manipulation needed.

- **Complexity:** Medium. No bit-level message parsing of game data. The only constructed packet is the retry command.
- **Transfer experience:** The client sees a brief loading screen (reconnect to the same proxy address). Workshop content is cached from the first connection. The dominant cost is Lua file re-transfer.
- **What it gives us:** Reliable transfers with real Steam auth per backend, at a fraction of the implementation cost of a full protocol proxy.

---

## Architecture

```mermaid
graph TB
    subgraph "sv-proxy process"
        RW["Relay Workers<br/>(async UDP relay)"]
        OOB["OOB Handler<br/>Challenge / Connect / Query"]
        TE["Transfer Engine<br/>retry injection + intent routing"]
        DC["Daemon Client<br/>(gRPC)"]
        TUI["TUI / Headless<br/>Live dashboard"]
        MET["Prometheus Metrics"]
    end

    Client["GMod Clients"] -- "UDP :27015" --> RW
    RW -- "UDP ephemeral" --> Backend["SRCDS Backends"]
    OOB -- "A2S queries" --> Backend
    DC -- "gRPC :50052" --> Daemon["MultiServer Daemon"]
    Daemon -- "gRPC :50051" --> Backend
    TUI -. "Transfer command" .-> TE
    DC -. "Routing, transfers,<br/>server list" .-> OOB
```

### Core Components

| Component | Purpose |
|---|---|
| **Relay Workers** | `recv_from` / `send_to` loop per packet. Multiple workers share the listener socket via `tokio`. Backend→client relay is handled by `spawn_backend_relay` (`src/relay.rs`), shared between initial connections and post-transfer relays. |
| **Session Store** | Concurrent `DashMap` mapping client addresses to backend sockets and auth tickets. |
| **OOB Handler** | Detects connectionless packets (4-byte `0xFFFFFFFF` prefix). Routes queries statelessly, creates sessions on `A2S_GETCHALLENGE`. Checks transfer intents on reconnect. |
| **Transfer Engine** | Injects `NET_StringCmd("retry")` into the client's channel stream. Stores transfer intent (SteamID → target backend) with TTL. On reconnect, routes to target and injects backend password. |
| **Rate Limiter** | Per-IP sliding window rate limiter on new connection handshakes (`src/rate_limiter.rs`). |
| **Daemon Client** | gRPC client connecting to the MultiServer daemon (`src/daemon_client.rs`). Receives server list, routing rules, transfer commands, and health status. Reports real client IPs back to the daemon. Auto-reconnects with 5s backoff; cached state preserved during disconnects. |
| **TUI** | Interactive terminal dashboard (ratatui) showing servers, players, and logs. Transfers can be triggered from the player list. Falls back to headless mode when no TTY is detected. |

---

## How Transfers Work

The proxy uses the `retry` console command to trigger player transfers. When a transfer is requested, the proxy injects a `NET_StringCmd("retry")` channel packet into the client's stream. The client executes `retry`, which performs a full `Disconnect()` (canceling the old auth ticket) followed by a reconnect to the proxy address (generating a fresh auth ticket). The proxy recognizes the returning client via a transfer intent and routes them to the target backend.

```mermaid
sequenceDiagram
    participant C as Client
    participant P as sv-proxy
    participant A as Backend A
    participant B as Backend B

    Note over C,A: Normal gameplay (pure relay)
    C->>P: game packets
    P->>A: game packets (raw copy)
    A->>P: game packets
    P->>C: game packets (raw copy)

    Note over P: Transfer triggered
    P->>P: Store transfer intent (client → Backend B)
    P->>C: NET_StringCmd("retry")
    Note over C: Client executes retry

    C->>P: Disconnect (CancelAuthTicket)
    C->>P: A2S_GETCHALLENGE (fresh connection)
    P->>C: S2C_CHALLENGE
    C->>P: C2S_CONNECT (fresh auth ticket)
    Note over P: Transfer intent found → route to B
    P->>B: C2S_CONNECT (with password injection)
    B->>P: S2C_CONNECTION
    P->>C: S2C_CONNECTION

    Note over C,B: Normal gameplay on Backend B
```

### Key Details

- **Fresh auth tickets** -- Each transfer generates a new Steam auth ticket via the client's natural reconnect flow. No ticket reuse, no `BeginAuthSession` conflicts.
- **Post-injection seq/ack fixup** -- The injected retry packet creates a brief seq/ack mismatch (+1/-1) that the proxy patches until the client disconnects (a few packets at most).
- **Transfer intents** -- Keyed by SteamID, stored with a TTL (configurable, default 15s). Consumed on reconnect or expired if the client never returns.
- **Password injection** -- The proxy injects per-backend passwords into `C2S_CONNECT` on the reconnect, same as initial connections.

---

## Transfer Speed

The transfer uses `retry`, which triggers a full disconnect/reconnect cycle. The client performs a fresh OOB handshake and signon sequence with the new backend. Workshop addons are cached from the first connection (0s), but Lua files are re-sent in full. The dominant cost is the Lua transfer phase.

See [FAST_TRANSFER.md](../_old/FAST_TRANSFER.md) for a detailed analysis of connection phases and optimization strategies (gluapack, sv_minrate, workshop consolidation, etc.).

---

## Features

- **Transparent relay** -- Zero payload inspection during normal gameplay. Adds one userspace hop of latency per direction (two extra syscalls per packet).
- **Daemon integration** -- Connection to the MultiServer daemon via gRPC. The daemon provides dynamic server list, routing rules, health status, player transfers, and real client IP forwarding. The proxy reconnects automatically with cached state preserved.
- **SteamID-based routing** -- Extracts SteamID64 from C2S_CONNECT auth tickets. Supports per-SteamID routing rules, triage-based redirect on mismatch, and transfer intents for seamless server switching.
- **Steam server browser** -- The proxy registers itself with Steam's master servers via the Steamworks SDK (GameSocketShare mode). Hostname, map, gamemode, max_players, and live player count are controlled by `[steam_auth]` in config. No SRCDS `+hostport` trick needed.
- **Player transfers** -- Triggered from the TUI, the daemon, or programmatically via routing rules. Uses `retry` concommand injection for a clean reconnect with fresh auth.
- **A2S query handling** -- `A2S_INFO` is answered directly by the proxy with live player counts. `A2S_PLAYER` and `A2S_RULES` are handled by the Steamworks SDK or forwarded to the default backend.
- **Offline rejection** -- When all backends are down, clients get a configurable disconnect message instead of a silent timeout.
- **Health checking** -- Health status comes from the daemon, which tracks heartbeats from game servers.
- **Password injection** -- Optional per-backend `password` in config. The proxy replaces the client's password field inside `C2S_CONNECT` before forwarding -- both on initial connections and transfers.
- **Rate limiting** -- Per-IP sliding window on new connection handshakes.
- **Session reaping** -- Idle sessions cleaned up after configurable timeout. Sessions mid-transfer are exempt.
- **Graceful shutdown** -- SIGTERM/SIGINT disconnects all clients with a reason message before exiting.
- **Hot config reload** -- SIGHUP reloads `config.toml` without restart (parse errors logged, old config kept).
- **Panic isolation** -- Relay tasks wrapped in `catch_unwind`; a panic tears down only the affected session.
- **Prometheus metrics** -- Optional `/metrics` endpoint. See [METRICS.md](METRICS.md) for the full reference.
- **File logging** -- Optional daily log files (`YYYY/MM/DD.log`) written on a dedicated thread.
- **TUI dashboard** -- Interactive terminal UI showing servers, connected players, daemon connection status, and a scrollable log. Transfers can be initiated by selecting a player and choosing a target backend.

---

## Remaining Risks

| Risk | Severity | Notes |
| --- | --- | --- |
| **Transfer not yet tested e2e** | High | The retry-based transfer flow is implemented but not yet observed with real players. |
| **Client IP masking** | Low | The proxy reports real client IPs to the daemon, which forwards them to game servers. |
| **Added latency** | Low--Medium | One extra userspace hop per direction (two syscalls). Small on same-host/Docker deployments. |

---

## Configuration

Configuration is in `config.toml` (searched in the working directory by default). The proxy connects to the connector daemon via gRPC and receives server list, routing rules, health status, and transfer commands dynamically.

```toml
[proxy]
bind = "0.0.0.0:27015"
max_players = 128
session_timeout = 60
relay_workers = 2
rate_limit_per_ip = 3
transfer_intent_ttl = 15

[daemon]
address = "grpc-daemon:50052"
proxy_id = "sv-proxy-1"

# Optional mTLS (omit for plaintext on trusted networks)
# [daemon.tls]
# ca_cert = "certs/ca.crt"
# cert = "certs/proxy.crt"
# key = "certs/proxy.key"
# server_name = "daemon"
```

- The `proxy_id` must match the CN of the proxy's client certificate (when using mTLS).
- The daemon provides `default_server` and `offline_message` via the `RegisterProxy` response.

---

## Deployment

```mermaid
graph TB
    Internet["Internet"] --> Proxy["sv-proxy :27015<br/>(public)"]
    Proxy --> B1["lobby :27016<br/>default=true, GSLT"]
    Proxy --> B2["darkrp-1 :27017<br/>sv_lan 1"]
    Proxy --> B3["darkrp-2 :27018<br/>sv_lan 1"]

    style Proxy stroke:#333,stroke-width:2px
    style B1 stroke:#393,stroke-width:1px
    style B2 stroke:#393,stroke-width:1px
    style B3 stroke:#393,stroke-width:1px
```

### Server Browser Visibility

The proxy registers itself with Steam's master servers directly via the Steamworks SDK (`steamworks` crate, GameSocketShare mode). No SRCDS instance or `+hostport` workaround is needed — the proxy is the registered server.

Configure the `[steam_auth]` section in `config.toml`:

```toml
[steam_auth]
gslt = "YOUR_GSLT"                          # from steamcommunity.com/dev/managegameservers (App ID 4000)
hostname = "My Network [{players}/{max_players}]"  # {players} and {max_players} are replaced live
map = "gm_construct"
gamemode = "sandbox"
version = "2024.10.01"                       # must match current GMod version
```

- The proxy answers `A2S_INFO` directly with live player counts
- `A2S_PLAYER` and `A2S_RULES` are handled by the Steamworks SDK
- Hostname placeholders are updated every 5 seconds
- Backends do **not** need GSLTs or `+hostport` — only the proxy registers with Steam

### Docker

A multi-stage Dockerfile is included. In production, run with `--network host` to avoid Docker bridge NAT overhead on the per-player ephemeral sockets:

```bash
docker build -t sv-proxy .
docker run --network host -v ./config.toml:/app/config.toml sv-proxy
```

For a full Docker Compose stack (proxy + multiple GMod servers, addon management, Steam browser visibility), see [`deploy/`](deploy/).

### Backend Hiding

Backends can be hidden from direct connections via firewall rules or by not port-forwarding them. The proxy supports per-backend password injection — when a backend has a password configured (via the daemon), the proxy replaces the client's password field in every `C2S_CONNECT`, so players connect through the proxy transparently while direct joins are blocked by the backend's `sv_password`.

Keeping backends open to the public also works — there is no requirement to hide them.

---

## Building

Requires Rust 1.85+ (2024 edition).

```bash
cargo build --release
./target/release/sv-proxy
```

The binary auto-detects whether a TTY is present. With a TTY it launches the interactive TUI; without one it runs in headless mode and logs to stdout.

---

## Metrics

Optional Prometheus endpoint. Set `metrics_bind` in config to enable. See [METRICS.md](METRICS.md) for the full metric reference and suggested Grafana panels.
