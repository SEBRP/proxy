# Custom GMod Server — Research & Feasibility

## 1. The Constraint

Vanilla GMod clients must be able to connect. This means the server must speak the Source Engine network protocol exactly. A full rewrite is impractical (5+ person-years, moving target). The realistic approach is **binary modules for srcds** — the same technique as clcontent but server-side.

---

## 2. Achievable Improvements via Binary Modules

### 2.1 Faster Map Changes

**Bottleneck breakdown:**
1. Lua state teardown + rebuild: ~2-5s
2. BSP load + entity spawn: ~3-10s
3. Clients reconnecting: *most of the wait*

**Possible modules:**
- **Pre-load next map BSP** — read the next map file into a memory buffer while the current map is active, then hook file I/O during changelevel to serve from cache instead of disk. Source's map loader isn't thread-safe, so the pre-read must stay at the I/O level.
- **Persistent Lua state** — selectively preserve tables (player data, scores, inventories) across map changes by hooking `CLuaGamemode::ShutDown` and storing data before teardown.
- **Fast client reconnect** — clients must reconnect on changelevel (protocol requirement), but the server's accept path can be streamlined.

**Estimated effort:** 2-4 weeks

### 2.2 Better Lua Performance

GMod uses LuaJIT but doesn't optimize for its strengths. Server-side module opportunities:
- Profile NYI (Not Yet Implemented) traces and flag problematic patterns
- Batch entity Think calls, skip dormant entities
- Schedule garbage collection during low-activity moments

**Estimated effort:** 2-4 weeks

### 2.3 Entity Networking Optimization

This is the **biggest realistic win** for high-player servers.

Source sends full entity updates at tickrate to all players. For a 64-player server, most entities are irrelevant to most players. Hook `CBaseServer::WriteDeltaEntities` or `SV_ComputeClientPacks` to:
- Reduce update frequency for distant entities
- Skip entities outside PVS more aggressively
- Prioritize nearby player entities and active game objects

**Estimated effort:** 4-8 weeks, **major bandwidth and CPU savings**

### 2.4 Network Compression

Hook `CNetChan::SendDatagram`, add modern compression (zstd) on top of Source's existing LZSS. Requires a matching client-side module to decompress. 30-50% bandwidth reduction.

**Estimated effort:** 2-3 weeks

### 2.5 More Than 128 Players

Source Engine hard limits:
- `NET_MAX_CLIENTS` = 128 (baked into entity networking bitfields)
- 8192 max networked entities (each player uses ~3-5)
- PVS calculations use fixed-size bitfields

Breaking these requires 500+ hours of binary patching across dozens of engine systems. **Not recommended.**

The realistic alternative is a **proxy architecture** — see Section 3.

---

## 3. BungeeCord Architecture (Minecraft) and GMod Equivalent

### 3.1 How BungeeCord Works in Minecraft

BungeeCord (and its successors Waterfall, Velocity) is a **proxy server** that sits between Minecraft clients and multiple backend Minecraft servers. It makes a network of servers appear as a single seamless world.

```
                    ┌─────────────────┐
                    │   BungeeCord     │
  Player A ──────► │   Proxy Server   │ ──────► Backend Server 1 (Lobby)
  Player B ──────► │                  │ ──────► Backend Server 2 (Survival)
  Player C ──────► │   Port 25565     │ ──────► Backend Server 3 (PvP)
                    └─────────────────┘         Backend Server 4 (Creative)
```

**Key concepts:**

#### 3.1.1 Single Entry Point
Players connect to BungeeCord's IP:port. They don't know backend servers exist. BungeeCord holds the client connection and establishes a *separate* connection to the backend.

#### 3.1.2 Connection Forwarding
BungeeCord speaks the Minecraft protocol on both sides:
- **Client ↔ Bungee:** Standard Minecraft protocol. Client thinks it's talking to a normal server.
- **Bungee ↔ Backend:** Standard Minecraft protocol. Backend thinks it's talking to a normal client.

Bungee translates packets between the two, injecting/modifying as needed.

#### 3.1.3 Seamless Server Transfer
When a player types `/server pvp`, BungeeCord:
1. Keeps the client connection alive (player sees a loading screen, NOT a disconnect)
2. Disconnects from Backend 1
3. Connects to Backend 2
4. Forwards Backend 2's login sequence to the client
5. Player appears on the new server with no reconnect from their perspective

This is the **killer feature**: transfers without the client ever seeing a disconnect.

#### 3.1.4 Shared State via Plugin Messaging
BungeeCord provides a "plugin messaging channel" — a side channel between backends:
- Player data synced across servers (economy, permissions, inventory)
- Cross-server chat
- Party/friend lists
- Server status (player counts, TPS)

Backends communicate through BungeeCord or through a shared database (Redis/MySQL).

#### 3.1.5 Authentication Delegation
BungeeCord handles Mojang authentication once. Backend servers run in `online-mode=false` (no auth) and trust that BungeeCord already verified the player. This means:
- Faster transfers (no re-authentication)
- Single session per player across the network
- BungeeCord can enforce bans, rate limits, etc.

#### 3.1.6 Why It Works in Minecraft
Minecraft's protocol is:
- **Documented** (wiki.vg has full specifications)
- **Simple** (compared to Source Engine)
- **Stateless-ish** (server sends full world state on join, no delta compression)
- **Modifiable** (open-source server implementations like Paper, Spigot)

---

### 3.2 Why a Direct Port to GMod Is Hard

The Source Engine protocol is fundamentally different from Minecraft's:

| Property | Minecraft | Source Engine |
|----------|-----------|--------------|
| Protocol documentation | Fully documented (wiki.vg) | Partially reverse-engineered |
| World state transfer | Full chunks sent on join | Delta-compressed entity snapshots |
| Entity networking | Simple (position, metadata) | Complex (prediction, interpolation, PVS) |
| Authentication | Mojang API (HTTP) | Steam (encrypted challenge-response) |
| Compression | zlib on chunks | LZSS + custom encoding |
| Encryption | AES after login | None (Steam handles it) |
| Map format | Chunks (streamable) | BSP (monolithic, loaded at once) |
| Client prediction | Minimal | Heavy (movement, weapons) |

The **delta compression** is the biggest challenge. Source doesn't send "here's the whole world." It sends "here's what changed since your last acknowledged snapshot." A proxy would need to:
1. Parse every entity update packet
2. Maintain full entity state tables per client
3. Reconstruct valid delta baselines when switching backends
4. Handle client-side prediction gracefully during transfer

This is essentially reimplementing half the Source networking stack.

---

### 3.3 How a GMod "BungeeCord" Could Actually Work

There are two realistic architectures:

#### Architecture A: Transparent Proxy (True BungeeCord equivalent)

```
                    ┌─────────────────────┐
                    │   GModProxy (Rust)   │
  Player ────────► │                     │ ──────► srcds Instance 1
                    │   Speaks Source      │ ──────► srcds Instance 2
                    │   protocol on both   │ ──────► srcds Instance 3
                    │   sides              │
                    └─────────────────────┘
```

**How it works:**
- Proxy terminates the client's Source Engine connection
- Proxy maintains a separate connection to the backend srcds
- On transfer: proxy swaps the backend connection, synthesizes a valid signon sequence for the client

**Complexity:** **Extreme (6-12 months, 2+ experienced developers)**

Because:
- Must fully parse Source netmessages (partially documented in Valve's leaked SDK, but not complete)
- Must handle `CLC_Move`, `SVC_PacketEntities`, `SVC_CreateStringTable` etc.
- Must synthesize valid delta baselines during backend swap
- Must handle Steam authentication forwarding
- Must handle voice chat relay
- Latency-sensitive (proxy adds a hop)

**Benefit:** Vanilla clients work unmodified. True seamless transfer (no loading screen between servers with the same map).

#### Architecture B: Orchestrated Transfer (Pragmatic approach)

```
                    ┌──────────────────────┐
                    │   Coordinator (API)    │
                    │   Redis + HTTP         │
                    └──────────┬─────────────┘
                               │
  Player ────► srcds 1 ◄──────┘──────► srcds 2
               (direct connection,
                transfers via redirect)
```

**How it works:**
- No proxy. Players connect directly to srcds instances.
- A **coordinator service** (Redis + lightweight API) manages the network:
  - Routes players to correct server
  - Syncs shared state (player data, economy, chat)
  - Tells servers when to redirect players
- Transfers happen via standard `connect` redirect (what clcontent already handles)
- clcontent preserves content on the client side
- Server-side `gmsv_persist` module preserves player data across map changes

**Complexity:** **Medium (4-8 weeks)**

Because:
- No protocol parsing needed
- srcds is unmodified (just binary modules + Lua)
- Coordinator is a standard web service
- clcontent already handles the client-side transfer speed

**Downside:** Players see a brief loading screen on transfer (disconnect + reconnect). But with clcontent, this is ~10-90s instead of 5-30min.

---

### 3.4 Architecture B in Detail (Recommended)

#### Components

```
┌────────────────────────────────────────────────────────┐
│                    Docker Swarm / K8s                    │
│                                                         │
│  ┌─────────┐  ┌─────────┐  ┌─────────┐  ┌─────────┐  │
│  │ srcds-1 │  │ srcds-2 │  │ srcds-3 │  │ srcds-N │  │
│  │ gm_flat  │  │ gm_con  │  │ gm_flat │  │  ...    │  │
│  │ 32 slots │  │ 32 slots│  │ 32 slots│  │         │  │
│  └────┬─────┘  └────┬────┘  └────┬────┘  └────┬────┘  │
│       │              │            │             │       │
│       └──────────────┼────────────┼─────────────┘       │
│                      │            │                     │
│              ┌───────▼────────────▼──────┐              │
│              │      Redis Cluster         │              │
│              │  - Player sessions         │              │
│              │  - Cross-server chat       │              │
│              │  - Economy/inventory       │              │
│              │  - Server status           │              │
│              └───────────────────────────┘              │
│                          │                              │
│              ┌───────────▼───────────┐                  │
│              │   Coordinator API      │                  │
│              │   - Matchmaking        │                  │
│              │   - Load balancing     │                  │
│              │   - Transfer routing   │                  │
│              └───────────────────────┘                  │
└────────────────────────────────────────────────────────┘

Client side:
  clcontent module → preserves content on transfer
```

#### Transfer Flow

```
1. Player is on srcds-1 (gm_flatgrass, DarkRP)
2. Player wants to join srcds-2 (gm_construct, Build)
3. srcds-1 Lua calls coordinator API: "transfer player X to srcds-2"

4. Coordinator:
   a. Saves player data to Redis (position, inventory, money)
   b. Reserves a slot on srcds-2
   c. Tells srcds-1: "redirect player X to srcds-2:27015"

5. srcds-1 sends redirect → triggers permissions.AskToConnect on client

6. Client side (clcontent):
   a. Permission panel shows with checkbox
   b. User clicks Allow with preservation enabled
   c. BeginTransfer() activates → hooks block content teardown
   d. Client connects to srcds-2

7. srcds-2:
   a. Player joins
   b. Lua queries Redis for player data
   c. Restores inventory, money, position
   d. Player is playing — content was preserved, no re-download

8. Client: connection monitor detects "connected"
   → EndTransfer() → hooks resume normal operation
```

#### Server-Side Modules Needed

| Module | Purpose | Complexity |
|--------|---------|------------|
| `gmsv_coordinator` | Talk to Redis/API, manage transfers | 2-3 weeks |
| `gmsv_persist` | Save/restore player data on transfer | 1-2 weeks |
| `gmsv_crosschat` | Cross-server chat via Redis pub/sub | 1 week |
| `gmsv_status` | Report server status to coordinator | 1 week |

These can be Lua-only (no binary module needed) using `HTTP()` and a Redis Lua library. Binary module only needed if you want sub-millisecond Redis access via direct TCP.

#### Comparison to BungeeCord

| Feature | BungeeCord (MC) | Architecture B (GMod) |
|---------|----------------|----------------------|
| Seamless transfer (no loading) | ✅ | ❌ (brief load screen) |
| Content preservation | N/A (MC streams chunks) | ✅ (via clcontent) |
| Cross-server chat | ✅ | ✅ (via Redis pub/sub) |
| Shared economy/data | ✅ (plugin messaging) | ✅ (via Redis) |
| Single auth point | ✅ (Bungee handles auth) | ❌ (each srcds does Steam auth) |
| Vanilla client compatible | ✅ | ✅ |
| Protocol knowledge needed | Full MC protocol | None (direct connections) |
| Implementation effort | Already exists | 4-8 weeks |

**The trade-off:** We accept a brief loading screen on transfer in exchange for *not* having to reimplement the Source Engine network protocol. With clcontent, that loading screen is ~10-90s instead of 5-30min, which makes it tolerable.

---

## 4. Summary

| Approach | Effort | Players See |
|----------|--------|-------------|
| **Modded srcds (binary modules)** | 2-4 weeks per module | Slightly faster everything |
| **Architecture B (coordinator + clcontent)** | 4-8 weeks total | Fast server hops, shared state |
| **True proxy (Architecture A)** | 6-12 months | Seamless transfer, no loading |
| **Rewrite srcds** | 5+ person-years | Don't |

**Recommended path:** Architecture B. You already have clcontent for the client side. Build the coordinator + Redis layer + server Lua, and you have a functional server network with fast transfers and shared state — without touching the Source Engine protocol.
