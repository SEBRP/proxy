# Thin Proxy Analysis — What Actually Needs Parsing?

## Your Question

> Doesn't the proxy just need to readdress/reroute the packets?

**Almost, yes.** During normal play, the proxy is a dumb UDP relay — zero payload inspection. The complexity only appears during backend swaps, and even then it's far less than a full protocol reimplementation.

Let me prove this by analyzing every stage.

---

## 1. Normal Play: Pure Relay (Zero Parsing)

During normal gameplay, the proxy does this:

```
Client (1.2.3.4:27005)                     Backend A (10.0.0.1:27015)
    │                                           │
    │  UDP packet (any content)                 │
    ├──────────► Proxy ────────────────────────►│
    │            (read from sock1,              │
    │             write to sock2)               │
    │                                           │
    │◄──────── Proxy ◄────────────────────────┤
    │           (read from sock2,               │
    │            write to sock1)                │
```

The proxy is two `recvfrom()` + `sendto()` calls per packet. **No parsing. No modification. Raw byte copy.** The Source engine protocol doesn't embed IP addresses in the payload (unlike SIP/RTP), so the client and backend don't know a proxy exists.

```rust
// This is the entire normal-play loop:
loop {
    tokio::select! {
        // Client → Backend
        result = client_socket.recv_from(&mut buf) => {
            let (len, _src) = result?;
            backend_socket.send_to(&buf[..len], backend_addr).await?;
        }
        // Backend → Client
        result = backend_socket.recv_from(&mut buf) => {
            let (len, _src) = result?;
            client_socket.send_to(&buf[..len], client_addr).await?;
        }
    }
}
```

**Performance:** This adds ~0.1-0.5ms latency per packet (two syscalls + memcpy). On the same machine or in the same datacenter, imperceptible.

**Key point: 99.9% of the proxy's lifetime is spent doing this.** The complexity below only applies to the ~1-4 seconds during a backend swap.

---

## 2. What Actually Needs Parsing

### Summary Table

| Stage | What | Parse depth | Frequency |
|-------|------|-------------|-----------|
| Normal play | All packets | **NONE** — raw relay | 99.9% of time |
| Initial connect | OOB challenge/connect | **First 5 bytes** (magic + type) | Once per player |
| Backend swap trigger | One injected packet | **Write only** — proxy generates it | Once per transfer |
| Backend swap | OOB handshake with new backend | **First 5 bytes** | Once per transfer |
| Sequence translation | Packet header | **First 8 bytes** (two uint32) | During swap only |
| Disconnect interception | One message type | **First 5 bytes** of OOB | During swap only |

That's it. The proxy never needs to parse `svc_PacketEntities`, `svc_CreateStringTable`, `clc_Move`, or any of the complex bit-packed message types. They're opaque bytes.

---

## 3. Initial Connection (OOB Handshake)

When a client first connects, it uses **connectionless (OOB) packets** — these have a `FF FF FF FF` prefix:

```
Client → Proxy:  FF FF FF FF 71 ...    ('q' = A2S_GETCHALLENGE)
Proxy → Backend:  FF FF FF FF 71 ...    (forward unchanged)
Backend → Proxy: FF FF FF FF 41 ...    ('A' = S2C_CHALLENGE)
Proxy → Client:  FF FF FF FF 41 ...    (forward unchanged)
Client → Proxy:  FF FF FF FF 6B ...    ('k' = C2S_CONNECT + auth ticket)
Proxy → Backend:  FF FF FF FF 6B ...    (forward unchanged)
Backend → Proxy: FF FF FF FF 42 ...    ('B' = S2C_CONNECTION accepted)
Proxy → Client:  FF FF FF FF 42 ...    (forward unchanged)
```

Again: **pure relay.** The proxy just checks the first 4 bytes to know it's OOB (for routing purposes), but doesn't modify anything.

The proxy should **cache the client's auth ticket** from the `C2S_CONNECT` packet — it'll need it later for backend swaps (Section 6).

### OOB Packet Detection

```rust
fn is_oob_packet(data: &[u8]) -> bool {
    data.len() >= 5 && data[0..4] == [0xFF, 0xFF, 0xFF, 0xFF]
}

fn oob_type(data: &[u8]) -> u8 {
    data[4]  // 'q', 'A', 'k', 'B', etc.
}
```

That's the entire OOB parser.

---

## 4. The SIGNONSTATE_CONNECTED Trick (Deep Dive)

This is the key to everything. Let me explain exactly why it works and how far we can push it.

### What Happens During a Normal Map Change

When srcds runs `changelevel gm_construct`:

```
Step 1: Server sends net_SignonState message to client
        Message content: state = SIGNONSTATE_CONNECTED (2)
        
Step 2: Client receives it and:
        a) Shows the loading screen
        b) Unloads current map BSP
        c) Destroys all client-side entities
        d) Resets signon state machine to CONNECTED
        e) Does NOT close the UDP socket
        f) Does NOT reset CNetChan sequence numbers
        g) Does NOT re-authenticate with Steam
        h) Does NOT unmount addons (with clcontent!)
        
Step 3: Server sends new signon data:
        svc_ServerInfo (new map name, max players, etc.)
        svc_CreateStringTable × N (model list, sound list, etc.)
        net_SignonState → SIGNONSTATE_NEW (3)
        
Step 4: Client/server ping-pong through states 3→4→5→6
        Each state: server sends data, client acknowledges
        
Step 5: At SIGNONSTATE_FULL (6), player is in-game
```

### What the Client KEEPS Across a Signon Reset

This is critical:

| Kept? | What | Why it matters |
|-------|------|----------------|
| ✅ | UDP socket | Connection stays alive |
| ✅ | CNetChan (sequence numbers) | Packet ordering continues |
| ✅ | Reliable message state | In-flight reliables complete |
| ✅ | Steam auth session | No re-auth needed |
| ✅ | Mounted GMAs (with clcontent) | Content stays loaded |
| ✅ | Downloaded custom files | Maps, models from FastDL |
| ❌ | Entity state | All entities destroyed |
| ❌ | String tables | Rebuilt from new svc_CreateStringTable |
| ❌ | Client Lua state | Destroyed and rebuilt |
| ❌ | Map BSP | Unloaded, new map loaded |
| ❌ | Prediction state | Reset |

### The Insight

The client doesn't care WHO sends the signon data after a reset. It just processes whatever comes through the CNetChan. If the proxy:

1. Injects `net_SignonState(SIGNONSTATE_CONNECTED)` into the stream
2. Then forwards signon data from a **different backend**

...the client can't tell the difference. It looks exactly like a map change.

### How Far Can We Push This?

**Same map, different backend:**
If backend B runs the same map as backend A, the client might not even show a loading screen — or shows it for <1 second. The BSP is already loaded, string tables are similar. This is the fastest possible transfer.

**Different gamemode, same map:**
Loading screen appears briefly for Lua state rebuild (~1-3s), but no map load. Very fast.

**Different map:**
Normal map change length (5-20s depending on map complexity). Still no disconnect.

**Same addons (your Docker fleet):**
With clcontent, materials and models are already cached. The only cost is map load + Lua rebuild. This is where the combination of clcontent + proxy gives the biggest win.

---

## 5. Sequence Number Translation

### The Problem

The CNetChan survives the signon reset. Sequence numbers keep incrementing.

```
Client ↔ Backend A:
  Client out_seq: 5000
  Client in_seq:  4998  (last received from A)
  Backend A out_seq: 4998
  Backend A in_seq:  5000

[Swap happens]

Backend B starts fresh:
  Backend B out_seq: 0
  Backend B in_seq:  0
```

If the proxy forwards backend B's packet (seq=0) to the client, the client sees a massive sequence gap (4998 → 0) and disconnects.

### The Fix: Offset Translation

```
offset = last_backend_a_outgoing_seq   // e.g., 4998

Backend B sends packet with seq=0
  → Proxy translates to seq = 0 + 4998 = 4998
  → Client sees seq 4998 (no gap!)

Backend B sends packet with seq=1
  → Proxy translates to seq = 1 + 4998 = 4999
  → Client sees seq 4999 (correct!)

Client acks seq 4999
  → Proxy translates to ack = 4999 - 4998 = 1
  → Backend B sees ack 1 (correct!)
```

### Implementation

This is the ONLY payload modification the proxy ever does — and it's just two uint32 reads/writes at fixed byte offsets:

```rust
struct SequenceTranslator {
    // Offset to add to backend→client sequences
    outgoing_offset: u32,
    // Offset to subtract from client→backend acks  
    incoming_offset: u32,
}

impl SequenceTranslator {
    fn translate_to_client(&self, packet: &mut [u8]) {
        if is_oob_packet(packet) { return; }  // Don't touch OOB
        
        // Bytes 0-3: outgoing sequence
        let seq = u32::from_le_bytes(packet[0..4].try_into().unwrap());
        let translated = seq.wrapping_add(self.outgoing_offset);
        packet[0..4].copy_from_slice(&translated.to_le_bytes());
    }
    
    fn translate_to_backend(&self, packet: &mut [u8]) {
        if is_oob_packet(packet) { return; }
        
        // Bytes 4-7: acknowledged sequence
        let ack = u32::from_le_bytes(packet[4..8].try_into().unwrap());
        let translated = ack.wrapping_sub(self.incoming_offset);
        packet[4..8].copy_from_slice(&translated.to_le_bytes());
    }
}
```

**31 lines of code.** That's the entire sequence translation layer.

### When Is Translation Active?

- **Before first swap:** offset = 0. Translation is a no-op. Pure relay.
- **After swap N:** offset = accumulated from all previous backends.
- **Optimization:** Skip the translation entirely until the first swap happens.

---

## 6. Backend Swap Procedure (Revised — Thin Version)

Here's the full swap procedure with only the minimal protocol awareness:

```
TIME    PROXY ACTION                               WHAT CLIENT SEES
─────────────────────────────────────────────────────────────────────
T+0ms   Coordinator says: "move player X to backend B"

T+1ms   Proxy stops relaying backend A → client    Nothing (no new packets)
        Proxy queues client → backend A packets     

T+2ms   Proxy constructs ONE signon reset packet:  Loading screen appears
        net_SignonState(SIGNONSTATE_CONNECTED)
        Sends it to client with correct sequence #

T+5ms   Proxy sends OOB disconnect to backend A    (invisible to client)

T+10ms  Proxy sends OOB challenge request to B     Loading screen...
T+50ms  Backend B responds with challenge           Loading screen...
T+60ms  Proxy sends OOB connect + cached auth to B Loading screen...
T+100ms Backend B accepts connection                Loading screen...

T+110ms Proxy calculates sequence offset:           Loading screen...
        offset = last_client_seq - 0
        Begins forwarding B→client with translation

T+120ms Backend B sends svc_ServerInfo              Loading screen shows
        (forwarded with translated seq)             "Connecting to..."

T+200ms Backend B sends string tables               Loading screen shows
        (forwarded opaquely)                        map name

T+500ms Backend B sends full entity baseline        Loading screen shows
        (forwarded opaquely)                        progress bar

T+1-5s  Signon completes → SIGNONSTATE_FULL         Player is in-game!

T+5s+   Normal relay resumes (with seq translation) Playing
```

### The ONE Packet the Proxy Must Construct

The proxy only needs to generate a single packet for the injection:

```rust
fn build_signon_reset_packet(out_seq: u32, in_ack: u32) -> Vec<u8> {
    let mut packet = Vec::new();
    
    // Packet header
    packet.extend_from_slice(&out_seq.to_le_bytes());      // outgoing seq
    packet.extend_from_slice(&in_ack.to_le_bytes());       // incoming ack
    packet.push(0x01);  // flags: IS_RELIABLE
    
    // Reliable state header (simplified — may need subchannel bits)
    // ...
    
    // Message payload (bit-packed):
    // net_SignonState = message type 6 (6 bits) + signon_state byte
    let mut bits = BitWriter::new();
    bits.write(6, 6);  // message type: net_SignonState
    bits.write(2, 8);  // SIGNONSTATE_CONNECTED = 2
    bits.write(-1i32 as u32, 32);  // spawn count (-1 = reset)
    
    packet.extend_from_slice(&bits.finish());
    packet
}
```

That's ~30 lines. This is the only bit-level writing the proxy ever does.

### What About the OOB Handshake with Backend B?

The proxy connects to backend B using the same OOB protocol a regular client would. But it doesn't need to implement a full client — it just replays the cached auth ticket:

```rust
async fn connect_to_backend(proxy: &Proxy, backend_addr: SocketAddr, 
                             cached_auth: &[u8]) -> Result<()> {
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    
    // Step 1: Request challenge
    let challenge_req = build_oob_challenge_request();
    socket.send_to(&challenge_req, backend_addr).await?;
    
    // Step 2: Receive challenge
    let mut buf = [0u8; 4096];
    let (len, _) = socket.recv_from(&mut buf).await?;
    let challenge_number = parse_challenge_response(&buf[..len])?;
    
    // Step 3: Send connect with cached auth ticket
    let connect_packet = build_oob_connect(challenge_number, cached_auth);
    socket.send_to(&connect_packet, backend_addr).await?;
    
    // Step 4: Wait for acceptance
    let (len, _) = socket.recv_from(&mut buf).await?;
    verify_connection_accepted(&buf[..len])?;
    
    Ok(())
}
```

The OOB packets are simple byte sequences — no bit packing. The format is documented in Source SDK 2013.

---

## 7. What the Proxy Does NOT Need

Let me be explicit about what you **don't** have to build:

| Not needed | Why |
|------------|-----|
| Bit-level message parser (full) | Only need to WRITE one message type (net_SignonState). Never need to READ bit-packed messages. |
| Entity state tracking | Full baseline from new backend. Client resets. |
| String table caching | Forwarded opaquely from new backend. |
| Delta compression | Never touches entity data. |
| Prediction state | Client handles this on signon reset. |
| Client-side state machine | Don't need to track signon progression — just forward packets. |
| File transfer handling | Forwarded opaquely (subchannels pass through). |
| Voice codec | Your existing module handles this. |
| ConVar replication | Forwarded opaquely. |
| Game events | Forwarded opaquely. |

### What the Proxy DOES Need

| Required | Code size | Purpose |
|----------|-----------|---------|
| UDP relay loop | ~50 lines | Normal play |
| OOB packet detection | ~5 lines | Distinguish connection vs channel packets |
| Auth ticket cache | ~20 lines | Save client's ticket on initial connect |
| OOB handshake client | ~80 lines | Connect to new backend during swap |
| Sequence translator | ~30 lines | Offset seq nums after swap |
| Signon reset injector | ~30 lines | Build one packet to reset client |
| Swap orchestrator | ~100 lines | Coordinate the swap steps |
| Control API | ~100 lines | HTTP endpoint to trigger transfers |
| **Total** | **~400-500 lines of core logic** | |

Plus infrastructure (async runtime, config, logging, error handling) — maybe 1500-2000 lines total for a working prototype.

---

## 8. The Remaining Hard Questions

### 8.1 Steam Auth Ticket Reuse

When the proxy forwards the cached auth ticket to backend B, will Steam accept it?

**If backends use `-insecure` and trust the proxy:** Yes. The backend skips Steam validation entirely. You verify auth once at the proxy level.

**If backends validate with Steam:** The ticket might be rejected as "already in use." For a server network where you control all backends, `-insecure` is fine — your firewall ensures only the proxy can reach backends.

Server-side binary module approach (alternative):
```
Backend receives connect → checks if source IP is proxy → 
  if yes: skip Steam auth, trust proxy's SteamID header
  if no: reject connection
```

This avoids running `-insecure` globally while still trusting proxy connections.

### 8.2 Reliable Message State Across Swap

During the swap, there may be unacknowledged reliable messages from backend A. After the swap:

- Client might ack them (using old sequence numbers)
- Backend B doesn't know about them

**Solution:** The proxy absorbs these stale acks silently. Backend B starts its own reliable stream. The signon reset on the client side means the client stops expecting reliable data from backend A — the reset acts as an implicit acknowledgment.

In practice: the signon reset is itself a reliable message. Once the client processes it and responds, all prior reliable state is resolved. The proxy can discard any backend A reliable state at that point.

### 8.3 Client Timeout During Swap

The client expects packets regularly. If the proxy stops forwarding during the swap (~100-500ms for the OOB handshake), will the client disconnect?

**No.** Source's timeout is 30 seconds (configurable, `cl_timeout`). A 500ms gap is invisible. The engine handles brief packet gaps constantly due to network conditions.

However: the proxy should send `net_Tick` keepalives to the client during the gap to prevent the client from assuming the connection is dead for longer swaps.

### 8.4 Multiple Backend Connections

Can the proxy pre-connect to backend B BEFORE triggering the swap? Yes:

```
T+0s    Proxy pre-connects to backend B (OOB handshake)
        Backend B allocates a client slot, waits in SIGNONSTATE_CONNECTED
T+...   Time passes (seconds, minutes — doesn't matter)
T+Ns    Swap triggered
T+Ns+1  Proxy injects signon reset to client
T+Ns+2  Proxy begins forwarding from backend B
        (skipping OOB handshake — already done!)
```

This reduces swap time from ~100-500ms to ~1-5ms. The client sees an almost instantaneous "map change."

**Pre-warming** all backends means transfers happen in single-digit milliseconds. The only visible delay is the client loading assets for the new map.

### 8.5 What If the Maps Are the Same?

If backend A and B run the same map (e.g., rotating between identical DarkRP servers for load balancing):

- Client already has the BSP loaded
- Client already has the string tables (models, sounds) — they're identical
- Client already has entities cached (prediction data)

The signon reset still destroys entity state, but the map load step is nearly instant. The client shows a loading screen for **1-3 seconds** (just Lua rebuild).

With clcontent: materials and models are cached. The client might finish the signon sequence before the loading screen even fully renders.

---

## 9. Revised Implementation Roadmap

Given that the proxy is much thinner than originally thought:

### Phase 1: UDP Relay (3-5 days)
- [ ] Async UDP relay (tokio)
- [ ] Client session tracking (addr → backend mapping)
- [ ] OOB packet detection (4-byte prefix check)
- [ ] Auth ticket caching from C2S_CONNECT

**Milestone:** Players connect through proxy and play normally. Proxy is invisible.

### Phase 2: Backend Connector (3-5 days)
- [ ] OOB challenge/connect client (to connect to backends)
- [ ] Pre-warm connections to backends
- [ ] Backend health checks

**Milestone:** Proxy can establish its own connections to srcds instances.

### Phase 3: Sequence Translation (2-3 days)
- [ ] Sequence offset calculation
- [ ] Header rewriting (bytes 0-7)
- [ ] Verify reliability still works across translated sequences

**Milestone:** Proxy can relay packets with different sequence spaces.

### Phase 4: Signon Reset Injection (3-5 days)
- [ ] Build net_SignonState packet (the one bit-packed message)
- [ ] Inject into client stream at correct sequence
- [ ] Swap traffic from backend A to backend B
- [ ] Handle stale reliable acks

**Milestone:** Backend swap works. Player sees a map change.

### Phase 5: Control API + Polish (3-5 days)
- [ ] HTTP API for triggering transfers
- [ ] Redis integration for coordination with your existing system
- [ ] Graceful backend failure handling
- [ ] Logging, metrics

**Milestone:** Production-ready proxy.

### Total: 2-4 weeks (one developer)

This is 3-4× faster than my original estimate because we're building a thin relay, not a protocol parser.

---

## 10. Architecture Diagram (Revised)

```
┌──────────────────────────────────────────────────────────────┐
│                     GModProxy (Rust)                          │
│                                                               │
│  ┌──────────────────────────────────────────────────────┐    │
│  │  UDP Relay Loop (99.9% of work)                      │    │
│  │                                                      │    │
│  │  recv(client) → sendto(backend)                      │    │
│  │  recv(backend) → sendto(client)                      │    │
│  │                                                      │    │
│  │  Only modification: seq offset (8 bytes, after swap) │    │
│  └──────────────────────────────────────────────────────┘    │
│                                                               │
│  ┌─────────────────┐  ┌────────────────┐  ┌──────────────┐  │
│  │  OOB Handler     │  │  Swap Engine   │  │  Control API │  │
│  │  - Detect 4-byte │  │  - Inject 1    │  │  - HTTP      │  │
│  │    prefix         │  │    signon pkt  │  │  - "transfer │  │
│  │  - Cache auth    │  │  - Calc offset │  │    player X  │  │
│  │    ticket         │  │  - Pre-warm    │  │    to Y"     │  │
│  │  - Connect to    │  │    backends    │  │              │  │
│  │    new backends  │  │                │  │              │  │
│  └─────────────────┘  └────────────────┘  └──────────────┘  │
└──────────────────────────────────────────────────────────────┘
```

### Code Complexity Comparison

| Approach | Core lines | Parse depth | Risk |
|----------|-----------|-------------|------|
| Full protocol proxy (original estimate) | ~5,000-10,000 | Bit-level, every message | High |
| **Thin relay proxy (this analysis)** | **~500-800** | **8 bytes header + 1 OOB type byte** | **Low** |
| clcontent (what you have) | ~800 | Engine hooks | Medium |

The thin proxy is comparable in complexity to clcontent itself.

---

## 11. Risk Assessment

| Risk | Likelihood | Impact | Mitigation |
|------|-----------|--------|------------|
| Sequence translation breaks reliability | Low | High (disconnect) | Test extensively; fallback to clean reconnect |
| Signon reset packet format wrong | Medium | High (client ignores it) | Test against Source SDK reference; iterate |
| Steam rejects reused auth ticket | Low (with -insecure) | Medium | Use -insecure or token-based auth |
| GMod update changes header format | Very low | High | Source header hasn't changed since 2012 |
| Swap timing too slow | Low | Low (just a longer load) | Pre-warm backend connections |
| Reliable state corruption | Medium | High (disconnect) | Absorb stale acks; signon reset clears state |

**The highest risk is getting the signon reset packet format exactly right.** This requires testing against a real GMod client. Once that works, everything else is plumbing.

---

## 12. Test Plan

### Step 1: Invisible relay
Set up proxy between client and single backend. Play normally for 30 minutes. Verify zero difference in behavior.

### Step 2: Sequence translation
Add artificial offset (don't swap backends, just translate sequences). Play normally. Verify no disconnects.

### Step 3: Signon reset injection
Inject signon reset into live session. Immediately re-inject signon data from the SAME backend. Client should see a "map change" back to the same map. This tests the injection without any backend swap.

### Step 4: Actual swap
Swap from backend A to backend B (different map). Verify client loads new map without disconnect.

### Step 5: Same-map swap
Swap from backend A to backend B (same map). Measure loading time. Should be 1-5 seconds.

### Step 6: Stress test
Rapid swaps, concurrent players, packet loss simulation.
