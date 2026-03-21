1. FastDL / HTTP Content Distribution (Highest Impact)
Problem: When a player connects, the Source engine downloads missing content (maps, models, materials, fonts, sounds) via the game server's UDP connection — extremely slow.

Solution: Set up an HTTP download server (FastDL) or use the Steam Workshop system properly:

FastDL with a reverse proxy (nginx): Add an nginx container to your docker-compose that serves /garrysmod/ content over HTTP. Set sv_downloadurl "http://your-cdn-or-host/garrysmod/" in server.cfg. Players download at full HTTP speed instead of throttled UDP.
CDN in front of FastDL: Put CloudFlare or similar in front of the nginx. Since all servers share the same addons, one CDN cache serves everyone.
bzip2 compress all FastDL files (.bz2): Source engine auto-decompresses. Cuts transfer size 50-70% for maps/models.
2. Workshop Collection Instead of Server-Side Addons (High Impact)
Problem: Server-side addons that include client content must be downloaded on connect.

Solution: Use resource.AddWorkshop("ID") in Lua and a workshop collection:

Players pre-download workshop content via Steam's CDN (faster, cached, compressed)
Set sv_workshop_start or use a host_workshop_collection in server.cfg
Since every server has the same addons, players who joined any server already have the workshop content cached for all others — transfers become near-instant for addon content
3. Minimize resource.AddFile Calls (High Impact)
Audit your Lua code for resource.AddFile() / resource.AddSingleFile() calls
Every file added this way must be downloaded by the client if not using FastDL/Workshop
Move as much as possible to Workshop GMA files instead
For fonts: bundle them into a workshop addon rather than loose files
4. Map Optimization (Medium Impact — per-server)
Since maps differ per server, this is the one thing that changes on transfer:

bzip2 compress maps for FastDL: bzip2 -k gm_darkrp_city.bsp → huge size reduction
Use sv_downloadurl so maps come via HTTP, not game protocol
Pre-load common textures: If your maps share texture packs, put those in a shared workshop addon so they're already cached
Consider map size: Optimize BSP files (VBSP optimization, remove unused embedded content)
5. Proxy-Level Optimizations (Medium Impact)
Your proxy already does a great job, but for transfer speed specifically:

Pre-warm transfer intent: If you know a player is about to transfer (e.g., they clicked a server selector UI), you could signal the proxy early to prepare the routing
Reduce transfer_intent_ttl: Currently 15s — if reconnects are reliable, 10s is fine and cleans up faster
The retry approach is already optimal — fresh Steam ticket avoids the auth delay that plagued ticket-reuse approaches
6. Server-Side Loading Optimizations (Medium Impact)
sv_maxrate 0 (unlimited) — don't throttle client downloads
net_maxfilesize 64 — allow larger file transfers (default is 16MB)
Reduce signon data: Minimize entities that exist at map start (each entity adds to the signon buffer the client must receive)
Lua autorefresh off in production: sv_hibernate_think 1 but disable lua_openscript overhead
7. Client-Side Caching Awareness (Lower Impact but Free)
Source engine already caches:

Workshop downloads (persistent across sessions)
Map files (in /maps/ directory)
Model/material downloads (in /download/ directory)
Key insight for your setup: Since all servers share the same addons, a player who has connected to any server already has all addon content cached. The only new download on transfer is the map (if different). This means:

Transfers between servers should already be fast IF you use Workshop for addons and FastDL for maps.

8. Recommended Docker-Compose Addition
Add an nginx FastDL container that mounts the shared game content:


fastdl:
  image: nginx:alpine
  volumes:
    - ./gmod-server/fastdl:/usr/share/nginx/html/garrysmod:ro
  ports:
    - "8080:80"
  networks:
    - gmod-net
Then in each server's server.cfg:


sv_downloadurl "http://your-domain:8080/garrysmod/"
sv_allowdownload 1
sv_allowupload 0
Priority Summary
Priority	Action	Impact on Load Time
1	Workshop collection for all shared addons	Eliminates addon download on connect/transfer
2	FastDL (nginx + bzip2) for maps & remaining files	10-50x faster downloads vs UDP
3	CDN in front of FastDL	Near-instant for repeat visitors
4	Minimize resource.AddFile calls	Less to download overall
5	Optimize map BSP sizes	Faster per-server map loads
6	Server-side net settings (sv_maxrate 0)	Removes artificial throttles
The biggest win is Workshop + FastDL together: Workshop handles the shared addon bulk (cached by Steam across all your servers), and FastDL handles maps with bzip2 compression. After first join, transfers should mostly just need the new map file.

---

# Network-Level Proxy Optimizations (Packet Injection & Short-Circuiting)

Everything below operates at the Source Engine UDP protocol level — the proxy
intercepts, caches, or synthesizes packets to eliminate round trips and overlap
phases that the vanilla client–server flow runs sequentially.

## Current Connection Flow (Baseline)

When a player connects (fresh join or transfer reconnect), the full packet-level
sequence looks like this:

```
Phase 1 — OOB Handshake (2 RTTs through proxy)
═══════════════════════════════════════════════

  RTT 1:
    Client ──A2S_GETCHALLENGE──► Proxy ──────────► Backend
    Client ◄──S2C_CHALLENGE───── Proxy ◄────────── Backend

  RTT 2:
    Client ──C2S_CONNECT───────► Proxy ──(pw inject)──► Backend
    Client ◄──S2C_CONNECTION──── Proxy ◄────────────── Backend


Phase 2 — Signon State Machine (4–5 RTTs, channel packets)
══════════════════════════════════════════════════════════

  The Source Engine signon progresses through 5 states.  Each transition
  requires the server to send data, the client to acknowledge, and the
  server to wait for the ack before proceeding.

  State 0 → CONNECTED (2):
    Server → Client: svc_ServerInfo + svc_ClassInfo + net_SetConVar
                     + net_SignonState(CONNECTED)
    Client → Server: net_SignonState(CONNECTED)          ← server waits

  State 2 → NEW (3):
    Server → Client: svc_CreateStringTable (×N: models, sounds, decals,
                     materials, effects, …) + net_SignonState(NEW)
    Client → Server: net_SignonState(NEW)                ← server waits

  State 3 → PRESPAWN (4):
    Client loads the map from disk, precaches models/sounds from
    the string tables received above.
    Client → Server: net_SignonState(PRESPAWN)            ← server waits

  State 4 → SPAWN (5):
    Server → Client: svc_PacketEntities (entity baselines, full world
                     state) + net_SignonState(SPAWN)
    Client → Server: net_SignonState(SPAWN)

  State 5 → FULL (6):
    Client → Server: net_SignonState(FULL)
    Player is now fully in-game.

  Src: engine/baseclient.cpp CBaseClient::ProcessSignonState
       engine/cl_main.cpp    CClientState::SetSignonState
```

For a transfer via `retry`, the client goes through a full **disconnect →
reconnect** cycle, meaning it repeats **the entire Phase 1 + Phase 2** against
the new backend. This is the baseline we want to optimize.

### Where Time Goes

| Phase | Typical Duration | Bottleneck |
|-------|-----------------|------------|
| OOB Handshake | 2 × (client↔proxy + proxy↔backend) RTT | Network latency |
| CONNECTED→NEW | String table transfer (can be 100s of KB with many addons) | Bandwidth + netchan rate limiting |
| NEW→PRESPAWN | Client-side map load + precache | Client disk/CPU (not network) |
| PRESPAWN→FULL | Entity baselines | Bandwidth (one big burst) |

The netchannel's **bandwidth estimator starts low** on a fresh connection and
ramps up.  During early signon, SRCDS throttles reliable data to the estimated
rate.  With 1000+ precached models/sounds in the string tables, this phase
alone can take several seconds.

---

## Optimization 1: Challenge Pre-Fetch on Transfer (saves 1 RTT)

**Idea:** When `execute_transfer()` fires, the proxy knows the target backend
and that the client will reconnect within seconds.  Pre-fetch the challenge
from the target backend *before* the client reconnects.

**How It Works:**

```
[Transfer initiated — before retry is sent]
  1. Proxy sends A2S_GETCHALLENGE to target backend
     (using a proxy-generated client_challenge)
  2. Target backend responds with S2C_CHALLENGE
     containing server_challenge
  3. Proxy caches server_challenge for this client IP

[Client reconnects after retry]
  4. Client sends A2S_GETCHALLENGE (with real client_challenge)
  5. Proxy responds INSTANTLY with S2C_CHALLENGE:
     (server_challenge from cache, real client_challenge)
     — no backend RTT needed!
  6. Client sends C2S_CONNECT (server_challenge, real client_challenge)
  7. Proxy forwards C2S_CONNECT to backend as-is
     — backend validates server_challenge, doesn't care about client_challenge
```

**Why It Works:** SRCDS validates that `server_challenge` in C2S_CONNECT matches
what it issued.  The `client_challenge` is only echoed back for the client's own
anti-spoof check — the server doesn't validate it against the original
A2S_GETCHALLENGE.  So the proxy can swap in the real client_challenge in step 5
without the backend noticing.

**Constraint:** SRCDS keys challenges by `netadr_t` (IP + port).  The pre-fetch
A2S_GETCHALLENGE must come from the **same source IP:port** that will later send
C2S_CONNECT.  Two approaches:

- **Pre-allocate the backend socket** during transfer intent and store it.
  Reuse it as the new session's backend socket when the client reconnects.
- **Use a dedicated pre-fetch socket per backend** and check if SRCDS accepts
  C2S_CONNECT from a different source port.  If SRCDS keys only by IP (likely
  in newer builds), this is simpler.

**Savings:** 1 full RTT (client↔proxy + proxy↔backend) eliminated from Phase 1.
With proxy on the same host as backend: ~1-5ms saved.
With proxy on separate host: ~10-50ms saved per hop.

**Complexity:** Moderate.  Requires pre-allocated socket management and a
`ChallengeCache` alongside `TransferIntent`.

---

## Optimization 2: Signon State ACK Pipelining (saves 2–3 RTTs)

**Idea:** The signon state machine is a strict request-ack-advance protocol.
The server won't send phase N+1 data until the client acks phase N.  But the
client processes messages **sequentially from its receive buffer** — it doesn't
care if phase N+1 data arrives before it finishes processing phase N.  The proxy
can **immediately echo signon acks back to the backend** before the client has
even processed the data.

**How It Works:**

```
Without pipelining (current):                With pipelining:
─────────────────────────────                ──────────────────────
Server sends CONNECTED data                  Server sends CONNECTED data
  ↓ relay to client                            ↓ relay to client
  ↓ client processes...                        ↓ proxy IMMEDIATELY acks to server
  ↓ client sends ack                           ↓ server starts sending NEW data
  ↓ proxy relays ack to server                 ↓ client still processing CONNECTED...
  ↓ server sends NEW data                      ↓ client finishes, processes NEW data
  ... repeat ...                               ↓ proxy acks NEW immediately
                                               ↓ server sends SPAWN data
                                               ... all overlapped ...
```

The client receives a burst of all signon data instead of waiting for per-phase
round trips.  It processes everything sequentially from its netchannel buffer.

**Why It's Safe:** Source engine's netchannel is a reliable ordered stream over
UDP.  The client processes messages in receive order regardless of timing.  The
signon state machine is driven by **message processing**, not by when acks are
sent.  Receiving phase N+1 data before processing phase N is normal and handled
correctly (it sits in the buffer).

**Implementation Challenges:**

1. **Reliable subchannel protocol:** Signon state changes use the RELIABLE flag.
   Reliable packets have variable-length subchannel headers that the proxy
   currently doesn't parse.  To detect `net_SignonState` messages in the stream,
   the proxy needs to:
   - Parse the reliable subchannel header (stream index, fragment info)
   - Locate the payload within the reliable data
   - Detect `net_SignonState` (message type 6, 6-bit encoded)
   - Craft a matching reliable ack packet

2. **Sequence number management:** The proxy-generated ack is a new packet from
   the client's perspective that the real client didn't send.  This creates the
   same seq/ack offset problem as the retry injection — but now during signon,
   with many more packets in flight.  More complex fixup logic needed.

3. **Reliable stream state:** The proxy must track the reliable stream state
   (`m_nInReliableState`) to correctly acknowledge reliable data.  This is a
   3-bit value per subchannel that toggles on each reliable fragment.

**Savings:** 2–3 RTTs eliminated from Phase 2.  On a connection with 80ms total
RTT (client→proxy→backend), this saves 160–240ms.

**Complexity:** High.  Requires partial netchannel protocol implementation in
the proxy.  Risk of desyncing the reliable stream if implemented incorrectly.

**Simpler Alternative — Bandwidth Hint Injection:**
Instead of pipelining acks, inject `net_SetConVar` with `rate 0` (unlimited)
early in the connection to make the backend's netchannel think the client has
high bandwidth.  This makes it send signon data faster within each phase, even
if the phase count stays the same.  Much simpler to implement — just a single
injected packet.

---

## Optimization 3: Signon Data Caching Per Backend (saves bandwidth + time)

**Idea:** For servers with the **same addons**, the signon data in the
CONNECTED and NEW phases is largely identical:
- `svc_ServerInfo` — map name differs, rest is same
- `svc_ClassInfo` — identical (same entities from same addons)
- `svc_CreateStringTable` (model precache) — identical
- `svc_CreateStringTable` (sound precache) — identical
- `svc_CreateStringTable` (decal precache) — identical
- `net_SetConVar` — mostly identical

The proxy could cache the signon packet stream from a backend and replay it to
future connecting clients, bypassing the backend's rate-limited sending.

**How It Works:**

```
[First client connects to backend A]
  Proxy records all channel packets from S2C_CONNECTION through
  net_SignonState(NEW) into a per-backend signon cache.

[Second client connects to backend A]
  After S2C_CONNECTION, proxy replays cached signon packets to client
  at maximum speed (no rate limiting, no per-phase ack waiting).
  Simultaneously runs real signon with backend but discards its data
  (only needed for entity baselines which ARE per-client).

  Client receives all string tables instantly → starts map load faster.
```

**Invalidation:** Cache must be invalidated when:
- Map changes on the backend (detected via health check A2S_INFO)
- Server restarts
- Addon list changes (detected via string table content hash)

**Why It Helps Most for Transfers:** On transfer, all servers share the same
addons.  The string tables (model list, sound list) are identical.  The only
per-server difference is the map name in `svc_ServerInfo` and the entity
baselines.  If the proxy caches and replays the string tables, the client gets
them at wire speed instead of waiting for the backend's bandwidth ramp-up.

**Complexity:** Very high.  Requires:
- Full netchannel reliable stream parsing and replay
- Sequence number remapping between cached and live streams
- Cache invalidation logic
- Handling edge cases (client disconnects mid-replay, backend version changes)

---

## Optimization 4: Pre-Allocated Socket + Instant Session (saves ~5ms)

**Idea:** Currently, on A2S_GETCHALLENGE the proxy calls `UdpSocket::bind("0.0.0.0:0")`
to create a new backend socket.  During a transfer, this socket could be
**pre-allocated** when the transfer intent is set.

```rust
// In execute_transfer(), before sending retry:
let warm_socket = UdpSocket::bind("0.0.0.0:0").await?;
sessions.set_warm_socket(client_ip, warm_socket);

// In relay_worker(), on A2S_GETCHALLENGE with transfer intent:
let backend_socket = sessions.take_warm_socket(client_ip)
    .unwrap_or(UdpSocket::bind("0.0.0.0:0").await?);
```

**Savings:** Eliminates socket allocation from the hot path.  Minimal (~1-5ms)
but free and simple.

**Synergy:** This is required for Optimization 1 (Challenge Pre-Fetch) since the
pre-fetched challenge is bound to the socket's source port.

---

## Optimization 5: Netchannel Rate Boost via ConVar Injection (saves seconds)

**Idea:** SRCDS throttles signon data based on the client's `rate` ConVar and
its own bandwidth estimation.  The default `rate` for new connections is often
low (80000 bytes/s).  The proxy can inject a `net_SetConVar` packet with
`rate 786432` (max) at the start of the connection so the backend immediately
sends at maximum speed.

**How It Works:**

```
[After S2C_CONNECTION, before first signon data]
  Proxy → Backend: inject net_SetConVar("rate", "786432")
  Backend now sends signon data at maximum allowed rate.
```

**Implementation:**
```rust
fn build_rate_boost(out_seq: u32, in_ack: u32, challenge: u32) -> Vec<u8> {
    let mut bits = BitWriter::new();
    bits.write_bits(NetMessage::SetConVar as u32, NETMSG_TYPE_BITS);
    // SetConVar header: count (8 bits)
    bits.write_bits(1, 8);
    // key: "rate\0"
    for &b in b"rate\0" { bits.write_bits(b as u32, 8); }
    // value: "786432\0"
    for &b in b"786432\0" { bits.write_bits(b as u32, 8); }
    build_channel_packet(out_seq, in_ack, challenge, &bits.finish())
}
```

**Constraint:** This creates the same seq/ack offset as the retry injection
(+1 to client-visible seq).  Needs the same `pending_boost` fixup.  Also,
the backend's `sv_maxrate` clamps the effective value — ensure backends have
`sv_maxrate 0` (unlimited).

**Savings:** On a server with large string tables (1000+ models/sounds), this
can reduce the CONNECTED→NEW phase from seconds to hundreds of milliseconds.
This is potentially the **highest-impact single optimization** because string
table transfer is often the longest phase.

**Complexity:** Moderate.  Same seq/ack fixup pattern as retry injection.
Only one packet to inject.

**Alternative (server-side, no proxy change):** Simply set `rate 786432` in the
backend's `server.cfg`:
```
sv_maxrate 0
sv_minrate 786432
```
This forces all clients to use high rate from the start.  Zero proxy complexity.
**Try this first.**

---

## Optimization 6: Parallel Transfer Handshake (saves full disconnect time)

**Idea:** When a transfer is triggered, the client must fully disconnect before
reconnecting.  The disconnect → reconnect cycle takes time (client-side
processing: CancelAuthTicket, UI transition, CheckForResend timer).  Instead of
waiting, the proxy could start the OOB handshake with the new backend **in
parallel** while the client is still disconnecting from the old one.

**How It Works:**

```
[Transfer initiated]
  Proxy → Client: retry command
  Proxy → New Backend: A2S_GETCHALLENGE     ← parallel!

  ... client is disconnecting (100-500ms) ...

  New Backend → Proxy: S2C_CHALLENGE         ← cached
  Client finishes disconnect, starts reconnect

[Client reconnects]
  Client → Proxy: A2S_GETCHALLENGE
  Proxy → Client: S2C_CHALLENGE (from cache) ← INSTANT
  Client → Proxy: C2S_CONNECT
  Proxy → Backend: C2S_CONNECT              ← no waiting
```

This is essentially Optimization 1 executed at the moment of transfer rather
than lazily.  The client's disconnect period (~200-500ms) fully overlaps with
the backend challenge exchange.

**Savings:** The entire OOB RTT 1 is hidden behind the disconnect period.
Effective saving: 1 RTT (50-100ms).

---

## Optimization Summary & Recommended Priority

| # | Optimization | RTTs Saved | Complexity | Prerequisites |
|---|-------------|-----------|------------|---------------|
| 5 | Rate Boost (server-side `sv_minrate`) | 0 RTTs but seconds faster | **None** | Just config |
| 5 | Rate Boost (proxy ConVar injection) | 0 RTTs but seconds faster | Moderate | seq/ack fixup |
| 1+6 | Challenge Pre-Fetch + Parallel Handshake | 1 RTT | Moderate | Pre-alloc socket |
| 4 | Pre-Allocated Socket | ~5ms | Low | None |
| 2 | Signon ACK Pipelining | 2–3 RTTs | High | Reliable stream parsing |
| 3 | Signon Data Caching | 2–3 RTTs + bandwidth | Very High | Full netchannel impl |

### Recommended Implementation Order:

1. **`sv_minrate 786432` + `sv_maxrate 0` on all backends** — zero code,
   biggest practical impact.  Eliminates the bandwidth ramp-up bottleneck
   that makes signon slow.

2. **Challenge Pre-Fetch + Pre-Allocated Socket** — moderate code, cleanly
   saves 1 RTT on every transfer.  Pairs with existing transfer intent
   infrastructure.

3. **ConVar Rate Injection** — if server-side config isn't enough (e.g. you
   want per-client control), implement the proxy-side rate boost packet.

4. **Signon ACK Pipelining** — only if profiling shows signon RTTs are still
   the bottleneck after rate boost.  High complexity, high reward.

5. **Signon Data Caching** — ultimate optimization, but extremely complex.
   Only pursue if all above are exhausted and join times are still too slow.