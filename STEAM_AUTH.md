# Transfer via Client Retry

The proxy transfers players between backends by injecting `retry` — a clean
client reconnect that generates a fresh Steam auth ticket. Since `retry` is
**not** on GMod's [Blocked ConCommands](https://wiki.facepunch.com/gmod/Blocked_ConCommands)
list, the client performs a full disconnect → reconnect cycle against the proxy.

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

## Why Fresh Tickets Are Necessary

Steam auth tickets are single-use. Once `BeginAuthSession()` is called on
backend A, replaying the same ticket on backend B fails with
`k_EAuthSessionResponseAuthTicketInvalidAlreadyUsed` (failure code 7).
The Source Engine only generates a ticket during the initial connection flow —
there is no mid-session regeneration mechanism. `retry` solves this by forcing
the client through the full connection flow again.

## Transfer Flow (Detailed)

```text
Transfer request arrives (e.g. from backend Lua via daemon)
  │
  ├─ Session transitions: Active → PendingRedirect { target }
  │    (relay.rs captures channel challenge → transitions to Transferring)
  │
  ├─ Proxy crafts NET_StringCmd("retry") channel packet using:
  │     - out_seq: raw_seq + 1 (so client accepts it)
  │     - in_ack:  last_client_seq (echo what we last saw)
  │     - challenge: channel challenge from session
  │   Sends `RETRY_COPIES` copies (`RETRY_INTERVAL` apart) to the client via proxy listener socket
  │   Sets channel.pending_retry = true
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

## Implementation

The `NET_StringCmd("retry")` packet is built in
[protocol/packet_builder.rs:154](src/protocol/packet_builder.rs#L154) —
`build_retry_command(out_seq, in_ack, challenge)`.

The transfer is triggered from [relay.rs:98-137](src/relay.rs#L98-L137) when
the relay task captures the channel challenge for a session in `PendingRedirect`
phase. The phase transition to `Transferring` and the retry sends are done
atomically under a single lock acquisition to prevent TOCTOU races.

Transfer intents (IP → target backend, with TTL) live in
[session/transfer_intent.rs](src/session/transfer_intent.rs) and are consumed
on the client's reconnect in [proxy/handlers.rs](src/proxy/handlers.rs).

### Post-injection seq/ack fixup

The injected retry packet creates a brief seq/ack mismatch between client and backend:

- **Client** saw an extra packet from "the server" (our injected one), so its
  ACK will be +1 higher than what the backend expects.
- **Backend** never sent that packet, so it expects the client's ACK to
  match what *it* actually sent.

Until the client disconnects (which happens immediately — `retry` triggers
`Disconnect()`), the proxy patches packets in both directions:

| Direction | Field | Fix |
| --------- | ----- | --- |
| Client → Backend | client's ACK (bytes 4-7) | Decrement by 1 |
| Backend → Client | backend's SEQ (bytes 0-3) | Increment by 1 |

`channel.pending_retry` is set when the retry packet is sent and cleared when
the session is torn down. The fixup applies only to the handful of packets
in flight during this window.
