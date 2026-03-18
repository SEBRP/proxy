# sv-proxy — TODO

60 tests (36 unit + 24 integration), zero warnings.

---

## Open

### Transfer reliability

- **Health checker can kill mid-transfer sessions** — `disconnect_backend_clients` in `health.rs` iterates all sessions for the offline backend and disconnects them, but doesn't check the `transferring` flag. If the old backend goes offline while a player is mid-transfer to a new backend, the health checker removes the session before the transfer completes → "Session disappeared during transfer". Fix: skip sessions where `session.transferring.load(Ordering::Relaxed)` is true, same guard `expire_inactive` already uses.

- **No concurrent transfer guard** — `execute_transfer` doesn't check `is_transferring` at entry. If two transfer commands fire for the same client simultaneously, both abort the relay, both do OOB handshakes, both call `complete_transfer`. The first transfer's relay task becomes orphaned (never aborted, keeps running on old socket). Fix: bail early if `is_transferring(&client_addr)` is already true.

- **Stuck transferring state on task cancellation** — If `execute_transfer` panics or gets cancelled after `set_transferring(true)` but before reaching `complete_transfer` or the error-path `sessions.remove()`, the session stays in `transferring=true` forever. `expire_inactive` skips transferring sessions, so the session becomes immortal. Fix: add a max transfer duration (e.g. 30s), after which `expire_inactive` or a dedicated reaper cleans it up.

- **Stale auth ticket on long-lived sessions** — The cached `C2S_CONNECT` payload contains the Steam auth ticket from the original connection. Steam auth tickets have a limited lifetime. If a player has been connected for hours before a transfer, the replayed ticket may be rejected by the new backend's `BeginAuthSession()`. The proxy can't refresh it — only the client can generate a new one. This is a design limitation with no easy fix; worth monitoring in production for `S2C_REJECT` with auth-related reasons after transfers.

### All Backends Offline rejection

- error logs on the daemon when trying to connect without any backend server online
15:06:21 DEBUG Steam auth: outgoing 6 bytes → 46.165.146.165:38731                          │
15:06:22 DEBUG Steam handled OOB:A2S_PLAYER(0x55, 9 bytes) from 46.165.146.165:49126        │
15:06:22 DEBUG Steam auth: outgoing 9 bytes → 46.165.146.165:49126                          │
15:06:22 DEBUG Steam handled OOB:A2S_PLAYER(0x55, 9 bytes) from 46.165.146.165:49126        │
15:06:22 DEBUG Steam auth: outgoing 6 bytes → 46.165.146.165:49126                          │
15:06:22 WARN  Rejecting connection from 46.165.146.165:56782 — all servers offline         │
15:06:22 DEBUG Issued offline challenge -327948516 to 46.165.146.165:56782                  │
15:06:26 DEBUG 2 server(s) still offline                                                    │
15:06:28 WARN  Rejecting connection from 46.165.146.165:56782 — all servers offline         │
15:06:28 DEBUG Issued offline challenge -306764732 to 46.165.146.165:56782                  │
15:06:30 DEBUG Steam handled OOB:A2S_PLAYER(0x55, 9 bytes) from 5.39.47.97:54121            │
15:06:30 DEBUG Steam auth: outgoing 9 bytes → 5.39.47.97:54121                              │
15:06:30 DEBUG Steam handled OOB:A2S_PLAYER(0x55, 9 bytes) from 5.39.47.97:54121            │
15:06:30 DEBUG Steam auth: outgoing 6 bytes → 5.39.47.97:54121                              │
15:06:34 WARN  Rejecting connection from 46.165.146.165:56782 — all servers offline         │
15:06:34 DEBUG Issued offline challenge -301967894 to 46.165.146.165:56782                  │
15:06:40 WARN  Rejecting connection from 46.165.146.165:56782 — all servers offline         │
15:06:40 DEBUG Issued offline challenge -531575725 to 46.165.146.165:56782                  │
15:06:42 DEBUG 2 server(s) still offline                                                    │
15:06:46 WARN  Rejecting connection from 46.165.146.165:56782 — all servers offline         │
15:06:46 DEBUG Issued offline challenge -498385010 to 46.165.146.165:56782                  │
15:06:52 WARN  Rejecting connection from 46.165.146.165:56782 — all servers offline         │
15:06:52 DEBUG Issued offline challenge -479203265 to 46.165.146.165:56782

- error logs on the client
Connecting to 136.243.171.222:27015...
Server challenge did not have the correct challenge, ignoring.
Retrying 136.243.171.222:27015...
Server challenge did not have the correct challenge, ignoring.
Retrying 136.243.171.222:27015...
Server challenge did not have the correct challenge, ignoring.
Retrying 136.243.171.222:27015...
Server challenge did not have the correct challenge, ignoring.
Retrying 136.243.171.222:27015...
Server challenge did not have the correct challenge, ignoring.
Retrying 136.243.171.222:27015...
Server challenge did not have the correct challenge, ignoring.
Disconnected: Connection failed after 6 retries.

### Transfer Player from one Server to another

- when trying to transfer an player, these daemon logs show up
15:17:57 INFO  [w1] New client 46.165.146.165:56782 → backend hive-1 (136.243.171.222:27055)│
via :54958                                                                                  │
15:17:57 DEBUG Relay task started for 46.165.146.165:56782 (backend 136.243.171.222:27055)  │
15:17:57 DEBUG Steam handled OOB:A2S_PLAYER(0x55, 9 bytes) from 46.165.146.165:51245        │
15:17:57 DEBUG Steam auth: outgoing 6 bytes → 46.165.146.165:51245                          │
15:17:57 DEBUG Backend → 46.165.146.165:56782: OOB:S2C_CHALLENGE(0x41, 39 bytes)            │
15:17:57 DEBUG [w1] 46.165.146.165:56782 → backend: OOB:C2S_CONNECT(0x6B, 292 bytes)        │
15:17:57 DEBUG Cached connect payload for 46.165.146.165:56782 (287 bytes)                  │
15:17:57 DEBUG Injected password for 46.165.146.165:56782 → hive-1                          │
15:17:58 DEBUG Backend → 46.165.146.165:56782: OOB:S2C_CONNECTION(0x42, 20 bytes)           │
15:18:01 DEBUG Steam auth: hostname updated to "SEBRP - DEV [1/128]"                        │
15:18:22 INFO  Transfer 46.165.146.165:56782 → hive-2 (136.243.171.222:27050)               │
15:18:22 DEBUG Snapshot: backend_seq=490, client_seq=257                                    │
15:18:22 DEBUG Sent disconnect to old backend 136.243.171.222:27055                         │
15:18:22 DEBUG [w1] Dropping packet from 46.165.146.165:56782 during transfer (CHAN(seq=259,│
ack=490, flags=CHOKE|CHAL, 56 bytes))                                                       │
15:18:22 DEBUG [w1] Dropping packet from 46.165.146.165:56782 during transfer (CHAN(seq=260,ack=490, flags=CHAL, 52 bytes))                                                             │
15:18:22 INFO  Sent signon reset to 46.165.146.165:56782 (seq=491, 3x)                      │
15:18:22 DEBUG Transfer handshake: payload len=292, payload[0..16]=18 00 00 00 03 00 00 00  │
10 D0 66 E3 B9 34 66 0D, client_challenge=0x0D6634B9 (224801977)                            │
15:18:22 DEBUG A2S_GETCHALLENGE raw (17 bytes): FF FF FF FF 71 63 6F 6E 6E 65 63 74 00 B9 34│
66 0D                                                                                       │
15:18:22 DEBUG Sent challenge request to 136.243.171.222:27050                              │
15:18:22 DEBUG S2C_CHALLENGE raw (39 bytes): FF FF FF FF 41 33 49 4F 5A AE B3 F4 FF 63 6F 6E│
6E 03 00 00 00 00 00 16 04 EA 85 08 C0 40 01 01 30 30 30 30 30 30 00                        │
15:18:22 DEBUG Received server_challenge=0xFFF4B3AE (-740434) from 136.243.171.222:27050    │
15:18:22 DEBUG C2S_CONNECT raw (297 bytes): FF FF FF FF 6B 18 00 00 00 03 00 00 00 AE B3 F4 │
FF B9 34 66 0D E7 CD B0                                                                     │
15:18:22 DEBUG Sent connect packet to 136.243.171.222:27050                                 │
15:18:22 DEBUG [w1] Dropping packet from 46.165.146.165:56782 during transfer (CHAN(seq=261,│
ack=490, flags=CHAL, 52 bytes))                                                             │
15:18:22 INFO  Handshake acceptance: received OOB:S2C_CONNECTION(0x42, 20 bytes) from       │
136.243.171.222:27050                                                                       │
15:18:22 DEBUG Connection accepted by 136.243.171.222:27050                                 │
15:18:22 INFO  OOB handshake with 136.243.171.222:27050 succeeded via :55991                │
15:18:22 DEBUG New SeqTranslator(out+491, in-491)                                           │
15:18:22 INFO  Transfer complete: 46.165.146.165:56782 is now on hive-2                     │
(136.243.171.222:27050)                                                                     │
15:18:22 INFO  Transfer 46.165.146.165:56782 → hive-2 completed                             │
15:18:22 DEBUG Relay task started for 46.165.146.165:56782 (backend 136.243.171.222:27050)  │
15:18:22 DEBUG Backend → 46.165.146.165:56782: OOB:S2C_CONNECTION(0x42, 20 bytes)           │
15:18:23 DEBUG Backend → 46.165.146.165:56782: OOB:S2C_CONNECTION(0x42, 20 bytes)     ││
15:20:24 INFO  Reaping session 46.165.146.165:56782 → hive-2 (idle 61.8s, timeout 60.0s,    │
connected 146.5s)                                                                           │
15:20:24 INFO  Reaped 1 inactive session(s)                                                 │
15:20:27 DEBUG Steam auth: hostname updated to "SEBRP - DEV [0/128]"

- for the client it only says this after looking like the client is timing out
Server connection timed out.
Lost connection to server.

---

## Done

- [x] **Audit cleanup — remove unused deps** — Removed `thiserror` and `chrono` from Cargo.toml (never imported).
- [x] **Audit cleanup — remove dead code** — Removed `build_oob_reject()` (only `_with_challenge` variant used), `SessionStore::transfer()` (incomplete version that didn't swap socket/relay/translator, only used in one test), and the test that called it.
- [x] **Audit cleanup — simplify signatures** — Removed unused `_sessions` param from `spawn_steam_auth()`, removed redundant `steam_auth: Option<…>` param from `Proxy::new()` (always `None`, set via `set_steam_auth()` after construction).
- [x] **Audit cleanup — consolidate constants** — Moved `CONNECT_CHALLENGE_OFFSET` and `CONNECT_STRINGS_OFFSET` (C2S_CONNECT payload layout) into `types.rs` with a commented field map. Removed duplicate definitions from `packet_builder.rs` and `packet.rs`.
- [x] **Audit cleanup — health map stale entries** — `ServerHealthMap` now prunes entries for servers removed during config hot-reload (SIGHUP). Previously orphaned DashMap entries lingered forever.
- [x] **Fix offline rejection challenge** — `build_s2c_challenge` was missing the `S2C_MAGICVERSION` (0x5A4F4933) magic prefix that modern GMod clients require. Client showed "Server has not updated to the most recent version" instead of proceeding to `C2S_CONNECT`. Rewrote to emit the full 39-byte SRCDS-compatible `S2C_CHALLENGE` format.
- [x] **Fix transfer GameUI_ServerRejectBadChallenge** — `parse_challenge_response` was reading the magic value (0x5A4F4933) AS the server_challenge instead of skipping it and reading the actual challenge at offset 9..13. Updated to detect the magic prefix and extract the real challenge. Same root cause as the offline rejection bug.
- [x] **Offline Server Routing** — Only send an player to an online player or sent an disconnect package
- [x] **Added more transfer diagnostics** — More Debug Output for the challenge
- [x] **Test against real SRCDS** — Validate auth ticket replay with a Steam-authenticated server (`BeginAuthSession()`). The #1 open risk. -> worked first try, there was a small issue with players timing out bc of new flags but they have been added.
- [x] ~~Fuzz protocol parsing~~ — Hardened directly; all parsing uses bounds-checked access with edge-case tests.
- [x] **Load test metrics** — Added `packet_relay_seconds` (per-packet proxy latency, both directions), `query_relay_seconds` (A2S round-trip), `session_duration_seconds` (session lifetime), and `process_start_time_seconds` (uptime gauge). Full metrics reference table added to README.
- [x] **Code Refactoring** - Removed unused code (`build_oob_disconnect`, dead EDF constants, `get_translator`, `get_cached_connect`), centralized `MAX_PACKET_SIZE` into `protocol.rs`, added Source Engine SDK reference links for all protocol constants (flags, signon states, OOB types, net message types), cleaned imports. Split monolithic `protocol.rs` into `src/protocol/` directory (types, seq, packet, packet_builder). Converted bare constants to rich enums (`OobType`, `NetMessage`, `SignonState`, `PacketFlags`, `Packet`) with match-based dispatch everywhere. Consolidated all tests into `tests/` directory for consistency. Extracted `RateLimiter` into `src/rate_limiter.rs`, extracted health checker logic into `src/health.rs`, extracted shared backend→client relay loop into `src/relay.rs` (used by both `proxy.rs` and `transfer.rs`), deduplicated TUI/headless branches in the binary. Docker Compose deployment stack moved into `deploy/` as a separate sub-project with its own README.
- [x] **Check the Logging Infra** - Reviewed: TUI receives events instantly via in-memory buffer; file logger writes via a separate OS thread with standard write buffering. The delay is expected `BufWriter` behavior in `multi_server_common`, not a bug on our side.
- [x] **Heartbeat Logs** - Reworked health checker: state machine (Unknown → Online / Reconnecting → Offline), TUI shows colored status tags per server, retry logs at debug level (aggregated), state transitions at info, client disconnect only after `health_check_failures` consecutive fails with warn, silent if no clients connected. Moved `ServerStatus` + `ServerHealthMap` into `src/health.rs`.
- [x] **Password Injection** — Added optional `password` field to `[[server]]` config. On `C2S_CONNECT`, the proxy replaces the client's password with the backend's configured password before forwarding — both on initial connection and during transfers. New protocol functions `replace_connect_password` / `inject_connect_password` in `packet.rs`. 7 unit tests + 3 integration tests (inject, passthrough, transfer inject). If no password is configured, the client's original password passes through unmodified.
- [x] **Transfer integration test** — Added `transfer_full_oob_handshake`: exercises the full successful transfer path with a mock backend (session creation → C2S_CONNECT caching → signon reset → OOB handshake → challenge/connect/accept → post-transfer data flow in both directions → old backend cutoff verification).
- [x] Restructure as lib+bin crate
- [x] Fix compiler warnings (zero warnings)
- [x] Fix transfer rollback (clean disconnect on failure)
- [x] Signon reset retransmission (3× with 50ms spacing)
- [x] Pool sockets for queries and health probes
- [x] Per-IP rate limiting on session creation
- [x] Remove dead `tick_rate` config field
- [x] Code cleanup (comments explain *why*, not *what*)
- [x] Graceful shutdown (SIGTERM/SIGINT → disconnect all clients → exit)
- [x] Config hot-reload (SIGHUP swaps config; parse errors logged, old config kept)
- [x] Observability — Prometheus metrics (`metrics_bind` config) + Grafana dashboard preset
- [x] Harden protocol parsing — all functions safe on empty/short/truncated input (no panics)
- [x] Fix failing tests — Updated integration test call sites to pass `None` as `SteamAuthHandle` arg to `Proxy::new`
- [x] Fix Docker build — `steamworks-sys` places `libsteam_api.so` in its build script output dir, not `target/release/`. Builder stage now uses `find` to locate it; runtime stage copies both `libsteam_api.so` (API shim) and `steamclient.so` (Steam engine) to `/usr/local/lib/`
- [x] Steam Auth / Show up in Server — Integrated the Steamworks SDK directly via `steamworks` crate (GameSocketShare mode). The proxy registers itself with Steam's master servers — no SRCDS process needed. Hostname, map, gamemode, and max_players are all controlled by `[steam_auth]` in config.toml. Hostname supports `{players}` / `{max_players}` placeholders, updated live every 5s.
