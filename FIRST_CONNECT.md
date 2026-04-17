# Proxy-Terminated First Handshake

## Goal

On the **first** connection attempt from an unknown client IP, the proxy itself terminates the Source handshake (answers `A2S_GETCHALLENGE` with its own SteamID, accepts `C2S_CONNECT`, parses the Steam auth ticket, replies with `S2C_CONNECTION`), then immediately issues a `retry` command to bounce the client back to the proxy so the real backend session can be established. On **subsequent** connections from the same client IP, the proxy already knows the SteamID and directly opens a backend session as today.

Result: the client's Steam client library sees a completed connection to the proxy's `CSteamID` and writes the proxy into Recently Played. Routing decisions are then made with the real SteamID in hand instead of blind default routing.

## Current-state recap

- [proxy/handlers.rs:155](src/proxy/handlers.rs#L155) — `create_session()`: on unknown source + `A2S_GETCHALLENGE`, calls `resolve_backend()` (no SteamID yet), then forwards the packet verbatim to the backend.
- Backend sees the raw `A2S_GETCHALLENGE` and replies with its own `S2C_CHALLENGE` (backend's SteamID).
- [proxy/handlers.rs:79-100](src/proxy/handlers.rs#L79-L100) — SteamID is extracted from `C2S_CONNECT` **after** the session already exists, used only for mid-flight redirect via [relay.rs:98-137](src/relay.rs#L98-L137).
- [routing.rs:148](src/routing.rs#L148) — `resolve_backend` uses TransferIntent → KnownPlayerRule → default → reject. Known-players map is IP-keyed with 2h TTL after disconnect.
- [protocol/packet_builder.rs:154](src/protocol/packet_builder.rs#L154) — `build_retry_command` is a **channel packet** containing `NET_StringCmd("retry")`. Only works inside an established netchannel (needs captured channel challenge, seq/ack).
- [protocol/packet_builder.rs:65](src/protocol/packet_builder.rs#L65) — `build_s2c_challenge` already exists, already carries the proxy's SteamID.
- [steam_auth.rs:114](src/steam_auth.rs#L114) — proxy's persistent SteamID is available via `SteamAuthHandle::steam_id()`.
- [protocol/packet.rs:372](src/protocol/packet.rs#L372) — `extract_steam_id_64_from_packet` already parses the auth ticket out of `C2S_CONNECT`.
- [routing.rs:82](src/routing.rs#L82) — `insert_known_player(ip, steam_id)` caches the IP→SteamID mapping. **This is the cache the fast path uses**.

## Architecture of the new flow

### Fast path (IP is known)

`A2S_GETCHALLENGE` from an IP that has a known-player entry → skip proxy-side handshake, call `resolve_backend()` with the known SteamID → `create_session()` → forward to the right backend immediately. Password injection on `C2S_CONNECT` still happens in `handle_known_client`.

### Slow path (IP is unknown)

1. **`A2S_GETCHALLENGE` arrives from unknown IP.**
   - Proxy answers with `build_s2c_challenge(server_challenge, client_challenge, proxy_steam_id)` directly from the listener socket. No backend session yet.
   - Store a **pending pre-auth entry** keyed by `(client_ip, server_challenge)` so we can correlate the follow-up `C2S_CONNECT`. TTL ~15 s.

2. **`C2S_CONNECT` arrives from that IP.**
   - Validate it matches a pending pre-auth entry (server_challenge echo).
   - Parse `SteamID64` from the auth ticket via `extract_steam_id_64_from_packet`.
   - Insert into `routing.insert_known_player()` so the next step resolves correctly.
   - Call `resolve_backend()` with the SteamID populated → pick the backend.
   - If reject (offline/full): same reject-popup flow as today (pending_challenges path).
   - Otherwise: proceed to step 3.

3. **Send `S2C_CONNECTION` ("B") to the client.**
   - Need a new builder `build_s2c_connection()` mirroring SRCDS. Short OOB packet; payload is minimal — will need to verify against `CBaseServer::ConnectClient`.

4. **Immediately send an OOB retry/redirect command.**
   - Critical open question: can `retry` be delivered as an OOB string command at this stage, or does it need a channel packet? Inside a running netchannel, transfer uses channel packets (`build_retry_command` in packet_builder.rs). Between `S2C_CONNECTION` and signon state progression the client has no fully bound netchannel.
   - Candidates:
     - Option A: OOB `disconnect` / `print` telling the client to `connect <addr>`.
     - Option B: fake a minimal netchannel on the proxy side and send a channel `StringCmd("retry")`.
   - **This needs a spike.** Start with the simplest OOB approach first.

5. **Remember the routing decision.**
   - Set a `transfer_intent` for the client IP → chosen backend, with a TTL long enough (~30 s) to survive the full reconnect cycle.
   - Insert the SteamID into the known-players map so the next `A2S_GETCHALLENGE` from the same IP takes the fast path.

6. **Client disconnects, reconnects to proxy with a fresh `A2S_GETCHALLENGE`.**
   - This is now the "fast path": known-player entry populated, transfer_intent set → `resolve_backend()` returns the target backend directly → normal session created, forwarded to backend, password injected as today.

### Why the retry points back at the proxy, not the backend

If the retry tells the client to connect to the **proxy's** address (not the backend's), the client reconnects to the proxy. The known-players map ensures the proxy knows which backend to route to. The backend never sees the retry address; it just receives a forwarded session from the proxy. This preserves all existing proxy features (password injection, VAC, routing rules, etc.).

If `retry` without an argument works (client reconnects to whoever it was just talking to), that's also fine — same outcome.

## Concrete code changes

### 1. New pending pre-auth map in `Proxy`

[proxy/rejection.rs](src/proxy/rejection.rs): add a new field alongside the existing `pending_challenges` `DashMap` in `RejectionHandler`, or introduce a parallel `PendingPreAuth` map in `proxy/mod.rs`:

```rust
type PendingPreAuth = Arc<DashMap<IpAddr, PreAuthEntry>>;
struct PreAuthEntry {
    server_challenge: i32,
    client_challenge: i32,
    issued_at: Instant,
}
```

Used to correlate `A2S_GETCHALLENGE` → `C2S_CONNECT` without creating a backend session.

### 2. New `S2C_CONNECTION` builder

[protocol/packet_builder.rs](src/protocol/packet_builder.rs): add `build_s2c_connection()`. Reverse-engineer format from `CBaseServer::ConnectClient` / `CBaseClientState::ConnectionStart` in the Source SDK. Likely just `[FF FF FF FF] [42] [license/dummy bytes]`.

### 3. New OOB retry/redirect mechanism

[protocol/packet_builder.rs](src/protocol/packet_builder.rs): add `build_oob_redirect()` (or equivalent). The exact format depends on the spike. Candidates:

- `build_oob_disconnect_with_reconnect(addr)` — `S2C_CONNREJECT` with `"Please reconnect: <addr>"`
- `build_oob_stringcmd("retry")` — Source supports OOB `print` and some command replies
- Dummy channel packet with `StringCmd("retry")` (requires faking channel state)

**Spike first**; pick one.

### 4. Worker handler rewrite — slow-path branch for unknown IPs

In [proxy/handlers.rs](src/proxy/handlers.rs) where `A2S_GETCHALLENGE` on an unknown source calls `create_session()`:

```rust
Packet::Oob(OobType::A2sGetChallenge) => {
    if routing.get_known_player(&src_addr.ip()).is_some() {
        // fast path: fall through to existing create_session flow
    } else {
        // slow path: proxy terminates handshake
        handle_preauth_challenge(...).await;
        continue;
    }
}
```

Extend the `C2S_CONNECT` unknown-source branch in [proxy/handlers.rs](src/proxy/handlers.rs) to also handle the pre-auth case:

```rust
Packet::Oob(OobType::C2sConnect) => {
    // Case 1: reject popup two-step (existing code)
    if let Some(entry) = pending_challenges.get(&src_addr.ip()) { ... }

    // Case 2: NEW — pre-auth handshake in progress
    if let Some(entry) = pending_preauth.get(&src_addr.ip()) {
        handle_preauth_connect(...).await;
        continue;
    }
    continue;
}
```

### 5. `handle_preauth_challenge`

New helper:

- Generate server_challenge (reuse the XOR trick from [proxy/rejection.rs:104-111](src/proxy/rejection.rs#L104-L111) — `RejectionHandler::gen_challenge`).
- Build `S2C_CHALLENGE` with `steam_auth.steam_id()`.
- Insert `PreAuthEntry` into `pending_preauth` map.
- Send.

### 6. `handle_preauth_connect`

New helper:

- Verify echoed server_challenge matches pending entry.
- Parse SteamID from ticket. On failure: drop (or fall back to normal create_session).
- Routing decision: `routing.insert_known_player(ip, steam_id)` + call `resolve_backend` with the now-populated known-player entry. Handle offline/full reject cases.
- Send `S2C_CONNECTION`.
- Send OOB retry.
- Keep the known-player entry; it'll be consumed by the fast path on reconnect.
- Remove from `pending_preauth`.
- Bump metrics: `preauth_handshakes_total{result="ok|reject_full|reject_offline|bad_ticket"}`.

### 7. Triage TTL extension

[routing.rs](src/routing.rs): `TRIAGE_TTL` is currently 10 s. The reconnect cycle typically takes 1-3 s, but the client may rate-limit. Bump to 30 s, or introduce a separate longer TTL for "pre-auth resolved" entries.

### 8. Fast-path short-circuit

In `create_session` / the `A2S_GETCHALLENGE` branch: when the known-players map has a SteamID, forward the packet to the backend as today — nothing else changes. The backend generates its own `S2C_CHALLENGE` with its own SteamID; the client already has the proxy in its Recently Played from the first handshake.

### 9. Cleanup task

In the periodic cleanup task at [proxy/mod.rs:104-130](src/proxy/mod.rs#L104-L130), add `pending_preauth.retain(...)` with the pre-auth TTL alongside the existing `rejection_cleanup.cleanup()` call.

### 10. Metrics & TUI

- `preauth_handshakes_total{result}` counter.
- `preauth_pending` gauge for the map size.
- TUI status line: "pre-auth in flight: N".

## Open questions / spikes required (in order)

1. **Does `S2C_CONNECTION` alone suffice for Steam to register Recently Played, or does it need subsequent signon progression?** Test with a manual scaffold: write a standalone Rust binary that answers exactly `A2S_GETCHALLENGE → S2C_CHALLENGE → C2S_CONNECT → S2C_CONNECTION → OOB retry`. See if the proxy appears in Recently Played. **This is the go/no-go gate.**
2. **What's the wire format of `S2C_CONNECTION`?** Need to read SRCDS source (`CBaseServer::ConnectClient` / `CBaseClientState::ConnectionStart`).
3. **What's the right "go to this address" mechanism between `S2C_CONNECTION` and signon?** Try OOB disconnect + reconnect, `retry` OOB stringcmd, channel stringcmd with dummy state.
4. **Does the client tolerate the proxy's VAC flag?** Proxy is `AuthenticationAndSecure`, should be fine. Confirm during spike.
5. **Does `BeginAuthSession` on the proxy interfere with the backend's later `BeginAuthSession` for the same ticket?**
   - **Recommended**: don't call `BeginAuthSession` at all. Parse the SteamID from the ticket; the backend will validate.

## Risks and rollback

- **If the spike fails** (Recently Played needs deeper signon): fall back to the `S2C_CHALLENGE` steamid-rewrite approach, or accept that heavy-handed signon faking would be required and drop the feature.
- **Handshake latency**: adds one full RTT to the first-ever connect from any client IP. Acceptable; users see one extra "Connecting…" flicker.
- **Edge case — client abandons mid-handshake**: pending_preauth entry expires after TTL. No leaked state.
- **Edge case — client IP changes**: treated as a new client, runs the slow path again. Fine.
- **Edge case — client behind CGNAT with multiple users**: known-player entries from user A pollute routing for user B. Already a problem today. No regression.
- **GSLT session conflict**: unchanged — proxy uses its own GSLT, backends use theirs.

## Suggested implementation order

1. Spike the `S2C_CONNECTION` + OOB retry question in a throwaway binary. Verify Recently Played. **Blocking decision point.**
2. Add `build_s2c_connection()` and `build_oob_redirect()` (or equivalent) to `packet_builder.rs`.
3. Add `PendingPreAuth` map + helpers to `Proxy`.
4. Split `A2S_GETCHALLENGE` handling: fast path (known-player populated) vs. slow path (pre-auth).
5. Extend `C2S_CONNECT` unknown-source handling to recognize pre-auth.
6. Bump `TRIAGE_TTL` or add a longer TTL for pre-auth-resolved entries.
7. Metrics + TUI + cleanup task.
8. End-to-end test: fresh client → first connect → proxy in Recently Played → routed to correct backend → subsequent connects fast-path directly.

## Related TUI tasks

Independent of the handshake rewrite, two TUI improvements support debugging and observability of this feature:

### TUI task 1 — Show the proxy's SteamID

When `steam_auth` is configured and `SteamAuthHandle::steam_id()` returns non-zero (i.e. the `SteamServersConnected` callback has fired), display the assigned SteamID64 in the TUI header/status area alongside the existing Steam auth status indicator.

- Source: [steam_auth.rs:114-116](src/steam_auth.rs#L114-L116) already exposes the ID.
- Render: next to the `SteamAuthStatus` field in [tui/render.rs](src/tui/render.rs).
- Empty / pre-logon state: render `"—"` or `"pending"`.
- Useful for confirming the proxy actually logged on with the expected GSLT.

### TUI task 2 — Show the IP → SteamID routing-decision map

Expose the known-players map from [routing.rs](src/routing.rs) as a dedicated TUI panel.

- Columns: `Client IP | SteamID64 | Age | Source (session / cached)`.
- Data source: add `RoutingState::snapshot()` returning a `Vec<(IpAddr, u64, Duration, Source)>`.
- Render: new panel or tab in [tui/render.rs](src/tui/render.rs) / [tui/app.rs](src/tui/app.rs).
- Useful for confirming that the first-connect handshake is correctly populating entries and that subsequent connects are taking the fast path.
- Optional: also show pending pre-auth entries (`PendingPreAuth`) so in-flight handshakes are visible.

---

## Challenge mechanism research

This section documents exactly how the Source connect handshake works on the wire, what the proxy already implements, and what a pre-auth terminator needs to produce.

### 1. The packets involved

Source's connect uses four OOB packets (all prefixed with `FF FF FF FF`):

| Direction | Byte | Name | Purpose |
| --- | --- | --- | --- |
| C → S | `'q'` (0x71) | `A2S_GETCHALLENGE` | Client asks for a challenge number. |
| S → C | `'A'` (0x41) | `S2C_CHALLENGE` | Server replies with challenge + its SteamID + auth parameters. |
| C → S | `'k'` (0x6B) | `C2S_CONNECT` | Client sends name, password, game version, and **Steam auth ticket**. |
| S → C | `'B'` (0x42) | `S2C_CONNECTION` | Server accepts. Client enters signon. |

On rejection the server sends `'9'` (`S2C_REJECT`) instead of `'B'`, with a challenge echo and a reason string.

These are all already defined in [types.rs:60-97](src/protocol/types.rs#L60-L97).

### 2. `A2S_GETCHALLENGE` wire format (what the proxy receives)

```text
offset  size  field
  0     4     0xFFFFFFFF                  OOB header
  4     1     'q' (0x71)                  type
  5     4     client_challenge (i32 LE)   random nonce the client expects echoed
  9     var   padding string              "0000000000\0" on modern clients
```

Extraction is already implemented: [packet_builder.rs:85-92](src/protocol/packet_builder.rs#L85-L92) `extract_getchallenge_client_challenge`. The padding string is not interesting for us.

**Anti-spoofing purpose of client_challenge**: the client sends a fresh random value in `A2S_GETCHALLENGE` and expects the server to echo it back in `S2C_CHALLENGE`. Ensures the challenge reply is fresh (not a replay) and actually came from the server the client is querying. The client rejects any `S2C_CHALLENGE` where `client_challenge` doesn't match.

### 3. `S2C_CHALLENGE` wire format (what the proxy must produce)

Already implemented in [packet_builder.rs:65-83](src/protocol/packet_builder.rs#L65-L83) `build_s2c_challenge`. The layout it produces:

```text
offset  size  field                       value / meaning
  0     4     0xFFFFFFFF                  OOB header
  4     1     'A' (0x41)                  type
  5     4     S2C_MAGICVERSION (0x5A4F4933)  fixed magic — modern clients reject
                                              packets without it.
                                              Src: engine/baseserver.cpp
                                              CBaseServer::ReplyChallenge
  9     4     server_challenge (i32 LE)   number the client must echo in C2S_CONNECT
 13     4     client_challenge (i32 LE)   echoed from A2S_GETCHALLENGE
 17     4     auth_protocol (i32 LE) = 3  PROTOCOL_STEAM — tells client to use
                                              Steam auth (not legacy Steam2).
 21     2     steam2_encryption_key_len = 0
 23     8     server_steam_id (u64 LE)    the server's own CSteamID
 31     1     vac_secure (u8) = 1         server is VAC-secured
 32     7     cookie ("000000\0")         SRCDS default; client just checks it's present
```

Total: 39 bytes. This is exactly what `build_s2c_challenge(server_challenge, client_challenge, steam_id)` produces today. The offline/full reject paths in [proxy/rejection.rs](src/proxy/rejection.rs) already call it with `steam_auth.steam_id()` — meaning the challenge-issuing side for pre-auth **does not need new packet-building code**. We reuse this function.

### 4. Generating `server_challenge`

On real SRCDS, `server_challenge` is an opaque random number that the server stores and later verifies when `C2S_CONNECT` echoes it back. The server uses a short-lived challenge cache keyed by client address.

The proxy already generates one via [proxy/rejection.rs:104-111](src/proxy/rejection.rs#L104-L111) — `RejectionHandler::gen_challenge`:

```rust
let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().subsec_nanos();
let server_challenge = (nanos as i32)
    ^ (src_addr.port() as i32).wrapping_shl(16)
    ^ client_challenge.wrapping_mul(0x5851F42D_u32 as i32);
```

This is sufficient: it's non-predictable enough to reject stale/spoofed `C2S_CONNECT` packets, and the client never inspects its contents — it just echoes it back. We reuse the same generator for pre-auth.

**Storage**: insert `(server_challenge, client_challenge, issued_at)` into `PendingPreAuth`, keyed by client IP. TTL ~15 s. On `C2S_CONNECT` we look up the entry and verify the echoed value matches — otherwise drop.

### 5. `C2S_CONNECT` wire format (what the proxy must validate)

```text
offset  size  field
  0     4     0xFFFFFFFF                  OOB header
  4     1     'k' (0x6B)                  type
  5     4     protocol_version (i32 LE)   24 for current GMod (appid 4000)
  9     4     auth_protocol (i32 LE) = 3  PROTOCOL_STEAM
 13     4     server_challenge (i32 LE)   ← MUST match what we issued
 17     var   name\0                      player name, NUL-terminated
   var       password\0                   password (or empty), NUL-terminated
   var       game_version\0               e.g. "24.12.10\0"
   var  2    auth_ticket_len (u16 LE)
   var  var  auth_ticket                  starts with SteamID64 (u64 LE), then session data
```

Source file references already documented in [packet.rs:253-376](src/protocol/packet.rs#L253-L376). Note: `CONNECT_STRINGS_OFFSET = 16` (packet byte offset 21), so the strings region starts right after `server_challenge`.

Validation steps the proxy must do in `handle_preauth_connect`:

1. `extract_connect_challenge(data)` → verify it equals the `server_challenge` we stored for that IP ([packet_builder.rs:94-101](src/protocol/packet_builder.rs#L94-L101) already reads bytes 13..17).
2. `extract_steam_id_64_from_packet(data)` → the client's real SteamID64. Already implemented at [packet.rs:373-376](src/protocol/packet.rs#L373-L376).
3. Optional: verify `protocol_version` and `auth_protocol` match expectations.
4. **Do not** call `BeginAuthSession`. Parsing the SteamID is sufficient; the real backend will validate the ticket when the client later connects to it.

### 6. `S2C_CONNECTION` wire format (what the proxy must produce — NEW)

This is the piece we have to build from scratch. From reading SRCDS (`engine/baseserver.cpp CBaseServer::ConnectClient` and `engine/cl_main.cpp CClientState::ConnectionStart`), the successful accept packet is:

```text
offset  size  field
  0     4     0xFFFFFFFF                  OOB header
  4     1     'B' (0x42)                  type
```

On modern Source there is usually no payload after the `'B'`, or at most a small "encryption key required" flag. The simplest form — 5 bytes total — is accepted by Source 2013 / GMod clients and puts the client into signon state `SIGNONSTATE_CHALLENGE` (2). That's what the proxy will emit.

If experimentation shows clients expect extra bytes (e.g. a nonce or the server's "split player slot"), we extend the builder. **This is one of the things the spike must verify.**

New code in [packet_builder.rs](src/protocol/packet_builder.rs):

```rust
pub fn build_s2c_connection() -> Vec<u8> {
    let mut pkt = Vec::with_capacity(5);
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::S2cConnection as u8);
    pkt
}
```

### 7. Bouncing the client off the proxy (the "retry" step)

After `S2C_CONNECTION` the client is now in signon state 2 and starts sending reliable netchannel packets. We must get it to disconnect and reconnect before it times out waiting for `svc_ServerInfo`.

Three candidate mechanisms, in increasing complexity:

**A. OOB `S2C_CONNREJECT` with a reason (cheapest).** Source type `'9'`, already built by [packet_builder.rs:49-57](src/protocol/packet_builder.rs#L49-L57) `build_oob_reject_with_challenge`. Problem: this is a *rejection*, so the client will have already discarded the connection state before Steam writes the Recently Played entry. **Probably won't achieve the goal.** But worth testing as a baseline — if it *does* write Recently Played then we're done with zero extra work.

**B. OOB `S2C_CONNREJECT` sent *after* `S2C_CONNECTION`.** Send `'B'` first, wait a few ms (or just send immediately — UDP has no ordering guarantees but the client processes both in the same frame usually), then send `'9'` with reason `"#GMOD_Retry"` or similar. The client treats the `'B'` as an accept (writing Recently Played), then the `'9'` as an error popup that closes the connection. Client needs to manually reconnect. **Acceptable UX if it works** — the user sees "connected → retry message → join again".

**C. Channel packet with `NET_StringCmd("retry")`.** The cleanest from the client's perspective, but requires a fake minimal netchannel. After `S2C_CONNECTION` the client expects channel packets, not OOB. We'd need to:

- Build a channel packet with `out_seq=1`, `in_ack=0`, `flags=0` (no reliable, no challenge), and a tiny payload containing `NetMessage::StringCmd` + `"retry\0"`.
- The existing `build_retry_command` at [packet_builder.rs:154-163](src/protocol/packet_builder.rs#L154-L163) does exactly this but takes a `challenge` parameter — for pre-auth we pass `0` (no channel challenge established yet).
- Risk: the client may drop the packet if it expects the CHALLENGE flag. Needs verification.

**Recommendation**: try in order C → B → A during the spike. C is the ideal because it triggers an automatic `retry` (full disconnect + reconnect with a fresh auth ticket), which is exactly the behavior the transfer engine already relies on.

### 8. What the client does after `retry`

When the client executes `retry`:

1. `CBaseClientState::Disconnect()` — tears down the netchannel, clears signon state.
2. Re-resolves the server address (still the proxy's address — `retry` with no args means "same server").
3. `CBaseClientState::Connect(same_addr)` — starts a fresh handshake from `A2S_GETCHALLENGE`.
4. Importantly, it **generates a new Steam auth ticket** for the server's SteamID. Since the server SteamID is still the proxy's at this point (client hasn't talked to the backend yet), the ticket is bound to the proxy.
5. This new `A2S_GETCHALLENGE` arrives at the proxy. The IP is now in `known-players map` (populated during step 2 of the slow path), so the **fast path** triggers: `resolve_backend()` returns the chosen backend, `create_session()` forwards the challenge to the backend.
6. The backend replies with *its* `S2C_CHALLENGE` (backend's SteamID).
7. The client receives that challenge and generates **another** auth ticket, this time bound to the backend's SteamID. This is the ticket the backend validates.

Key insight: **the auth ticket is regenerated on each handshake attempt**, so there's no conflict between "proxy validated a ticket" and "backend validates a ticket" — they're different tickets, bound to different server SteamIDs. Each server sees only its own ticket.

### 9. Recently Played entry timing — RESOLVED EMPIRICALLY

**Test performed**: connected to a fresh server and fully spawned in, then disconnected → server appeared in Recently Played. Then connected to another fresh server and disconnected **during workshop content download** (before spawn) → server did **not** appear in Recently Played.

**Conclusion**: Steam writes the Recently Played entry only after the client has reached (or very nearly reached) `SIGNONSTATE_FULL` — i.e. past the workshop download phase and into actual gameplay. It is **not** written on `S2C_CONNECTION`, nor during the early signon states, nor even during the signon progression phase where the client is still fetching resources.

**Implication for this plan**: the three cheap redirect mechanisms (A/B/C from section 7) are all **dead**. None of them let the client progress far enough for Steam to record the entry:

- **A (rejection only)**: client never enters signon. No entry.
- **B (`'B'` + rejection)**: client enters signon state 2 but is kicked before receiving `svc_ServerInfo`. No entry.
- **C (`'B'` + channel `retry`)**: client enters signon state 2 and immediately disconnects via `retry`. No entry.

To actually populate Recently Played, the proxy would have to:

- Send `S2C_CONNECTION`.
- Send a full `svc_ServerInfo` + `svc_SendTable` + `svc_ClassInfo` + `svc_CreateStringTable` + signon progression.
- Somehow ship the workshop content (or convince the client that no workshop content is required).
- Get the client all the way to `SIGNONSTATE_FULL`.
- **Then** issue a `retry` to bounce it to the backend.

This is effectively "implement a fake SRCDS in the proxy". Not feasible within the scope of this plan.

### 9a. Plan status: RESCOPED — minimal fake SRCDS is feasible, and it's a one-time cost per client

The cheap "bounce at CONNECTED" termination approach (sections 1-8) is dead. **But** two observations reopen the plan:

1. **One-time registration is sufficient**. Recently Played entries persist indefinitely in Steam — users still see servers from years back. So the expensive "get the client to SIGNONSTATE_FULL" ceremony only has to run **once per client IP**. After that, the known-players cache takes over and every subsequent connect goes directly to the backend via the existing fast path.
2. **Workshop download can be skipped entirely**. GMod uses the `downloadables` string table for workshop addons. A server that creates the table empty tells the client "nothing to download", collapsing the signon phase from minutes to sub-second.

A follow-up research pass (see section 11) confirmed that a minimal fake SRCDS that drives a GMod client all the way to `SIGNONSTATE_FULL` is tractable — roughly 1500-2500 lines of new Rust code, dominated by a reliable-subchannel implementation and bitbuf writers. The protocol shortcuts that make it cheap:

- `svc_SendTable` is not sent by vanilla servers (`sv_sendtables=0`), so no SendTable CRC work needed.
- `svc_ClassInfo(createOnClient=true)` is ~6 bytes and tells the client to build datatables from its own local game.dll.
- All engine string tables can be created **empty** (including `downloadables` → no workshop).
- `svc_GameEventList` can be empty.
- The transition to FULL is triggered by one `svc_PacketEntities(is_delta=false, updated_entries=0)` after the client acks PRESPAWN.
- Then `NET_StringCmd("retry")` cleanly bounces the client back to the proxy address, where the known-players cache routes it to the real backend.

### 9c. Revised plan: one-shot signon registrar

**Goal**: on a client IP's *first* connect, the proxy runs a full fake signon to `SIGNONSTATE_FULL`, letting Steam write a Recently Played entry with the proxy's SteamID and hostname. Then issues `retry` to bounce the client to the correct backend. On all subsequent connects from that IP, the existing fast path handles routing directly.

**Caching**: the "has this IP seen the registrar" flag should be stored long-lived (e.g. sled DB or the known-players map). One-per-IP is fine, but scoping to `(ip, steamid)` is more precise if we extract SteamID during the registrar handshake. TTL can be weeks — Steam's own Recently Played has no expiry, so re-running the registrar is only needed if Steam somehow evicts the entry.

**What needs to exist**:

1. **Bitbuf writer** (`protocol/bitbuf.rs`, new): `WriteUBitLong`, `WriteString`, `WriteFloat`, `WriteChar`, `WriteShort`, `WriteLong`, `WriteOneBit`. Source's bit-packing is little-endian within bytes, LSB-first within a byte. ~300 lines with tests.

2. **Reliable subchannel state machine** (`protocol/netchan.rs`, new): Source's reliable protocol uses 8 subchannels, each can carry one reliable message at a time. Messages larger than ~1024 bytes are fragmented across multiple packets. Full duplex: the proxy needs to *send* reliable messages (serverinfo, string tables, signon buffer) and *receive* reliable acks from the client. This is the single largest component — ~800-1500 lines. **Highest risk**: the subchannel + fragment protocol is underdocumented; will need packet capture comparison against a real GMod server. Reference: `engine/net_chan.cpp CNetChan::ProcessPacketHeader` / `CNetChan::SendSubChannelData`.

3. **`svc_*` writers** (`protocol/svc.rs`, new): `svc_ServerInfo`, `svc_ClassInfo`, `svc_CreateStringTable` (empty bodies), `svc_VoiceInit`, `svc_GameEventList` (empty), `svc_PacketEntities(empty)`, `NET_Tick`, `NET_SignonState`, `NET_StringCmd`. ~400 lines.

4. **Signon state machine** (`registrar.rs`, new): owns a per-client registrar session. Drives state transitions CONNECTED → NEW → PRESPAWN → SPAWN → FULL by sending the right reliable messages at the right time and consuming the client's ack echoes. Times out after 10-15s if the client doesn't progress. ~300 lines.

5. **Integration** (`proxy/handlers.rs` / new connection handler / a new OOB branch):
   - On `A2S_GETCHALLENGE` from an unknown IP, check "has-been-registered" cache.
   - If already registered → existing slow path (forward to backend).
   - If not → spin up a registrar session, respond with proxy's `S2C_CHALLENGE` (using `steam_auth.steam_id()`), handle `C2S_CONNECT`, send `S2C_CONNECTION`, then start pumping signon data.
   - On reaching FULL → mark IP as registered, send reliable `NET_StringCmd("retry")`, tear down the registrar session.
   - Client's subsequent `A2S_GETCHALLENGE` (after retry) hits the slow path because the IP is marked registered but the known-players map still has the SteamID from registrar handshake.

6. **Cache** ([routing.rs](src/routing.rs) addition): `registered_ips: DashMap<IpAddr, Instant>` with a long TTL (e.g. 30 days). Persisted to disk via sled so restarts don't re-run the registrar.

7. **Kill switch / config flag**: `[proxy].recently_played_registrar = true` so we can turn it off if it misbehaves in prod.

### 9d. Critical assumptions to verify before / during implementation

The plan depends on several assumptions pulled from code reading, not empirical tests. Each should be verified against a real GMod client early — a failure on any of these could cascade.

1. **`svc_ClassInfo(createOnClient=true)` is alive on GMod protocol 24.** The 2018 CS:GO code had a dead bitbuf handler that rejected `createOnClient=true`, but Source 2013 / GMod still use the bitbuf path. Verify by capturing a real handshake to a GMod SRCDS with `net_showmsg svc_ClassInfo`.
2. **GMod extends `svc_ServerInfo`** with trailing `m_szLoadingURL` and `m_szGamemode` strings. The gamemode string must be non-empty and resolvable (`"sandbox"` is safest — always installed). Verify field order on protocol 24 via wire capture.
3. **`m_szMapName = "gm_construct"`** is accepted by the client without requiring a BSP download, because it's always in the local install. Alternative: use whatever map the default backend is currently running.
4. **Empty `downloadables` table** really does skip the workshop phase end-to-end. Known to work for servers with no workshop addons, but needs confirmation in this synthetic context.
5. **`NET_StringCmd("retry")` works from first tick of FULL.** The client may need at least one game tick to pass before it can process `retry`. If so, send `NET_Tick` + empty `svc_PacketEntities` a few times before the `retry`.
6. **Steam writes Recently Played on a "brief" FULL visit.** The original empirical test confirmed FULL is required; it did NOT confirm how long the client must stay in FULL. Best guess: writes happen on entering FULL or on the first gameplay tick. Needs verification by checking Steam after a registrar run.
7. **The reliable subchannel protocol**, specifically the fragmentation + ack dance. This is the highest-risk area because it's the least-documented. Plan to do wire captures of real SRCDS signon sequences as reference during implementation.
8. **`userinfo` string table** needs one entry for the local player slot (slot 0). Can be a stub `CPlayerInfo` blob. Verify the minimum acceptable payload.

### 9e. Phased implementation approach

Phase 0 — **signon feasibility spike** (no caching, no production integration):

- Hard-code a single fake signon sequence behind a `[proxy].signon_spike = true` flag.
- Test against a fresh GMod client connecting to the proxy (not to any real backend).
- Success criteria: client reaches FULL, `retry` fires, proxy shows up in Steam → View → Servers → History.
- Failure criteria: any of assumptions 1-7 wrong. Log extensively, capture PCAPs, iterate.
- If the spike fails fundamentally (e.g. reliable subchannel is too hard to reproduce without also implementing inbound fragment reassembly), **abandon and fall back to option 9a.1 — asymmetric `S2C_CHALLENGE` SteamID rewrite**.

Phase 1 — **production integration**:

- Wire the registrar into the real proxy's connect flow.
- Add the `registered_ips` persistent cache.
- Add config flag + metrics (`registrar_sessions_total{result=ok|timeout|client_error}`, `registrar_duration_seconds`).
- TUI panel: list in-flight registrar sessions with their signon state.

Phase 2 — **polish**:

- Add graceful fallback: if the registrar session fails midway (timeout, client disconnect, unknown message), fall back to the normal slow path forwarding so the client still gets into the right backend — they just don't get the Recently Played entry this time.
- Periodic cache cleanup (expire entries older than 30 days).
- Metrics dashboard for registrar success rate.

### 9f. Open questions

- **SteamID extraction during registrar**: the client sends its auth ticket in `C2S_CONNECT`. We already parse it via `extract_steam_id_64_from_packet` ([packet.rs:373-376](src/protocol/packet.rs#L373-L376)). Use this to populate `known-players map` before issuing `retry`, so the subsequent handshake takes the fast path with a correct routing decision.
- **Should the registrar cache be per-IP or per-SteamID?** Per-SteamID is more correct (the same Steam user may connect from different IPs) but the proxy doesn't know the SteamID until `C2S_CONNECT` is received, so the initial decision in `A2S_GETCHALLENGE` has to be IP-based. Solution: maintain both, key lookups on IP first, fall back to SteamID if the IP is fresh.
- **What if the client is in the middle of a registrar session when the registrar times out?** Send the client a `NET_StringCmd("disconnect")` to cleanly tear down, then fall back to normal forwarding on their next `A2S_GETCHALLENGE`.
- **Backend identity leak**: during the registrar, the proxy impersonates a GMod server with `"sandbox"` gamemode on `"gm_construct"`. If the user's real backend is running DarkRP on a custom map, this is visible. Mitigation: use the first available backend's actual map + gamemode (read from server list state).

### 9g. Fallback if Phase 0 fails

Still on the table as option 9a.1: **asymmetric `S2C_CHALLENGE` SteamID rewrite**. When forwarding the backend's `S2C_CHALLENGE` to the client, rewrite the `server_steam_id` field to the proxy's SteamID. The client then connects to the backend with the proxy's SteamID baked into the Recently Played entry it writes on reaching FULL against the real backend.

Problem: the client generates an auth ticket bound to the proxy's SteamID, but the backend's Steamworks GameServer validates against its own SteamID → ticket rejected. Would require the proxy to swap the `server_steam_id` field in `S2C_CHALLENGE` on the way to the client *and* swap the ticket's server binding on the way back to the backend. The ticket is cryptographically bound to the server identity, so swapping is not possible without access to Steam session keys — which the proxy does not have.

**Conclusion**: 9a.1 is not viable either. If the Phase 0 spike fails, the feature is dead. Fall back to just documenting it as "not feasible" in the README.

### 9b. Historical context (original research assumed Recently Played fired on `S2C_CONNECTION`)

Before the empirical test the open question was: "at what point in the above flow does the Steam client library write the server to Recently Played?"

Candidates considered, in order of optimism:

- **On `S2C_CHALLENGE` receipt**: ruled out a priori — otherwise browsing the server list would populate Recently Played.
- **On `S2C_CONNECTION` receipt**: the hoped-for case. **Ruled out by the test.**
- **On signon state reaching `SIGNONSTATE_CONNECTED` (3) or `SIGNONSTATE_NEW` (4)**: **ruled out by the test** — client disconnected during workshop download (which happens during signon progression) and no entry was written.
- **Only on successful full join with received game data** (`SIGNONSTATE_FULL` (6) or close to it): **confirmed by the test** — spawn-in was required.

The closed-source `steamclient` library evidently hooks into the engine at a very late signon stage, or on the first successful tick of gameplay, to write the entry.

### 10. How to test this without implementing the full plan

The spike's goal: answer "does `S2C_CHALLENGE` → `C2S_CONNECT` → `S2C_CONNECTION` → retry cause the proxy to appear in Recently Played?" with the minimum possible code.

#### Option 1 — In-place spike in the proxy (recommended)

Fastest path to an answer. Temporarily modify [proxy/handlers.rs](src/proxy/handlers.rs) behind a `[proxy].spike_preauth = true` config flag:

1. Add the `PendingPreAuth` dashmap (bare minimum — just `HashMap<IpAddr, (i32, Instant)>`).
2. In the `A2S_GETCHALLENGE` branch, if the spike flag is set **and** the client IP is not in a "spike_done" set: call `build_s2c_challenge` with the proxy's SteamID and respond directly. Do **not** forward to the backend. Record the server_challenge.
3. In the `C2S_CONNECT` unknown-source branch, if the spike flag is set and there's a pending pre-auth entry: verify the challenge, send `build_s2c_connection()` (5 bytes), then send the redirect packet under test (try options C → B → A). Mark the IP as "spike_done" so the next `A2S_GETCHALLENGE` takes the normal path and actually connects.
4. Connect from a fresh client. Watch:
   - Client logs: does it say "Connected to server" before retrying? Does `retry` actually fire?
   - TUI: does the connection eventually complete via the normal path?
   - After disconnecting from the game: **check Steam → View → Servers → History**. If the proxy appears there with the proxy's hostname, the plan works.
5. Revert the spike code.

This lets us test all three redirect mechanisms (A/B/C from section 7) by swapping one function call, without touching the session/relay code at all.

**What to instrument during the spike**:

- Log every packet type sent and received in the pre-auth phase.
- Log the time between `S2C_CONNECTION` send and the client's next packet.
- Capture a PCAP (`tcpdump -i any -w /tmp/spike.pcap udp port 27015`) for offline analysis — lets us see exactly what the client sends in response, including whether it enters signon state progression or disconnects immediately.
- Tail `client.log` / `console.log` on the client side (launch GMod with `-condebug`) to see what the engine thinks happened.

#### Option 2 — Standalone minimal server binary

Write a ~150-line Rust program that binds one UDP socket, uses the steamworks crate to log on as a game server with a test GSLT, and implements only the four packets above. No routing, no sessions, no backend. Connect from GMod, observe Recently Played.

Pros: zero risk of breaking the real proxy. Easier to iterate on packet formats.
Cons: duplicates steamworks init code from [steam_auth.rs](src/steam_auth.rs), requires a separate GSLT.

Use this as a fallback if the in-place spike is too entangled.

#### Option 3 — Packet replay with `scapy`/`netcat`

Not viable: the auth ticket in `C2S_CONNECT` is cryptographically bound to the client's Steam session and can't be replayed from a script. Any test has to involve a real GMod client.

#### Test matrix

Run the spike against each redirect mechanism and record:

| Mechanism | Client accepts `S2C_CONNECTION`? | `retry` fires? | Proxy in Recently Played? | UX |
| --- | --- | --- | --- | --- |
| C — channel `StringCmd("retry")` | ? | ? | ? | best if it works |
| B — `'B'` then `'9'` with reason | ? | N/A (manual reconnect) | ? | user sees popup |
| A — `'9'` only (no `'B'`) | — | — | ? | baseline: does rejection alone suffice? |

Also record: does the client complete the second handshake (to the backend) successfully after the bounce? This is the other failure mode — bouncing correctly but somehow poisoning the client's next connect attempt.

#### Decision point

- **If C works**: proceed with full implementation using channel `retry` packet. Clean UX, no user-visible interruption.
- **If only B works**: proceed, but add UI messaging so players understand the "retry" popup. Still usable.
- **If only A works**: reconsider — a rejection alone with Recently Played would be the ideal outcome, but it also means any rejected connection (bad password, full server) would appear in Recently Played, which is weird. Still usable but less clean.
- **If none work**: the plan is dead. Fall back to the `S2C_CHALLENGE` SteamID rewrite approach from earlier research.

---

## 11. Deep research: minimal fake SRCDS signon (supersedes sections 7-10)

This section supersedes the "three cheap bounces" approach of section 7. Every claim here is derived from reading the Source 2013 / 2018 bitbuf engine sources and cross-checking against existing community projects. File references are in the `lua9520/source-engine-2018-hl2_src` mirror unless otherwise noted.

### 11.1. Corrected signon state values

The earlier draft used wrong numeric values. Authoritative from `common/protocol.h`:

```text
SIGNONSTATE_NONE         0
SIGNONSTATE_CHALLENGE    1   // OOB phase (A2S_GETCHALLENGE → S2C_CONNECTION)
SIGNONSTATE_CONNECTED    2   // netchannel established; awaiting svc_ServerInfo
SIGNONSTATE_NEW          3   // got serverinfo + string tables
SIGNONSTATE_PRESPAWN     4   // received signon buffer
SIGNONSTATE_SPAWN        5   // ready for entity packets
SIGNONSTATE_FULL         6   // received first non-delta PacketEntities
SIGNONSTATE_CHANGELEVEL  7
```

Section 6's "state 2" (post-`S2C_CONNECTION`) is correctly CONNECTED. Everything below sits in CONNECTED → FULL.

### 11.2. Canonical server-side signon flow

On real SRCDS, the flow between CONNECTED and FULL is driven by `CBaseClient::SetSignonState` in `engine/baseclient.cpp`, which calls into `CGameClient::SendSignonData` in `engine/sv_client.cpp`.

The outgoing packets, in order, are:

**At CONNECTED → NEW (server reliable block 1):**

1. `svc_Print` (optional; developer string, skippable)
2. `svc_ServerInfo` — protocol, server count, map, gamedir, tickinterval, max clients, etc.
3. `NET_Tick` — current server tick
4. string table **baselines** (all mandatory tables written out via `CNetworkStringTableContainer::WriteBaselines`)
5. `NET_SetConVar` — replicated cvars (skippable on "loopback")
6. `NET_SignonState(SIGNONSTATE_NEW, spawnCount)`

**At NEW → PRESPAWN (server reliable block 2):**

1. `svc_ClassInfo(createOnClient=true, num_classes=N)` — tells the client to use its own local class registry
2. The pre-built `sv.m_Signon` buffer, which contains:
   - `svc_VoiceInit` (codec name + quality)
   - `svc_GameEventList` (can be empty)
3. `NET_SignonState(SIGNONSTATE_PRESPAWN, spawnCount)`

**At PRESPAWN → SPAWN (server reliable block 3):**

1. Empty baseline snapshot created via `framesnapshotmanager->CreateEmptySnapshot`
2. `NET_Tick`
3. `NET_SignonState(SIGNONSTATE_SPAWN, spawnCount)`

**At SPAWN → FULL (unreliable channel):**

1. One `svc_PacketEntities(is_delta=false, updated_entries=0, max_entries=0, update_baseline=false)`

The client self-promotes to `SIGNONSTATE_FULL` on receiving the empty PacketEntities above. The server sets its own internal state to FULL inside `CGameClient::ActivatePlayer` — there is no "you are FULL now" network message.

### 11.3. Protocol shortcuts that make this tractable

These are the observations that collapse "implement a real Source server" into "implement 1500-2500 lines of Rust":

- **No `svc_SendTable` needed.** `sv_sendtables` is `FCVAR_DEVELOPMENTONLY` and defaults to 0. Vanilla SRCDS never sends datatables to clients; it always uses `svc_ClassInfo(createOnClient=true)` and the client builds its own. The 6-byte `svc_ClassInfo` replaces what would otherwise be dozens of kilobytes of SendTable data.

- **Empty string tables are accepted.** `ProcessCreateStringTable` on the client validates bit-length consistency but does not require any entries. Create all mandatory tables (`downloadables, modelprecache, genericprecache, soundprecache, decalprecache, instancebaseline, lightstyles, userinfo, server_query_info, ParticleEffectNames, EffectDispatch, VguiScreen, Materials, InfoPanel, Scenes, DynamicModels, GModNetworkStrings`) with zero entries.

- **Empty `downloadables` skips the workshop phase.** GMod's workshop addons go into `downloadables`. Zero entries → nothing to download → the multi-minute workshop step collapses to zero.

- **Empty `svc_GameEventList` is valid.** Lua code doesn't reference engine game events directly. Just write zero events and zero bits.

- **Empty `svc_PacketEntities` is valid.** `is_delta=false, updated_entries=0, max_entries=0` is enough to trigger FULL. No entity baselines needed.

- **Class count doesn't need to be exact.** `m_nMaxClasses` in `svc_ServerInfo` and `num_classes` in `svc_ClassInfo` are used to compute `nServerClassBits = log2(n)+1` for later PacketEntities parsing — but since we never send any real entities, the field is effectively cosmetic. Pass a plausible value (~275 for GMod).

- **`userinfo` may need one stub entry** for the local player slot (slot 0). Verify during Phase 0 whether zero entries is also accepted.

### 11.4. Hard requirements (do not skip)

- **`m_szGameDir` must equal `"garrysmod"`.** `CBaseClientState::ProcessServerInfo` explicitly rejects gamedir mismatch.
- **`m_szMapName` must be a resolvable name.** Use `"gm_construct"` — guaranteed to be present on every GMod install.
- **`m_szGamemode`** (GMod extension to `svc_ServerInfo`) must be set and resolvable. Use `"sandbox"`.
- **`m_fTickInterval` must be in range `[0.001, 0.1]`.** Use `0.015` (66 tick).
- **Spawn count must be consistent** across `svc_ServerInfo.server_count` and all `NET_SignonState` messages in the same session. Pick a random i32 at session start and reuse.
- **Reliable messages must be delivered in order via Source's subchannel protocol.** Out-of-order reliable data is discarded. See 11.5.

### 11.5. Reliable subchannel protocol (the hard part)

Source's netchannel uses 8 reliable subchannels, each carrying one in-flight reliable message at a time. Messages larger than ~1024 bytes are fragmented. Acks are piggybacked on normal datagrams via the subchannel-state bitmask in the channel packet header. Implementing this from scratch is the single largest risk in the plan.

Relevant code: `engine/net_chan.cpp` — `CNetChan::ProcessPacketHeader`, `CNetChan::SendSubChannelData`, `CNetChan::ReadSubChannelData`, `CNetChan::SendDatagram`.

The proxy's existing [packet.rs](src/protocol/packet.rs) only parses channel packet headers for flag-sniffing; it does not track subchannel state. The registrar will need a new `protocol/netchan.rs` module that implements the subchannel state machine in both directions.

Risk mitigation: start by running a PCAP capture of a real GMod client connecting to a fresh `gm_construct` GMod SRCDS and use that as the ground-truth byte stream to match. Any bit off from SRCDS and the client will silently drop the packet.

### 11.6. Does `retry` work from FULL?

Yes, per the engine source. `NET_StringCmd("retry")` sent as a reliable channel message is processed by the client's `Cmd_Exec`, which calls `CL_Retry_f` → `Cbuf_AddText("disconnect; connect <last_addr>")`. From FULL this is a clean teardown + reconnect: the netchannel is torn down, the address is re-resolved to the proxy, a fresh `A2S_GETCHALLENGE` is sent with a new auth ticket bound to whatever SteamID the proxy advertises in the next `S2C_CHALLENGE`.

### 11.7. Prior art

- **`Gbps/se-rust-client`** — Rust Source-engine client (CS:GO era). Implements CHALLENGE → CONNECTED → NEW → PRESPAWN. Useful reference for bitbuf writers and OOB packets. Got stuck at SendTable CRC (we skip that entirely).
- **`Leystryku/leysourceengineclient`** — C++ Source client targeting Orange-Box era including GMod. Confirmed to reach signon against real GMod servers. Hard-codes the SendTable CRC extracted from game.dll (issue #7). Useful reference for which net messages are strictly required.
- **`McSimp/gm_nethook`** — GMod server-side module that exposes net messages to Lua. Contains a Lua-visible definition of `SVC_ServerInfo` with GMod's `m_szLoadingURL` and `m_szGamemode` extensions. **Authoritative reference for the GMod-specific field layout.**
- **`lua9520/source-engine-2018-hl2_src`** — leaked engine source for Source 2018. Structurally identical to Source 2013 / GMod for the bitbuf protocol path.
- **`ValveSoftware/source-sdk-2013`** — official but incomplete.

No public project has ever implemented "minimal fake SRCDS that gets a client to FULL" — this would be novel work.

### 11.8. Code estimate

| Component | Estimate |
| --- | --- |
| `protocol/bitbuf.rs` — bit-level writer/reader with tests | ~300 lines |
| `protocol/netchan.rs` — reliable subchannel state machine, fragmentation, acks | ~800-1500 lines |
| `protocol/svc.rs` — all required `svc_*` / `NET_*` message writers | ~400 lines |
| `registrar.rs` — per-client signon state machine orchestration | ~300 lines |
| `proxy/handlers.rs` integration + cache lookups + config flag | ~100 lines |
| **Total new code** | **~1900-2600 lines** |

The netchannel layer is the dominant cost and risk. Everything else is mechanical once bitbuf is working.

### 11.9. Cheaper pre-spike worth trying first

Before committing to the full netchannel implementation, try this shortcut: **drive the signon state purely via explicit `NET_SignonState` messages, skipping the normal prerequisite data.**

Send (in order, all reliable):

1. `svc_ServerInfo` (minimum viable fields)
2. `NET_SignonState(NEW, spawnCount)`
3. A handful of empty `svc_CreateStringTable` messages
4. `svc_ClassInfo(createOnClient=true)`
5. Empty `svc_GameEventList`
6. `NET_SignonState(PRESPAWN, spawnCount)`
7. `NET_SignonState(SPAWN, spawnCount)`
8. Empty `svc_PacketEntities(is_delta=false)` (unreliable)
9. `NET_SignonState(FULL, spawnCount)` — force the final transition
10. `NET_StringCmd("retry")`

`CBaseClientState::SetSignonState` is permissive: it accepts any server-driven monotonic state transition as long as the spawn count matches. If this works, the reliable-subchannel work is still needed (all the messages above are reliable) but much of the signon data orchestration collapses to a single canned buffer. Worth trying first.

If **this** shortcut also fails, escalate to the full canonical flow from 11.2.

---

## 12. Task order and implementation phases

This is the authoritative task-by-task playbook. Each phase has a clear go/no-go decision point that can kill the plan cheaply before committing to expensive work. Do NOT skip Phase 0 — it's the single biggest de-risking step.

### 12.0. Honest confidence assessment

Before spending any implementation time, acknowledge what we actually know:

- **High confidence**: OOB handshake (already works on reject paths), `NET_StringCmd("retry")` from established channels (proven by transfer engine), empty `downloadables` skipping workshop (how vanilla servers work today), svc_* wire formats (pulled from engine source).
- **Medium confidence**: empty string tables accepted, `svc_ClassInfo(createOnClient=true)` alive on GMod protocol 24, empty `svc_PacketEntities` triggering FULL.
- **Low confidence (the real risks)**:
  - **Steam writes Recently Played on a brief FULL visit.** Empirical test proved FULL is *necessary*, not that any visit to FULL is *sufficient*. Steam may require N game ticks or a specific late callback.
  - **Reliable subchannel protocol**. Source's `CNetChan::SendSubChannelData` is dense, undocumented, and bit-packed. One wrong bit and the client silently drops everything.
  - **GMod-specific signon extensions**. Facepunch may have added required messages we don't know about.
  - **Cheap pre-spike (11.9) working**. Educated guess; client may refuse state transitions without prerequisite data.

Rough probabilities:

- ~30% the cheap pre-spike works end-to-end (~1 week).
- ~50% the full canonical flow works (~4-6 weeks).
- ~20% the plan fails because Steam's Recently Played trigger requires more than a brief FULL visit.

### 12.1. Phase 0 — de-risking (do these BEFORE writing any protocol code)

**Task 0.1 — Wire capture of real signon.** Set up tcpdump/Wireshark on a machine that runs a real GMod dedicated server with `-game garrysmod +map gm_construct`. Connect a fresh GMod client from a second machine. Capture the full OOB + signon + first gameplay tick sequence. Annotate the reliable subchannel packets. **Deliverable**: a reference PCAP to match byte-for-byte during implementation. Without this, Phase 3's netchannel work is flying blind.

**Task 0.2 — Recently Played trigger verification.** Modify a real GMod server (not the proxy) to kick the client with `BroadcastLua("RunConsoleCommand('retry')")` (or `player:Kick()`) **immediately** on `GM:PlayerInitialSpawn`. Time between client reaching FULL and being kicked should be <100ms. Connect, get kicked, check Steam → Servers → History. If the entry appears, a brief FULL visit is sufficient and the plan is alive. **If the entry does NOT appear, the whole plan is dead — abort and go to fallback 9g.** This test needs zero proxy code.

**Task 0.3 — GMod `svc_ServerInfo` field order verification.** Using the PCAP from 0.1, manually decode `svc_ServerInfo` to confirm the GMod field extensions (`m_szLoadingURL`, `m_szGamemode`) exist at the expected offsets on protocol 24. If they're different, adjust section 11.4.

**Phase 0 exit criteria**: Task 0.2 passes (Recently Played written on brief FULL visit). If not, abort the plan entirely.

### 12.2. Phase 1 — foundation

**Task 1.1 — Bitbuf writer.** New file `server-proxy/src/protocol/bitbuf.rs`. Implement `BitWriter` with `write_ubit_long(bits, value)`, `write_string`, `write_float`, `write_char`, `write_short`, `write_long`, `write_one_bit`. Source's bit-packing is little-endian within bytes, LSB-first. Unit-test against known-good bit sequences decoded from Task 0.1's PCAP. **~300 lines.** No dependencies on other new code; can be merged standalone.

**Task 1.2 — BitReader.** Same file. Needed for parsing client replies. Property-tested round-trips with the writer.

**Task 1.3 — svc_* message writers.** New file `server-proxy/src/protocol/svc.rs`. Implement writers for: `svc_ServerInfo`, `svc_ClassInfo`, `svc_CreateStringTable`, `svc_VoiceInit`, `svc_GameEventList`, `svc_PacketEntities`, `NET_Tick`, `NET_SignonState`, `NET_StringCmd`, `NET_SetConVar`. Each is a small function that takes a `BitWriter` and writes one message. Unit-test each against known byte sequences from the Phase 0 PCAP. **~400 lines.**

### 12.3. Phase 2 — minimal spike (the cheap path from 11.9)

**Task 2.1 — Spike config flag.** Add `[proxy].signon_spike = true` to [server-proxy/src/config.rs](server-proxy/src/config.rs). Off by default.

**Task 2.2 — Minimal reliable sender.** In [proxy/handlers.rs](src/proxy/handlers.rs), behind the spike flag, build ONE hardcoded channel packet with the "force signon" sequence from section 11.9: `svc_ServerInfo` + `NET_SignonState(NEW, SPAWN, FULL)` + `NET_StringCmd("retry")`. Use `out_seq=1, in_ack=0, flags=0`. Do not implement full subchannel tracking yet — just build one datagram and send it.

**Task 2.3 — Spike test.** Run the spike flag, connect from a GMod client, capture a PCAP, check Recently Played after.

- **Success**: client shows signon progression in console, `retry` fires, proxy appears in Recently Played → skip most of Phase 3, go straight to Phase 4 integration.
- **Partial**: client enters signon but hangs → move to Phase 3 full netchannel.
- **Failure**: client drops the packet entirely → debug bit-level issues in bitbuf/svc writers first, then move to Phase 3.

**Phase 2 exit criteria**: decision point — cheap shortcut works (skip Phase 3), cheap shortcut partially works (Phase 3 needed), or protocol is wrong (fix bitbuf/svc first).

### 12.4. Phase 3 — full netchannel (only if Phase 2 shortcut fails)

**Task 3.1 — Reliable subchannel reader.** New file `server-proxy/src/protocol/netchan.rs`. Parse incoming channel packets: extract subchannel state bits, track per-subchannel message reassembly, deliver complete reliable messages to a consumer. Match against Phase 0 PCAP byte-for-byte. **~400-700 lines.** Highest-risk task — budget generously.

**Task 3.2 — Reliable subchannel writer.** Same file. Buffer outgoing reliable messages, fragment into subchannel slots, honor client acks, retransmit on ack timeout. **~400-800 lines.**

**Task 3.3 — Integration test against real SRCDS.** Write a standalone binary (`server-proxy/src/bin/netchan_test.rs`) that uses the new netchan module as a *client* connecting to a real GMod server. Verify it can complete the full signon and receive the first gameplay tick. This validates the netchannel in a known-good scenario before we flip the roles. **Optional but strongly recommended** — without it, subchannel bugs will be nearly impossible to attribute.

**Phase 3 exit criteria**: netchannel passes round-trip test against real SRCDS. If not after a reasonable attempt, abort and fall back to documenting as not feasible.

### 12.5. Phase 4 — registrar

**Task 4.1 — Signon state machine.** New file `server-proxy/src/registrar.rs`. Per-client `RegistrarSession` that drives the canonical flow from 11.2: CONNECTED → NEW → PRESPAWN → SPAWN → FULL → retry. 10-15s timeout. Owns a netchannel instance per client.

**Task 4.2 — Persistent cache.** Extend [src/routing.rs](src/routing.rs) with `registered_ips: DashMap<IpAddr, Instant>`. Persist via sled (check if already a dependency) to `data/registered_ips.db`. 30-day TTL, periodic cleanup task.

**Task 4.3 — Proxy integration.** In [proxy/handlers.rs](src/proxy/handlers.rs) new-connection handler:

- Check `registered_ips.contains(ip)` first.
- If yes → existing slow path (forward to backend).
- If no → spawn `RegistrarSession`, handle the full ceremony, on FULL mark the IP registered and send `retry`.
- On registrar failure → fall back to slow path forwarding so the client still gets into a backend.

**Task 4.4 — Config flag.** `[proxy].recently_played_registrar = true/false`. Off by default until confident in production.

**Task 4.5 — Metrics.** `registrar_sessions_total{result="ok|timeout|client_error|steam_id_extraction_failed"}`, `registrar_duration_seconds`, `registered_ips_count`.

### 12.6. Phase 5 — unrelated TUI tasks (independent, can be done any time)

**Task 5.1 — Show proxy SteamID in TUI.** Wire `steam_auth.steam_id()` into the TUI state and render in a header panel. **~50 lines.** Completely independent of the registrar work; can be done in parallel or as a warm-up.

**Task 5.2 — IP→SteamID mappings panel.** ~~Already implemented~~ — the Mappings panel uses `known_players_snapshot()` showing session/cached entries with TTL.

### 12.7. Phase 6 — polish

**Task 6.1 — Backend identity matching.** Instead of hardcoding `gm_construct` + `sandbox`, read the map/gamemode from the first available backend's current state so the registrar impersonation matches the user's real servers.

**Task 6.2 — Graceful fallback on timeout.** If registrar hangs mid-signon, fall back to forwarding the client's current packets to a real backend so they still get into the game (just without the Recently Played entry this run).

**Task 6.3 — README update.** Mark the task in [README.md:95](../README.md#L95) as done or abandoned depending on phase outcomes.

### 12.8. Critical decision points summary

1. **After Task 0.2**: does Steam write Recently Played on a brief FULL visit? **If no → abort, document, move on.**
2. **After Task 2.3**: does the cheap shortcut work? **If yes → skip Phase 3 entirely (save ~2 weeks).**
3. **After Task 3.3**: is the full netchannel working against real SRCDS? **If no after a reasonable attempt → abort, fall back to documenting as not feasible.**

### 12.9. Rough effort budget

| Phase | Effort | Can abort after |
| --- | --- | --- |
| Phase 0 | ~1 day | cheapest kill signal |
| Phase 1 | ~3-5 days | bitbuf reusable for other proxy work |
| Phase 2 | ~2-3 days | cheap shortcut decision point |
| Phase 3 | ~1-3 weeks | hardest and riskiest |
| Phase 4 | ~3-5 days | mechanical integration |
| Phase 5 | ~1 day | independent; do anytime |
| Phase 6 | ~2-3 days | polish |

**Total**: ~1 week optimistic (shortcut works), ~4-6 weeks pessimistic (full netchannel needed). Phase 0 alone gives a go/no-go signal in a day.

**Strong recommendation**: do Phase 0 first. It's cheap and decisive. Do NOT write any protocol code until Task 0.2 confirms the Recently Played trigger actually fires on a brief FULL visit.
