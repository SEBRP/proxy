# Player Transfer via Client Retry

## The Problem

Steam auth tickets are single-use. Once `BeginAuthSession()` is called on backend A, replaying the same ticket on backend B fails with `k_EAuthSessionResponseAuthTicketInvalidAlreadyUsed`. The Source Engine only generates a new ticket during the initial connection flow — there is no mid-session regeneration.

## Solution: `retry`

The proxy transfers players by injecting a `NET_StringCmd("retry")` packet. `retry` is not on GMod's [Blocked ConCommands](https://wiki.facepunch.com/gmod/Blocked_ConCommands) list, so the client performs a full `Disconnect()` → reconnect against the proxy, generating a fresh Steam auth ticket in the process.

Transfer flow:

1. Daemon sends a `TransferCommand` to the proxy
2. Proxy records the target backend as a transfer intent for this client
3. Proxy injects `NET_StringCmd("retry")` — client disconnects and reconnects to the same proxy address
4. Client reconnects → proxy finds the intent → routes to target backend with a fresh ticket
5. Target backend calls `BeginAuthSession()` with the new ticket → success

## Seq/Ack Fixup

The injected retry packet creates a brief seq/ack mismatch while the client processes the command. Until the session tears down, the proxy patches packets in both directions:

| Direction | Fix |
| --- | --- |
| Client → Backend | Decrement client's ACK by 1 |
| Backend → Client | Increment backend's SEQ by 1 |

## Implementation

- Retry packet built in [src/protocol/packet_builder.rs](src/protocol/packet_builder.rs) — `build_retry_command`
- Transfer triggered in [src/relay.rs](src/relay.rs) when the relay captures the channel challenge for a `PendingRedirect` session
- Transfer intents in [src/session/transfer_intent.rs](src/session/transfer_intent.rs), consumed on reconnect in [src/proxy/handlers.rs](src/proxy/handlers.rs)
