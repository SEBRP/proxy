# GMod BungeeCord — Source Engine Proxy Architecture

> Deep technical reference for building a transparent Source Engine proxy that enables seamless server transfers for vanilla GMod clients.

## Table of Contents

1. [Goal](#1-goal)
2. [Source Engine Network Protocol Overview](#2-source-engine-network-protocol-overview)
3. [Connection Lifecycle](#3-connection-lifecycle)
4. [Packet Structure](#4-packet-structure)
5. [The Hard Parts](#5-the-hard-parts)
6. [Proxy Architecture](#6-proxy-architecture)
7. [Backend Swap Procedure](#7-backend-swap-procedure)
8. [Steam Authentication Forwarding](#8-steam-authentication-forwarding)
9. [Entity State Management](#9-entity-state-management)
10. [Voice Chat](#10-voice-chat)
11. [Implementation Roadmap](#11-implementation-roadmap)
12. [Technology Choices](#12-technology-choices)
13. [Known Challenges & Mitigations](#13-known-challenges--mitigations)
14. [Deployment & Server List Visibility](#14-deployment--server-list-visibility)
15. [Reference Material](#15-reference-material)

---

## 1. Goal

Build a proxy that:
- Accepts connections from **vanilla** GMod clients
- Routes them to backend srcds instances
- Transfers players between backends **without the client disconnecting**
- The client sees a loading screen (map change), NOT a disconnect → reconnect

The player experience should feel like a map change, not a server change.

---

## 2. Source Engine Network Protocol Overview

### Transport Layer

Source uses **UDP** exclusively. No TCP. The engine implements its own reliability, ordering, and fragmentation on top of UDP.

```
Client (UDP) ──────── Internet ──────── Server (UDP)
              Port 27005 (client)    Port 27015 (server)
```

### Channel Types

Every Source connection has a single `CNetChan` (network channel) that multiplexes:

| Channel | Purpose | Reliable? |
|---------|---------|-----------|
| **Reliable** | Commands, string tables, signon data | Yes (ordered, retransmitted) |
| **Unreliable** | Entity snapshots, user commands | No (latest-wins) |
| **Subchannel 0-1** | File transfers (maps, custom content) | Yes (fragmented) |

### Message Types

All data flows as typed messages within the channel:

**Server → Client (SVC):**
| Message | ID | Purpose |
|---------|----|---------|
| `svc_Print` | 7 | Console print |
| `svc_ServerInfo` | 8 | Server info on connect |
| `svc_CreateStringTable` | 12 | Create a string table (models, sounds, etc.) |
| `svc_UpdateStringTable` | 13 | Update entries in a string table |
| `svc_SetView` | 18 | Set camera entity |
| `svc_PacketEntities` | 26 | Delta-compressed entity snapshot |
| `svc_GameEvent` | 25 | Game event (player_death, etc.) |
| `svc_UserMessage` | 23 | Gamemode-specific messages |
| `svc_VoiceData` | 15 | Voice chat audio |

**Client → Server (CLC):**
| Message | ID | Purpose |
|---------|----|---------|
| `clc_ClientInfo` | 8 | Client settings |
| `clc_Move` | 9 | User input (movement commands per tick) |
| `clc_VoiceData` | 10 | Voice audio from client |
| `clc_RespondCvarValue` | 13 | ConVar query response |

**Net messages (bidirectional):**
| Message | ID | Purpose |
|---------|----|---------|
| `net_NOP` | 0 | Padding |
| `net_Disconnect` | 1 | Connection terminated |
| `net_File` | 2 | File transfer |
| `net_Tick` | 3 | Tick synchronization |
| `net_StringCmd` | 4 | Console command string |
| `net_SetConVar` | 5 | ConVar replication |
| `net_SignonState` | 6 | Signon state transition |

### Bit-Packed Encoding

Source messages are **bit-packed**, not byte-aligned. A message consists of:
```
[message_type: 6 bits] [message_data: variable bits]
```

Multiple messages are packed into a single UDP payload:
```
UDP Packet:
┌─────────────────────────────────────────────┐
│ Sequence Header (32 bytes)                  │
├─────────────────────────────────────────────┤
│ [msg_type 6b][data ...][msg_type 6b][data..]│
│ [msg_type 6b][data ...]                     │
│ ... packed tightly, bit by bit              │
└─────────────────────────────────────────────┘
```

The proxy must parse these messages at the **bit level**.

---

## 3. Connection Lifecycle

### Signon States

A client connection goes through these states:

```
SIGNONSTATE_NONE (0)
  │
  ├── Client sends: connection request (OOB challenge)
  │
SIGNONSTATE_CHALLENGE (1)
  │
  ├── Server sends: challenge number + Steam auth request
  ├── Client sends: Steam auth ticket
  │
SIGNONSTATE_CONNECTED (2)
  │
  ├── Server sends: svc_ServerInfo
  ├── Server sends: svc_CreateStringTable (× many)
  ├── Server sends: svc_SetPause
  ├── Server sends: net_SignonState → SIGNONSTATE_NEW
  │
SIGNONSTATE_NEW (3)
  │
  ├── Client sends: net_SignonState acknowledgment
  ├── Server sends: Remaining string tables
  ├── Server sends: net_SignonState → SIGNONSTATE_PRESPAWN
  │
SIGNONSTATE_PRESPAWN (4)
  │
  ├── Client sends: net_SignonState acknowledgment
  ├── Server sends: svc_PacketEntities (full baseline snapshot)
  ├── Server sends: net_SignonState → SIGNONSTATE_SPAWN
  │
SIGNONSTATE_SPAWN (5)
  │
  ├── Client sends: net_SignonState acknowledgment
  ├── Client sends: clc_ClientInfo
  ├── Server sends: net_SignonState → SIGNONSTATE_FULL
  │
SIGNONSTATE_FULL (6)
  │
  ├── Normal gameplay: svc_PacketEntities (deltas), clc_Move, etc.
  └── Player is fully connected and playing
```

### What Happens During a Normal Map Change

When srcds does `changelevel`:

```
1. Server sends net_StringCmd "changelevel gm_construct"
2. Server sends net_SignonState → SIGNONSTATE_CONNECTED (back to 2)
3. Client shows loading screen
4. Server re-sends all signon data (ServerInfo, StringTables, etc.)
5. Client processes new map data
6. Full signon sequence repeats (states 2 → 6)
7. Client is on the new map
```

**Key insight:** The client never disconnects during a map change. It just goes back to `SIGNONSTATE_CONNECTED` and re-runs the signon sequence. **This is what the proxy must simulate during a backend swap.**

---

## 4. Packet Structure

### Connectionless (OOB) Packets

Used for initial connection, server queries (A2S), RCON. Format:

```
FF FF FF FF [type byte] [payload...]
```

The `FF FF FF FF` prefix distinguishes these from in-channel packets.

| Type | Direction | Purpose |
|------|-----------|---------|
| `A2S_INFO` ('T') | Client → Server | Server query |
| `S2A_INFO` ('I') | Server → Client | Server info response |
| `C2S_CONNECT` | Client → Server | Connection request |
| `S2C_CHALLENGE` | Server → Client | Challenge + auth request |
| `S2C_CONNECTION` | Server → Client | Connection accepted |
| `A2S_GETCHALLENGE` ('q') | Client → Server | Request challenge number |

### In-Channel Packet Header

Once connected, every packet has this header:

```
Byte 0-3:   Sequence number (outgoing)
Byte 4-7:   Sequence number acknowledged (incoming)
Byte 8:     Flags
              bit 0: IS_RELIABLE
              bit 1: IS_COMPRESSED (LZSS)
              bit 4: IS_CHOKED (multiple packets bundled)
Byte 9-10:  Checksum (CRC16) [if IS_RELIABLE]
Byte 11+:   Reliable state (subchannel bits) [if IS_RELIABLE]
...         Message payload (bit-packed svc_*/clc_* messages)
```

### Sequence Numbers

Every packet has:
- **Outgoing sequence**: Monotonically increasing per packet sent
- **Acknowledged sequence**: Highest incoming sequence we've processed

The channel uses these for:
- **Reliability**: Unacknowledged reliable messages are retransmitted
- **Flow control**: RTT estimation, choke detection
- **Ordering**: Reliable messages processed in order

**Proxy implication:** The proxy maintains **two independent sequence spaces** — one for client↔proxy and one for proxy↔backend. It must translate between them.

---

## 5. The Hard Parts

### 5.1 Delta Compression (Entity Snapshots)

This is the single hardest part of the proxy.

Source sends entity state as **deltas from a baseline**. The server tracks which snapshot each client has acknowledged, and sends only the differences.

```
Server tick 100: Entity 5 is at position (100, 200, 300), health 80
Server tick 101: Entity 5 moved to (101, 200, 300)
  → Server sends: "Entity 5: position.x changed from 100 to 101"
  → Server does NOT resend health, y, z — they haven't changed
```

The delta baseline is negotiated:
```
Server sends svc_PacketEntities with:
  - delta_from: tick number this is relative to (-1 for full update)
  - updated_entries: number of entities in this update
  - baseline: which baseline (0 or 1) is being updated
  - [bit-packed entity data]
```

**Why this matters for the proxy:**

When swapping backends, the new backend doesn't know what entity state the client has. The proxy has two options:

1. **Full update** — Tell the new backend the client has NO state (delta_from = -1). The backend sends a complete entity snapshot. This is what happens during map change.

2. **State reconstruction** — The proxy tracks full entity state from the old backend, synthesizes a valid baseline for the new backend. This would allow seamless transfer without a loading screen, but requires parsing every `svc_PacketEntities` message in real-time.

**Option 1 is vastly simpler** and matches the map-change behavior. The client shows a loading screen for a few seconds. This is the recommended approach.

### 5.2 String Tables

Source uses "string tables" to efficiently reference assets:

```
String Table "modelprecache":
  Index 0: "models/player/group01/male_01.mdl"
  Index 1: "models/player/group01/male_02.mdl"
  ...
```

Instead of sending the full model path in every entity update, the server sends the string table index (a few bits).

During signon, the server sends all string tables via `svc_CreateStringTable`. The proxy must:
- Cache these from each backend
- Re-send them when swapping backends (they will differ — different maps have different model lists)

### 5.3 Sequence Number Translation

```
Client → Proxy: seq 1, 2, 3, 4, 5 ...
Proxy → Backend A: seq 1, 2, 3, 4, 5 ...

[Backend swap at proxy seq 5]

Proxy → Backend B: seq 1, 2, 3 ...  (new sequence space)
Client → Proxy: seq 6, 7, 8 ...     (continues old sequence space)
```

The proxy must maintain bidirectional sequence number mapping. The client must never see a sequence gap (it would trigger a disconnect).

### 5.4 Tick Synchronization

Source synchronizes time via `net_Tick` messages:
```
net_Tick:
  tick: server's current tick number
  host_computationtime: how long the server took this tick
  host_framestarttime_std_deviation: timing jitter
```

The client uses this for interpolation and prediction. When swapping backends, tick numbers jump arbitrarily. The proxy must either:
- Translate tick numbers (hard — they appear in many messages)
- Accept a brief stutter as the client re-syncs (simpler)

Since the client already handles tick resets during map changes, the stutter approach works.

---

## 6. Proxy Architecture

```
┌──────────────────────────────────────────────────────────────┐
│                     GModProxy (Rust)                          │
│                                                               │
│  ┌─────────────────┐          ┌─────────────────────────┐    │
│  │  Client Manager │          │  Backend Manager         │    │
│  │                 │          │                          │    │
│  │  Per client:    │          │  Per backend:            │    │
│  │  - UDP socket   │          │  - UDP socket             │    │
│  │  - CNetChan     │◄────────►│  - CNetChan               │    │
│  │    (seq nums,   │  Message │    (seq nums,             │    │
│  │     reliability)│  Router  │     reliability)           │    │
│  │  - Signon state │          │  - Signon state           │    │
│  │  - Auth token   │          │  - Connected clients     │    │
│  └─────────────────┘          └─────────────────────────┘    │
│                                                               │
│  ┌─────────────────────────────────────────────────────────┐ │
│  │  Packet Parser                                          │ │
│  │  - Bit-level reading/writing                            │ │
│  │  - Message type identification                          │ │
│  │  - String table caching                                 │ │
│  │  - Sequence number translation                           │ │
│  └─────────────────────────────────────────────────────────┘ │
│                                                               │
│  ┌─────────────────┐          ┌─────────────────────────┐    │
│  │  Transfer Engine │          │  Control API             │    │
│  │  - Orchestrates  │          │  - HTTP/gRPC             │    │
│  │    backend swaps │          │  - "transfer player X    │    │
│  │  - Fakes signon  │          │    to backend Y"         │    │
│  │    sequence       │          │  - Health checks         │    │
│  └─────────────────┘          └─────────────────────────┘    │
└──────────────────────────────────────────────────────────────┘
         ▲                                    ▲
         │ UDP                                │ UDP
         ▼                                    ▼
    GMod Client                         srcds Instances
    (vanilla)                           (vanilla + Lua)
```

### Core Components

#### 6.1 Packet Parser (bit-level)

Must read and write Source Engine packets at the bit level. This is the foundation everything else builds on.

```rust
struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl BitReader {
    fn read_bits(&mut self, n: usize) -> u32;
    fn read_byte(&mut self) -> u8;
    fn read_string(&mut self) -> String;
    fn read_varint32(&mut self) -> i32;
    fn read_float(&mut self) -> f32;
    fn read_bit_coord(&mut self) -> f32;  // Source's coordinate encoding
}

struct BitWriter {
    data: Vec<u8>,
    bit_pos: usize,
}

// Message parser
enum ServerMessage {
    ServerInfo(ServerInfoMsg),
    CreateStringTable(CreateStringTableMsg),
    PacketEntities(PacketEntitiesMsg),
    SignonState(SignonStateMsg),
    // ... ~30 message types
}

fn parse_server_message(reader: &mut BitReader) -> ServerMessage {
    let msg_type = reader.read_bits(6);
    match msg_type {
        8 => parse_server_info(reader),
        12 => parse_create_string_table(reader),
        26 => parse_packet_entities(reader),
        // ...
    }
}
```

#### 6.2 CNetChan Reimplementation

The proxy needs its own `CNetChan` equivalent for both sides:

```rust
struct ProxyNetChan {
    // Sequence tracking
    outgoing_sequence: u32,
    incoming_sequence: u32,
    incoming_acknowledged: u32,
    
    // Reliability
    reliable_buffer: VecDeque<ReliableMessage>,
    unacked_reliable: Vec<(u32, ReliableMessage)>,  // (seq, msg)
    
    // Subchannels (for file transfer)
    subchannels: [SubChannel; 2],
    
    // Flow control
    rtt: f64,
    choke_count: u32,
    
    // State
    signon_state: SignonState,
}

impl ProxyNetChan {
    fn process_incoming(&mut self, packet: &[u8]) -> Vec<NetMessage>;
    fn send_messages(&mut self, messages: &[NetMessage]) -> Vec<u8>;
    fn send_reliable(&mut self, msg: NetMessage);
    fn tick(&mut self);  // retransmit unacked, update flow control
}
```

#### 6.3 Message Router

Decides what to do with each message:

```
Client → Proxy:
  clc_Move        → Forward to current backend
  clc_VoiceData   → Forward to current backend (or handle via your voice module)
  net_StringCmd    → Inspect (might be "connect" or command), forward
  clc_ClientInfo   → Cache locally + forward

Backend → Proxy → Client:
  svc_PacketEntities  → Forward (opaque during normal play)
  svc_ServerInfo       → Cache + forward
  svc_CreateStringTable → Cache + forward
  svc_VoiceData        → Forward (or route via your voice module)
  net_SignonState       → Track state + forward
  net_Disconnect        → Intercept! Don't forward during transfer
```

The key rule: **during normal play, most messages pass through opaquely.** The proxy only needs to deeply parse messages during connection setup and backend swaps.

---

## 7. Backend Swap Procedure

This is the core of the proxy — making a backend swap look like a map change to the client.

### Step by Step

```
1. TRIGGER
   Coordinator tells proxy: "Transfer player X from backend A to backend B"

2. PREPARE
   Proxy stops forwarding entity updates from backend A to client
   Proxy sends client: net_StringCmd "changing level..."
   Proxy sends client: net_SignonState → SIGNONSTATE_CONNECTED (2)
   Client shows loading screen (thinks it's a map change)

3. DISCONNECT BACKEND A
   Proxy sends backend A: net_Disconnect "player transferred"
   Proxy cleans up backend A connection state

4. CONNECT BACKEND B
   Proxy initiates OOB connection to backend B
   Proxy sends: challenge request
   Backend B responds: challenge + auth request
   Proxy sends: auth ticket (forwarded or re-signed, see Section 8)
   Backend B responds: S2C_CONNECTION (accepted)

5. SIGNON RELAY
   Backend B starts signon sequence:
     svc_ServerInfo          → Forward to client (new map name, etc.)
     svc_CreateStringTable   → Forward to client (new string tables)
     net_SignonState → NEW   → Forward to client

   Client responds to each signon stage
   Proxy translates sequence numbers and forwards responses to backend B

6. BASELINE
   Backend B sends: svc_PacketEntities (full baseline, delta_from = -1)
   Proxy forwards to client
   Client loads entities

7. SPAWN
   Backend B sends: net_SignonState → SPAWN → FULL
   Proxy forwards to client
   Client enters game

8. PLAY
   Normal packet forwarding resumes
   Player is on backend B with no disconnect from their perspective
```

### What the Client Experiences

```
Playing on Server A
  ↓
Loading screen appears (just like a map change)
  ↓
New map loads (~5-15 seconds depending on map size)
  ↓
Playing on Server B

No "Disconnect" message
No Steam reconnection
No "Connecting to server..." in the corner
No content re-download (if using clcontent)
```

### Timing Budget

```
Step 2 (prepare):        ~100ms (send signon state change)
Step 3 (disconnect A):   ~50ms
Step 4 (connect B):      ~200-500ms (OOB handshake, Steam auth)
Step 5 (signon relay):   ~500ms-2s (string tables, depends on addon count)
Step 6 (baseline):       ~200ms-1s (full entity snapshot)
Step 7 (spawn):          ~100ms

Total: ~1-4 seconds for the proxy swap
+ Client map load time: ~3-20 seconds (BSP loading + entity creation)
= Player sees: ~5-25 seconds of loading screen

vs Architecture B: ~10-90 seconds (full disconnect + reconnect + content)
vs No optimization: ~5-30 minutes
```

---

## 8. Steam Authentication Forwarding

### The Problem

When a client connects to a Source server, it sends a Steam authentication ticket. The server validates this ticket with Steam's servers. If the proxy connects to backend B on behalf of a player, it needs a valid auth ticket for that player.

### Approach 1: Ticket Forwarding (Recommended)

```
1. Client connects to proxy
2. Client sends Steam auth ticket to proxy
3. Proxy caches the ticket
4. Proxy connects to backend A, sends the SAME ticket
5. On transfer: proxy connects to backend B, sends the SAME ticket again
```

**Problem:** Steam invalidates a ticket after it's been validated once. Using it twice triggers a "duplicate ticket" rejection.

**Solution:** Run backend servers with `-insecure` and handle authentication at the proxy level. The proxy validates the ticket once with Steam, then backends trust the proxy's forwarded connection. This is exactly how BungeeCord works in Minecraft (`online-mode=false` on backends).

```
Client ──[Steam Auth]──► Proxy ──[trusted, no auth]──► Backend
                          │
                          ├── Validates with Steam API
                          ├── Stores SteamID + session
                          └── Backends trust proxy implicitly
```

**Security:** Backends must ONLY accept connections from the proxy's IP. Firewall everything else. This prevents players from bypassing the proxy (and auth) by connecting directly to a backend.

### Approach 2: Auth Ticket Re-generation

Use the Steamworks API (`ISteamUser::GetAuthSessionTicket`) to generate new tickets per backend. This requires the proxy to act as a Steam "game server" and the player to authorize it. More complex, but doesn't require `-insecure` backends.

### Approach 3: Token-Based Backend Auth

Proxy generates a short-lived token (JWT/HMAC) containing the player's SteamID. Backend servers have a binary module that intercepts the auth check and validates the proxy token instead of a Steam ticket. This is the cleanest solution but requires a custom server-side binary module.

```rust
// Proxy generates on transfer:
let token = hmac_sha256(shared_secret, format!("{}/{}/{}", steam_id, backend_id, timestamp));

// Backend binary module intercepts auth check:
// Instead of validating Steam ticket, verify HMAC token
```

---

## 9. Entity State Management

### During Normal Play (Transparent Forwarding)

During normal gameplay, entity packets flow opaquely:
```
Backend → svc_PacketEntities → Proxy → Forward unchanged → Client
Client → clc_Move → Proxy → Forward unchanged → Backend
```

The proxy doesn't need to parse entity data during normal play. This keeps latency minimal.

### During Backend Swap

The new backend sends a **full baseline** (delta_from = -1) during signon. This is the same as a map change — the client resets its entity state. No state reconstruction needed from the proxy.

### What We Don't Get (vs True BungeeCord)

In Minecraft's BungeeCord, players can seamlessly walk between servers — no loading screen. This requires:
- Proxy stitching entity state from multiple backends
- Real-time delta translation
- Position mapping across backends

This is not feasible with Source Engine due to client-side prediction and delta compression complexity. **We accept the loading screen.**

---

## 10. Voice Chat

Since you already have a separate voice module, the proxy has two options:

### Option A: Pass-Through
Forward `svc_VoiceData` and `clc_VoiceData` messages between client and backend unchanged. Voice works per-backend only.

### Option B: Proxy-Managed Voice (Integrate with Your Module)
Strip voice messages from the Source protocol entirely. Route all voice through your existing voice module. This gives you:
- Cross-server voice (players on different backends can talk)
- Better codec (Opus vs Source's CELT/Speex)
- Proximity/channel control independent of which backend players are on

```
Client → clc_VoiceData → Proxy → Drop (don't forward to backend)
                           │
                           └── Decode → Your voice module → Other clients
```

---

## 11. Implementation Roadmap

### Phase 1: Packet Infrastructure (2-3 weeks)
- [ ] UDP socket management with async I/O (tokio)
- [ ] Bit-level reader/writer
- [ ] OOB packet parser (challenge, connect, server query)
- [ ] In-channel packet header parsing (sequence, flags, checksum)
- [ ] Message type identification (don't need to parse all message bodies yet)

**Milestone:** Proxy can accept a client connection, forward it to a backend, and the player can join and play through the proxy.

### Phase 2: Reliable Channel (2-3 weeks)
- [ ] Full CNetChan reimplementation (sequence tracking, acknowledgments)
- [ ] Reliable message buffering and retransmission
- [ ] Subchannel support (file transfers)
- [ ] Sequence number translation layer

**Milestone:** Proxy handles packet loss, reliable messages arrive in order, file downloads work through proxy.

### Phase 3: Signon State Machine (2-3 weeks)
- [ ] Parse svc_ServerInfo, svc_CreateStringTable, net_SignonState
- [ ] Track client signon state
- [ ] Cache string tables per backend
- [ ] Handle signon state transitions during normal map changes

**Milestone:** Proxy correctly tracks when a client is fully connected vs loading.

### Phase 4: Backend Swap (3-4 weeks)
- [ ] Implement swap procedure (Section 7)
- [ ] Signon state reset (force client back to SIGNONSTATE_CONNECTED)
- [ ] Connect to new backend while holding client connection
- [ ] Re-send signon data from new backend
- [ ] Sequence number reset/translation across the swap
- [ ] Steam auth handling (pick approach from Section 8)

**Milestone:** Player can be transferred between backends. Loading screen appears, new server loads, player is playing.

### Phase 5: Production Hardening (2-3 weeks)
- [ ] Control API (HTTP/gRPC) for triggering transfers
- [ ] Health checks for backends
- [ ] Graceful handling of backend crashes (redirect player elsewhere)
- [ ] Metrics (player count, transfer latency, packet loss)
- [ ] Load testing

**Milestone:** Stable proxy ready for production testing.

### Total: 11-16 weeks (one developer)

---

## 12. Technology Choices

### Language: Rust

- Zero-cost abstractions for bit manipulation
- `tokio` for async UDP I/O (thousands of concurrent clients)
- No GC pauses (critical for real-time packet forwarding)
- `bitvec` or custom bit reader for Source's bit packing

### Key Crates

```toml
[dependencies]
tokio = { version = "1", features = ["full"] }       # Async runtime
bytes = "1"                                           # Buffer management
dashmap = "5"                                         # Concurrent client map
crc = "3"                                             # CRC16 for packet checksums
lzss = "0.9"                                          # Source's compression
thiserror = "1"                                       # Error types
tracing = "0.1"                                       # Logging
axum = "0.7"                                          # Control API
serde = { version = "1", features = ["derive"] }      # Config/API serialization
redis = { version = "0.24", features = ["tokio-comp"] } # Backend coordination
```

### Architecture Pattern

```rust
// Per-client state
struct ClientSession {
    client_addr: SocketAddr,
    client_chan: ProxyNetChan,      // Client ↔ Proxy channel
    backend_chan: ProxyNetChan,     // Proxy ↔ Backend channel
    backend_addr: SocketAddr,
    signon_state: SignonState,
    steam_id: u64,
    cached_string_tables: Vec<StringTable>,
    transferring: bool,
}

// Main loop (per UDP packet received)
async fn handle_packet(proxy: &Proxy, src: SocketAddr, data: &[u8]) {
    if is_oob_packet(data) {
        handle_oob(proxy, src, data).await;
        return;
    }
    
    if let Some(session) = proxy.find_client_session(src) {
        // Client → Proxy → Backend
        let messages = session.client_chan.process_incoming(data);
        let forwarded = session.backend_chan.send_messages(&messages);
        proxy.send_to_backend(session.backend_addr, &forwarded).await;
    } else if let Some(session) = proxy.find_backend_session(src) {
        // Backend → Proxy → Client
        let messages = session.backend_chan.process_incoming(data);
        
        if session.transferring {
            handle_transfer_messages(session, messages).await;
        } else {
            let forwarded = session.client_chan.send_messages(&messages);
            proxy.send_to_client(session.client_addr, &forwarded).await;
        }
    }
}
```

---

## 13. Known Challenges & Mitigations

### Challenge 1: Latency
**Problem:** Every packet goes Client → Proxy → Backend instead of Client → Backend. Adds ~1-5ms per hop.
**Mitigation:** Run proxy on the same machine or in the same datacenter as backends. Use `SO_REUSEPORT` and CPU pinning to minimize kernel overhead.

### Challenge 2: Protocol Changes
**Problem:** GMod updates can change message IDs or packet format.
**Mitigation:** Design the parser to fail gracefully — if an unknown message type is encountered, forward the raw bytes unchanged. Only messages the proxy needs to understand (signon, disconnect) require version tracking.

### Challenge 3: Packet Throughput
**Problem:** A 64-player proxy forwards ~128,000 packets/second (64 players × ~33 ticks × ~30 entities per tick, bidirectional).
**Mitigation:** Rust + tokio handles this easily. The `recvmmsg`/`sendmmsg` syscalls batch UDP I/O. Real bottleneck is bandwidth, not CPU.

### Challenge 4: Client-Side Prediction Desync
**Problem:** During backend swap, the client's prediction state (movement, weapon state) is stale because no entity updates arrived for a few hundred milliseconds.
**Mitigation:** The signon state reset (`SIGNONSTATE_CONNECTED`) causes the client to discard all prediction state. When the new baseline arrives, prediction restarts cleanly. Same as map change behavior.

### Challenge 5: Custom Content / FastDL
**Problem:** Different backends might have different custom content (maps, models). The client needs to download files during signon.
**Mitigation:** Since all your servers use the same Docker image, custom content is identical. The proxy can cache the file list. If servers ever diverge, the proxy could pre-push files to the client during the swap.

### Challenge 6: Lua State Awareness
**Problem:** Backend B's Lua doesn't know about the transfer — it sees a fresh client connecting. Player data (inventory, position, etc.) is lost.
**Mitigation:** Your existing Redis-based persistence layer handles this. Backend Lua queries Redis on player connect, restores state.

---

## 14. Deployment & Server List Visibility

### The Problem

The proxy is a Rust binary, not SRCDS. Steam's server browser discovers servers through a registration flow that depends on the Steamworks SDK:

1. **SRCDS calls `SteamGameServer_Init()`** with a Game Server Login Token (GSLT)
2. **Steam indexes the server** by the source IP + self-reported game port
3. **Players' browsers send A2S_INFO** to that IP:port to get live server details
4. **Players connect** to that IP:port

Since sv-proxy has no Steamworks SDK integration, it cannot register with Steam. Without registration, the proxy is invisible in the server browser — even though it correctly responds to A2S_INFO queries (with port rewriting so responses show the proxy's port, not the backend's).

Meanwhile, backend servers **will** register independently if not blocked, advertising their internal ports (e.g., `:27016`) that players can't reach through the proxy.

### What sv-proxy Already Does

- **Stateless query forwarding** — A2S_INFO, A2S_PLAYER, A2S_RULES queries hitting the proxy port are forwarded to the default backend and relayed back to the querier. No session is created. (`src/proxy.rs` → `handle_stateless_query()`)
- **Port rewriting** — The port field embedded in S2C_INFO (A2S_INFO response) is rewritten from the backend's port to the proxy's port, so query tools and browsers see the correct connect address. (`src/protocol.rs` → `rewrite_info_port()`)

This means **if Steam already knows about the proxy's IP:port**, queries and connections work correctly. The gap is *getting indexed* in the first place.

### Solution Approaches

#### A. Backend Advertises Proxy Port (Recommended)

Source Engine's `hostport` cvar controls the port reported to Steam's master server, independent of the actual bind port. Configure the default backend:

```
# Backend srcds launch args
-port 27016                    # Actually binds here
+hostport 27015                # Reports this to Steam
-sv_setsteamaccount YOUR_GSLT  # Registers with Steam
```

Steam indexes the server as `public_ip:27015`. Clients connect there → proxy handles it. The backend does the Steamworks registration on behalf of the proxy.

**Requirements:**
- Verify that GMod/SRCDS actually honors `hostport` being different from the bind port
- Only the default backend should have a GSLT and register

**Non-default backends** must be hidden (see Backend Hiding below).

#### B. NAT-Based (Same-Host Deployments)

Use iptables/nftables so the default backend's Steam heartbeats exit through the proxy's port:

```bash
# Backend binds :27016 internally. Rewrite its outbound UDP to appear as :27015
# only for Steam master server traffic.
iptables -t nat -A POSTROUTING -p udp --sport 27016 \
  -d 208.64.200.0/24 -j SNAT --to-source :27015

# DNAT inbound traffic on :27015 to the proxy (which is also on :27015)
# This is only needed if the proxy and backend are on different hosts.
```

Clients and query tools see `public_ip:27015`. The proxy handles all game traffic on that port.

#### C. Direct Connect Only (Simplest)

Skip the server browser. Players connect via:
- `connect your.server.ip:27015` in console
- Steam `connect` links (`steam://connect/your.server.ip:27015`)
- Website / Discord buttons with the connect link

This is common for established GMod communities. A2S query forwarding still works for server list websites (e.g., gametracker, battlemetrics) that directly query a known IP.

#### D. Steamworks SDK FFI (High Effort)

Link the proxy against the Steamworks C API (`steam_api.h` / `steam_gameserver.h`). Call `SteamGameServer_Init()` and use `ISteamGameServer` to register directly. Full control, but adds:
- C FFI dependency on the Steamworks SDK redistribute
- A GSLT requirement for the proxy itself
- Significant implementation work (~2–4 weeks)
- Maintenance burden tracking Steamworks API changes

Only worth considering if approaches A/B prove unworkable.

### Backend Hiding

**All non-default backends must be hidden** from the server browser so players don't connect to them directly (bypassing the proxy). Two complementary approaches:

1. **`sv_lan 1`** — Suppresses Steam master server registration. The backend won't appear in the server browser. Players can still connect directly if they know the IP:port, but they won't discover it.

2. **Firewall rules** — Block external access to backend ports entirely:
   ```bash
   # Allow only localhost (proxy) to reach backends
   iptables -A INPUT -p udp --dport 27016:27032 -s 127.0.0.1 -j ACCEPT
   iptables -A INPUT -p udp --dport 27016:27032 -j DROP
   ```

Use both for defense in depth. If backends are on separate hosts, replace `127.0.0.1` with the proxy's IP.

### Example Deployment Layout

```
Internet
    │
    ▼
┌──────────────────────────────────┐
│  Public IP:27015 (proxy port)    │
│  ┌────────────┐                  │
│  │  sv-proxy   │ ── relay ──┬──▶ 127.0.0.1:27016  (lobby, default=true, GSLT)
│  │  :27015     │            ├──▶ 127.0.0.1:27017  (darkrp, sv_lan 1)
│  └────────────┘            └──▶ 127.0.0.1:27018  (build, sv_lan 1)
│                                  │
│  Firewall: DROP external :27016-27032
└──────────────────────────────────┘
```

- Only the lobby backend has a GSLT and registers with Steam (reporting `hostport 27015`)
- Steam indexes `public_ip:27015` → client queries hit the proxy → proxy forwards to lobby
- Players connect to `public_ip:27015` → proxy creates session → routes to lobby
- Transfers move players to `:27017` / `:27018` seamlessly

---

## 15. Reference Material

### Source Engine Networking (Official + Reverse-Engineered)

- **Valve Developer Wiki — Source Multiplayer Networking:** https://developer.valvesoftware.com/wiki/Source_Multiplayer_Networking
- **Valve Developer Wiki — Networking Entities:** https://developer.valvesoftware.com/wiki/Networking_Entities
- **Source SDK 2013:** https://github.com/ValveSoftware/source-sdk-2013 — Contains `CNetChan`, `CBaseClient`, `CBaseServer` source code. The proxy's reimplementation is based on this.
- **Source Engine network protocol RE:** Various community efforts documenting protocol quirks not in official docs.

### Key Source Files (from SDK 2013)

| File | What's In It |
|------|-------------|
| `engine/net_chan.cpp` | CNetChan — reliability, sequencing, flow control |
| `engine/net_ws.cpp` | UDP socket layer |
| `engine/net_ws_headers.h` | Packet header structures |
| `engine/baseclient.cpp` | CBaseClient — client connection state machine |
| `engine/baseserver.cpp` | CBaseServer — server accept/reject logic |
| `engine/sv_main.cpp` | SV_ProcessClientMessage — message dispatch |
| `engine/cl_main.cpp` | CL_ProcessServerMessage — client-side dispatch |
| `common/netmessages.h` | All message type definitions and IDs |
| `common/protocol.h` | Protocol constants (signon states, etc.) |
| `engine/dt_send_eng.cpp` | Entity delta compression (SendTable encoding) |

### BungeeCord / Velocity References

- **BungeeCord source:** https://github.com/SpigotMC/BungeeCord
- **Velocity source:** https://github.com/PaperMC/Velocity (modern, cleaner codebase)
- **Velocity's connection handling:** `com.velocitypowered.proxy.connection` package shows how a modern proxy manages the client↔backend lifecycle

### Similar Projects

- **csgo-demoparser** — Parses Source Engine demo files (same packet format as network). Useful reference for bit-level parsing.
- **percy** / **clarity** — Dota 2 replay parsers. Same Source Engine entity encoding.

---

## Appendix: Quick Feasibility Comparison

|  | clcontent (current) | Architecture B (current) | Proxy (this doc) |
|--|---|---|---|
| Join time | ~10-90s | ~10-90s + with clcontent | ~5-25s |
| Player experience | Loading screen + reconnect | Loading screen + reconnect | Loading screen only (no reconnect) |
| Content preserved | If same addons | If same addons | If same addons + no re-auth delay |
| Cross-server state | Via Redis | Via Redis | Via Redis |
| Implementation | Done (needs sigs) | Done | 11-16 weeks |
| Maintenance burden | Low (2 hooks) | Low (Lua + Redis) | High (protocol tracking) |
| Risk | Low | Low | Medium (protocol changes) |
