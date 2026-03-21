# Server Transfer via Client Retry

When transferring a player from one backend game-server to another, the proxy
triggers a clean client reconnect using the `retry` console command. Since
`retry` is **not** on GMod's [Blocked ConCommands](https://wiki.facepunch.com/gmod/Blocked_ConCommands)
list, the client performs a full disconnect → reconnect cycle against the proxy,
generating a fresh Steam auth ticket in the process.

## How It Works

```text
1. Server-side Lua calls transfer trigger (e.g. net message to proxy)
2. Proxy records the target backend for this client's session
3. Proxy crafts a channel packet containing NET_StringCmd("retry") and sends
   it to the client — identical to what Player:ConCommand("retry") would produce
4. Client executes `retry`: full Disconnect() (CancelAuthTicket) then reconnect
5. Client reconnects to the proxy address (GetAuthSessionTicket → fresh ticket)
6. Proxy recognizes returning client, routes to target backend
7. Proxy injects backend password into C2S_CONNECT as before
8. New backend receives fresh, valid Steam auth ticket → success
```

## Why This Works

- `retry` triggers a full `Disconnect()` → `CheckForResend()` →
  `SendConnectPacket()` → `PrepareSteamConnectResponse()` cycle
- `CancelAuthTicket()` is called during disconnect, releasing the old ticket
- `GetAuthSessionTicket()` generates a fresh ticket for the new connection
- The client reconnects to the **same proxy address** it was already on,
  so from the user's perspective it's a brief loading screen, not a server change
- Real SteamIDs, real auth — no hacks, no binary modules, no `sv_lan`

## Previous Problem (for context)

Steam auth tickets are single-use. Once `BeginAuthSession()` is called on
backend A, replaying the same ticket on backend B fails with
`k_EAuthSessionResponseAuthTicketInvalidAlreadyUsed` (failure code 7).
The Source Engine only generates a ticket during the initial connection flow —
there is no mid-session regeneration mechanism. `retry` solves this by forcing
the client through the full connection flow again.

## What Changes in the Proxy

### Can Be Removed

| Component | File(s) | Reason |
| --------- | ------- | ------ |
| **SeqTranslator** | `seq.rs`, used in `relay.rs`, `transfer.rs`, `session.rs` | No mid-connection backend swap → no sequence offset needed. Client starts a fresh connection with seq/ack at 0. |
| **Sequence/ACK translation** in relay | `relay.rs` (translate_to_client) | Same reason — fresh connection means native seq/ack. |
| **Sequence/ACK translation** in proxy | `proxy.rs` (translate_to_backend) | Same reason. |
| **Challenge swap logic** | `seq.rs` (swap_challenge, find_challenge_byte_offset) | New handshake produces matching challenges natively. |
| **Signon reset injection** | `packet_builder.rs` (signon reset), `transfer.rs` (send signon reset) | No need to reset signon state — client does a real disconnect + reconnect. |
| **OOB handshake replay** in transfer | `transfer.rs` (challenge/connect handshake with new backend) | The client performs its own real OOB handshake through the proxy. |
| **Cached C2S_CONNECT payload** | `session.rs` (set_cached_connect / cached_connect) | No need to replay a cached connect packet — client sends a fresh one. |
| *(read_seq/read_ack/write_seq/write_ack stay — needed for post-injection fixup, see below)* | | |

### Must Keep

| Component | File(s) | Reason |
| --------- | ------- | ------ |
| **Password injection** | `packet.rs` (inject_connect_password, replace_connect_password) | Still need to inject per-backend passwords into C2S_CONNECT. |
| **`last_backend_seq` / `last_client_seq` / challenge tracking** | `relay.rs`, `proxy.rs`, `session.rs` | Still needed to craft the retry packet with valid seq/ack/challenge. Simplified: just raw values, no offset math. |
| **`read_seq` / `read_ack` / `write_seq` / `write_ack` / `read_channel_challenge`** | `packet.rs` | Still needed: seq/challenge capture for crafting retry packet, and seq/ack patching during post-injection fixup until client disconnects. |
| **OOB packet classification** | `packet.rs` (is_oob, classify) | Still need to identify and route OOB handshake packets. |
| **Packet builder** (challenge, disconnect, A2S responses) | `packet_builder.rs` | Still need to build proxy-level responses (A2S_INFO, disconnect, challenge). |
| **Steam auth** (server browser listing) | `steam_auth.rs` | Proxy still registers with Steam master server. |
| **Health checker** | `health.rs` | Still probe backends for availability. |
| **Session store** (core routing) | `session.rs` | Still maps client addr → backend. Simplified: no seq state, no cached connect. |
| **Relay task** | `relay.rs` | Still forwards backend→client packets, just without translation. |
| **Rate limiter** | `rate_limiter.rs` | Still needed for connection throttling. |
| **TUI** | `tui/` | Still useful for monitoring. |

### Must Add / Change

| Change | Where | Details |
| ------ | ----- | ------- |
| **Transfer intent store** | `session.rs` or new field | When a transfer is requested, store `(client_addr, target_backend)` so that on reconnect the proxy knows where to route. Keyed by SteamID or client IP (IP is simpler since it doesn't change on retry). |
| **Send `retry` command to client** | `packet_builder.rs`, `transfer.rs` | Craft a channel packet with `NET_StringCmd("retry")` using `build_channel_packet()` + `BitWriter` — same pattern as `build_channel_disconnect()`. Needs correct `out_seq`, `in_ack`, and `challenge` from the active session. |
| **Reconnect routing** | `proxy.rs` (OOB handler) | On new C2S_CONNECT, check if this client IP has a pending transfer intent. If yes, route to target backend instead of default. Clear intent after use. |
| **Intent expiry** | `session.rs` | Transfer intents should expire after a timeout (e.g. 10s) in case the client never reconnects. |
| **Disconnect old backend** | `transfer.rs` or `proxy.rs` | Before or after triggering retry, send disconnect to old backend to free the player slot immediately. Or let the retry's natural disconnect handle it. |

## Transfer Flow (Detailed)

```text
Transfer request arrives (e.g. from backend Lua via net message / HTTP)
  │
  ├─ Store transfer intent: client_addr → target_backend (with TTL)
  │
  ├─ Proxy crafts NET_StringCmd("retry") channel packet using:
  │     - out_seq: last_backend_seq + 1 (so client accepts it)
  │     - in_ack:  last_client_seq      (echo what we last saw)
  │     - challenge: channel challenge from session
  │   Sends packet directly to client via proxy listener socket
  │   Sets session flag: pending_retry = true
  │
  ├─ While pending_retry (brief window until client disconnects):
  │     - Client → Backend: decrement client's ACK by 1
  │     - Backend → Client: increment backend's SEQ by 1
  │   (Compensates for the injected packet the backend doesn't know about)
  │
  ├─ Client engine processes "retry" → Disconnect() + reconnect
  │     - CancelAuthTicket() called during disconnect
  │     - GetAuthSessionTicket() called during reconnect
  │     - Session torn down, pending_retry cleared
  │
  ├─ Client reconnects to proxy address
  │     └─ A2S_GETCHALLENGE → proxy responds with S2C_CHALLENGE
  │     └─ C2S_CONNECT      → proxy checks transfer intent for this client
  │           ├─ Intent found → route to target backend, clear intent
  │           └─ No intent    → route to default backend
  │
  ├─ Proxy injects password into C2S_CONNECT if target backend requires one
  │
  └─ Proxy forwards C2S_CONNECT to target backend → normal connection flow
       └─ Fresh Steam auth ticket → BeginAuthSession succeeds
```

## Implementation Notes

The `NET_StringCmd("retry")` packet is built using the existing `build_channel_packet()`
infrastructure in `packet_builder.rs`. The pattern is identical to `build_channel_disconnect()`:

```rust
pub fn build_retry_command(out_seq: u32, in_ack: u32, challenge: u32) -> Vec<u8> {
    let mut bits = BitWriter::new();
    bits.write_bits(NetMessage::StringCmd as u32, NETMSG_TYPE_BITS);
    for &b in b"retry" {
        bits.write_bits(b as u32, 8);
    }
    bits.write_bits(0, 8); // NUL terminator
    build_channel_packet(out_seq, in_ack, challenge, &bits.finish())
}
```

The `out_seq` and `in_ack` values must be valid for the client to accept the
packet (Source Engine drops packets with unexpected sequence numbers). The proxy
already tracks `last_backend_seq` and `last_client_seq` per session — these
are needed for this packet even though they're no longer needed for translation.

### Post-injection seq/ack fixup

The injected retry packet creates a seq/ack mismatch between client and backend:

- **Client** saw an extra packet from "the server" (our injected one), so its
  expected incoming seq is now `last_backend_seq + 2` and it will ACK the
  injected packet's seq.
- **Backend** never sent that packet, so it expects the client's ACK values to
  match what *it* actually sent.

Until the client fully disconnects (which happens quickly — `retry` triggers
an immediate `Disconnect()`), the proxy must patch packets in both directions:

| Direction | Field | Fix |
| --------- | ----- | --- |
| Client → Backend | client's ACK (bytes 4-7) | Decrement by 1 (undo the extra seq the client saw) |
| Backend → Client | backend's SEQ (bytes 0-3) | Increment by 1 (keep continuity with our injected packet) |

This is a **temporary, short-lived** fixup — it only applies to the handful of
packets in flight between injecting `retry` and the client disconnecting. Once
the client disconnects and reconnects, everything starts fresh with no offsets.

The fixup can reuse the existing `read_seq`/`write_seq`/`read_ack`/`write_ack`
helpers. Set a `pending_retry: bool` flag on the session when the retry packet
is sent, and clear it when the session is torn down by the disconnect.

## Open Questions

- **`retry` behavior**: Does `retry` reconnect to the last `connect` address
  (which would be the proxy IP) or does it have edge cases? Needs testing.
- **Client experience**: How long is the reconnect? Is there a loading screen
  flash? Acceptable for gameplay?
- **Intent keying**: If two players share an IP (e.g. LAN party), we need
  to key by IP:port. The client port may change on reconnect — may need to
  key by SteamID extracted from the initial connection instead.
- **Seq fixup edge cases**: The post-injection fixup is only +1/-1 and only
  lasts a few packets. But if the client sends multiple packets before processing
  `retry`, all of them need the ACK fix. Need to confirm the fixup is applied
  consistently in both relay and proxy paths.
