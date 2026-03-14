# sv-proxy

A transparent UDP proxy for the Source Engine (Garry's Mod) that aims to enable seamless player transfers between backend SRCDS instances. The intended player experience is a map-change loading screen instead of a full disconnect and reconnect.

> **Status:** Proxy relay, session management, and the OOB handshake with new backends are implemented and working. Tested against a live Steam-authenticated GMod server — auth ticket replay worked on first try. A full end-to-end transfer (client loading into the new backend) has not been completed yet. Client-side behavior described below is based on Source Engine internals and may differ in practice.

---

## Table of Contents

- [Overview](#overview)
- [Why a Proxy?](#why-a-proxy)
- [Architecture](#architecture)
- [How Transfers Work](#how-transfers-work)
- [Transfer Speed and What Gets Reloaded](#transfer-speed-and-what-gets-reloaded)
- [Features](#features)
- [Remaining Risks](#remaining-risks)
- [Configuration](#configuration)
- [Deployment](#deployment)
- [Building](#building)

---

## Overview

sv-proxy sits between Garry's Mod clients and multiple SRCDS backend servers. Clients connect to the proxy's address and are transparently routed to a default backend. When a transfer is triggered, the proxy swaps the underlying backend connection while keeping the client's UDP session alive. The expectation is that the client treats this as a normal map change (loading screen, no disconnect), but this has not been verified end-to-end yet.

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
2. **Sequence number translation** (rewriting bytes 0--7 of channel packet headers) after a backend swap so the client's netchannel sees no sequence gap.
3. **One injected packet** (`net_SignonState(CONNECTED)`) that should trigger the client to show a loading screen and accept signon data from the new backend.

The new backend then sends its full signon sequence (ServerInfo, string tables, entity baseline) through the proxy as opaque bytes. The client should process it exactly as it would a normal `changelevel`.

- **Complexity:** Medium. No bit-level message parsing of game data. The only constructed packet is the 15-byte signon reset.
- **Transfer experience:** The proxy-side swap (abort old relay, inject reset, OOB handshake, spawn new relay) is fast. The client-side cost depends on the signon sequence the new backend sends (see [What Gets Reloaded](#what-gets-reloaded-on-changelevel)). Not yet verified end-to-end.
- **What it gives us:** If it works, the same seamless transfer experience as BungeeCord (loading screen but no disconnect) at a fraction of the implementation cost of a full protocol proxy.

---

## Architecture

```mermaid
graph TB
    subgraph "sv-proxy process"
        RW["Relay Workers<br/>(async UDP relay)"]
        OOB["OOB Handler<br/>Challenge / Connect / Query"]
        TE["Transfer Engine<br/>Signon reset + backend handshake"]
        SEQ["Sequence Translator<br/>8-byte header rewrite"]
        HC["Health Checker<br/>A2S_INFO probes"]
        TUI["TUI / Headless<br/>Live dashboard"]
        MET["Prometheus Metrics"]
    end

    Client["GMod Clients"] -- "UDP :27015" --> RW
    RW -- "UDP ephemeral" --> Backend["SRCDS Backends"]
    OOB -- "A2S queries" --> Backend
    HC -- "A2S_INFO" --> Backend
    TUI -. "Transfer command" .-> TE
```

### Core Components

| Component | Purpose |
|---|---|
| **Relay Workers** | `recv_from` / `send_to` loop per packet. Multiple workers share the listener socket via `tokio`. Backend→client relay is handled by `spawn_backend_relay` (`src/relay.rs`), shared between initial connections and post-transfer relays. |
| **Session Store** | Concurrent `DashMap` mapping client addresses to backend sockets, sequence state, and auth tickets. |
| **OOB Handler** | Detects connectionless packets (4-byte `0xFFFFFFFF` prefix). Routes queries statelessly, creates sessions on `A2S_GETCHALLENGE`. |
| **Transfer Engine** | Injects signon reset, performs OOB handshake with the new backend, recalculates sequence offsets, spawns a new relay task. |
| **Sequence Translator** | After a transfer, offsets bytes 0--3 (outgoing seq) and 4--7 (incoming ack) of every channel packet so the client's netchannel sees no gap. |
| **Rate Limiter** | Per-IP sliding window rate limiter on new connection handshakes (`src/rate_limiter.rs`). |
| **Health Checker** | Periodic A2S_INFO probes with state machine (Unknown → Online / Reconnecting → Offline). After N consecutive failures a backend is declared down and its clients are disconnected with a reason message. |
| **TUI** | Interactive terminal dashboard (ratatui) showing servers, players, and logs. Transfers can be triggered from the player list. Falls back to headless mode when no TTY is detected. |

---

## How Transfers Work

During a normal `changelevel`, the Source Engine re-uses the existing UDP connection. The client drops back to `SIGNONSTATE_CONNECTED`, shows a loading screen, and accepts fresh signon data --- without closing the socket, re-authenticating with Steam, or resetting sequence numbers.

sv-proxy attempts to exploit this by injecting a signon-reset packet and then forwarding the new backend's signon data through the same channel. Whether the client accepts this proxy-initiated reset identically to a server-initiated one has not been confirmed yet.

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
    P-xA: stop relaying
    P->>C: net_SignonState(CONNECTED) x3
    Note over C: Loading screen expected

    P->>B: OOB challenge request
    B->>P: challenge response
    P->>B: OOB connect + cached auth ticket
    B->>P: connection accepted

    Note over P: Sequence offset recalculated

    B->>P: svc_ServerInfo, StringTables, ...
    P->>C: forwarded with translated seq
    C->>P: signon acknowledgments
    P->>B: forwarded with translated ack

    B->>P: svc_PacketEntities (full baseline)
    P->>C: forwarded
    Note over C: Map loaded, entering game (expected)

    Note over C,B: Normal gameplay resumes (relay + seq translation)
```

### Key Details

- **Auth ticket reuse** -- The client's original Steam auth ticket (cached from the initial `C2S_CONNECT`) is replayed to the new backend during the OOB handshake. This has not been tested yet --- only the initial connection through the proxy (client to default backend) has been verified to work without auth issues. Whether Steam accepts the same ticket being replayed to a second backend is unknown. If Steam rejects it (e.g. duplicate ticket detection), the transfer handshake would fail.
- **Signon reset redundancy** -- The reset packet is sent 3 times with 50 ms spacing to tolerate UDP loss.
- **Sequence translation** -- Only the first 8 bytes of channel packets are modified (two `u32` additions/subtractions). The rest of the payload, including all bit-packed game messages, passes through unmodified.
- **Failure handling** -- If the OOB handshake with the new backend fails, the client is cleanly disconnected with an error message (the old relay is already aborted at that point, so rollback is not possible).

> **Note:** The proxy-side steps (signon reset injection, OOB handshake, sequence offset calculation, new relay spawning) are implemented. The client-side outcome (loading screen appearing, signon progressing through to `SIGNONSTATE_FULL`, player spawning on the new backend) has not been observed yet.

---

## Transfer Speed and What Gets Reloaded

The goal is to minimize the time a player spends on a loading screen. The proxy-side swap (abort old relay, inject signon reset, OOB handshake with the new backend, spawn new relay) is fast. The dominant cost should be client-side: the Source Engine needs to process the new backend's signon sequence.

### What Gets Reloaded on `changelevel`

The following describes what the Source Engine client does during a normal server-initiated `changelevel`, based on the [Source SDK 2013](https://github.com/ValveSoftware/source-sdk-2013) source code. The proxy-injected signon reset constructs the same `net_SignonState(CONNECTED)` packet the server would send, but whether the client processes it identically when it originates from a different sequence context has not been verified.

**`SIGNONSTATE_CONNECTED` (state 2)** -- The client receives the signon reset. `CL_ClearState()` is called (`engine/cl_main.cpp`), which:
- Destroys all client-side entities (entity list cleared)
- Clears all string tables (model precache, sound precache, etc.)
- Resets prediction state
- Does **not** close the UDP socket or reset `CNetChan` (`engine/net_chan.cpp` -- sequence numbers, reliability state, and flow control survive)
- Does **not** invalidate the Steam auth session

**`SIGNONSTATE_NEW` (state 3)** -- The server sends `svc_ServerInfo` (map name, max players, tick rate) and `svc_CreateStringTable` messages. The client reads the map name from `svc_ServerInfo` (`engine/baseclientstate.cpp` -- `CBaseClientState::SetSignonState()`). If the map name differs from the currently loaded map, `Host_NewGame()` is called which loads the BSP from the local file system. String tables are rebuilt from the new `svc_CreateStringTable` messages regardless of whether the map changed.

**`SIGNONSTATE_PRESPAWN` (state 4)** -- The server sends `svc_PacketEntities` with `delta_from = -1` (full baseline, not delta-compressed). The client creates all entities from scratch.

**`SIGNONSTATE_SPAWN` (state 5) / `SIGNONSTATE_FULL` (state 6)** -- The client finalizes entity state. In GMod specifically, the Lua VM is re-initialized and gamemode hooks (`GM:Initialize`, `GM:InitPostEntity`) fire.

The map BSP, addon files, and FastDL downloads are loaded from the local file system, not re-downloaded from the server. The network cost of a transfer is the signon data (string tables + entity baseline), which is the same data the server sends on any normal map change. When all backends share the same addon set, there should be nothing extra to download.

Actual transfer times have not been measured yet.

**SDK references:** `engine/baseclientstate.cpp` (`CBaseClientState::SetSignonState`), `engine/cl_main.cpp` (`CL_ClearState`), `engine/net_chan.cpp` (`CNetChan` state preservation), `common/protocol.h` (signon state constants).

---

## Features

- **Transparent relay** -- Zero payload inspection during normal gameplay. Adds one userspace hop of latency per direction (two extra syscalls per packet).
- **Seamless transfers** (not yet verified end-to-end) -- Intended to show players a loading screen instead of a disconnect. Triggered from the TUI or programmatically.
- **A2S query forwarding** -- Server browser queries (`A2S_INFO`, `A2S_PLAYER`, `A2S_RULES`) are forwarded to the default backend with port rewriting so the proxy's address appears in responses.
- **Rate limiting** -- Per-IP rate limit on new connection handshakes to mitigate connection floods.
- **Health checking** -- Periodic A2S probes per backend. Clients are disconnected with a reason message when their backend goes down.
- **Session reaping** -- Idle sessions are cleaned up after a configurable timeout (default: 60 s). Sessions mid-transfer are exempt.
- **Graceful shutdown** -- SIGTERM/SIGINT disconnects all clients with a reason message before exiting.
- **Panic isolation** -- Relay tasks are wrapped in `catch_unwind`; a panic in one session tears down only that session, not the process.
- **Hot config reload** -- Send SIGHUP to reload `config.toml` without restarting (adds/removes backends, changes limits).
- **Password injection** -- Optional per-backend `password` in config. The proxy replaces the client's password field inside `C2S_CONNECT` before forwarding — both on initial connections and transfers. Lets you password-protect backends from direct joins while keeping the proxy transparent for players.
- **Prometheus metrics** -- Optional `/metrics` endpoint exposing packets relayed, transfer durations, session counts, health check results, and more. See [METRICS.md](METRICS.md) for the full reference with interpretation guides and example PromQL queries.
- **File logging** -- Optional daily log files (`YYYY/MM/DD.log`) written on a dedicated thread.
- **TUI dashboard** -- Interactive terminal UI showing servers, connected players, and a scrollable log. Transfers can be initiated by selecting a player and choosing a target backend.

---

## Remaining Risks

Since a full transfer has not been completed yet, the most fundamental risk is that the client does not accept the proxy-injected signon reset at all, or that the signon sequence with the new backend fails to complete. The risks below assume transfers work in principle and describe edge cases that may occur on top of that.

| Risk | Probability | Severity | Details |
|---|---|---|---|
| **Transfer does not work** | Unknown | Critical | The client may not accept a proxy-injected signon reset the same way it accepts a server-initiated `changelevel`. The signon sequence with the new backend may stall or the client may disconnect. This is the primary blocker and must be tested before any other risk matters. |
| **Client prediction desync** | High | Low | After transfer, the client would briefly extrapolate from stale physics state until the first full snapshot arrives. Expected to manifest as temporary rubber-banding. Should be self-correcting (same behavior as a normal map change). |
| **Lua state conflict** | High | Medium | The client Lua VM is expected to not be reset across a signon reset --- old hooks, VGUI panels, and net receivers from the previous backend would persist. Backends must clean up client state explicitly in `InitPostEntity` or be designed idempotently. |
| **Reliable message loss during transfer** | Medium | High | Partially mitigated: signon reset is sent 3x. However, in-flight reliable messages from the old backend (string table updates, Lua net messages) are silently dropped. A drain period before aborting the old relay would help but adds transfer latency. |
| **Netchannel flow control mismatch** | Medium | Low | The new backend's netchannel starts with loss=0%, choke=0% while the client retains old flow-control state. Should self-correct as the running averages update. |
| **File transfer interrupted** | Low | Medium | If a client was mid-download via netchannel file transfer (not HTTP), the transfer breaks it. **Mitigation:** use `sv_downloadurl` (FastDL) on all backends. |
| **Voice chat state corruption** | Medium | Low | Backend B assigns new player indices; the client's voice playback buffers would reference old indices. Expected to cause brief corruption or silence for a few seconds. Should be self-correcting. |
| **Server configuration differences** | Low | Low | Differing `sv_cheats`, tick rate, or rate settings between backends cause subtle behavioral drift until the client's cached values converge. **Mitigation:** standardize server configurations. |
| **Added latency** | Certain | Low--Medium | Every packet takes an extra userspace hop (two additional syscalls per direction). On same-host/same-Docker-network deployments the overhead is small relative to a 66-tick frame. |
| **Client IP masking** | Certain | Medium | Backends see the proxy's IP for all players. Breaks IP bans, GeoIP, and per-IP rate limiting on the backend side. **Status:** planned to be addressed outside this project. |

---

## Configuration

Configuration is in `config.toml` (searched in the working directory by default).

```toml
[proxy]
bind = "0.0.0.0:27015"
max_players = 128
session_timeout = 60        # seconds
relay_workers = 2           # shared listener workers
health_check_interval = 10  # seconds between A2S probes
health_check_failures = 3   # consecutive failures before declaring backend dead
rate_limit_per_ip = 3       # new sessions/s per IP (0 = disabled)
# metrics_bind = "0.0.0.0:9100"
# log_dir = "logs"

[[server]]
name = "lobby"
address = "127.0.0.1:27016"
default = true
max_players = 32

[[server]]
name = "darkrp-1"
address = "127.0.0.1:27017"
default = false
max_players = 64
# password = "secret"     # proxy injects this into C2S_CONNECT
```

- Exactly one server must have `default = true` (new connections land here).
- Non-default backends should be hidden from the server browser (`sv_lan 1`) and firewalled so clients cannot bypass the proxy.
- When `password` is set on a server, the proxy replaces the client's password with this value in every `C2S_CONNECT`. Omit the field (or remove it) to pass the client's password through unchanged.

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

The proxy itself does not register with Steam --- modern Source servers (including Garry's Mod) register via the Steamworks SDK's proprietary Steam CM protocol (TLS + protobuf), which is baked into SRCDS and cannot be replicated without linking the SDK. Instead, we leverage SRCDS's `+hostport` launch option to make the default backend advertise the proxy's port.

**How `+hostport` works:** SRCDS separates its *listen port* (where it actually binds) from its *advertised port* (what it reports to Steam during registration). This feature exists for NAT/firewall setups where the external-facing port differs from the internal one. We use it the same way --- the backend listens on one port, but tells Steam players should connect on the proxy's port.

**Setup:** Launch the `default = true` backend with:

```
srcds -port 27016 +hostport 27015 +sv_setsteamaccount YOUR_GSLT
```

This makes Steam index the server at `public_ip:27015` (the proxy). Only the default backend needs this flag --- other backends are reached via internal transfers, never from the server browser. The proxy handles the rest:

1. **Connection:** Player finds `public_ip:27015` in the browser, connects, hits the proxy, gets routed to `:27016`
2. **Queries:** `A2S_INFO` arrives at `:27015`, proxy forwards to `:27016`, `rewrite_info_port` patches the response port back to `27015` before sending it to the client

### Docker

A multi-stage Dockerfile is included. In production, run with `--network host` to avoid Docker bridge NAT overhead on the per-player ephemeral sockets:

```bash
docker build -t sv-proxy .
docker run --network host -v ./config.toml:/app/config.toml sv-proxy
```

For a full Docker Compose stack (proxy + multiple GMod servers, addon management, Steam browser visibility), see [`deploy/`](deploy/).

### Backend Hiding

The Server Backends can be hidden if no direction connection is wanted via Firewall or no Port Forwarding, but it is no problem keeping them open to the public.

Perhaps later we can implement password handshake via the proxy so it registers with the password and clients can then join the otherwise password protected servers.

---

## Building

Requires Rust 1.85+ (2024 edition).

```bash
cargo build --release
./target/release/sv-proxy
```

The binary auto-detects whether a TTY is present. With a TTY it launches the interactive TUI; without one it runs in headless mode and logs to stdout.
