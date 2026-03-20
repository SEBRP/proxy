# sv-proxy — TODO

60 tests (36 unit + 24 integration), zero warnings.

---

## Open

### Transfer reliability

- **Health checker can kill mid-transfer sessions** — `disconnect_backend_clients` in `health.rs` iterates all sessions for the offline backend and disconnects them, but doesn't check the `transferring` flag. If the old backend goes offline while a player is mid-transfer to a new backend, the health checker removes the session before the transfer completes → "Session disappeared during transfer". Fix: skip sessions where `session.transferring.load(Ordering::Relaxed)` is true, same guard `expire_inactive` already uses.

- **No concurrent transfer guard** — `execute_transfer` doesn't check `is_transferring` at entry. If two transfer commands fire for the same client simultaneously, both abort the relay, both do OOB handshakes, both call `complete_transfer`. The first transfer's relay task becomes orphaned (never aborted, keeps running on old socket). Fix: bail early if `is_transferring(&client_addr)` is already true.

- **Stuck transferring state on task cancellation** — If `execute_transfer` panics or gets cancelled after `set_transferring(true)` but before reaching `complete_transfer` or the error-path `sessions.remove()`, the session stays in `transferring=true` forever. `expire_inactive` skips transferring sessions, so the session becomes immortal. Fix: add a max transfer duration (e.g. 30s), after which `expire_inactive` or a dedicated reaper cleans it up.

- **Stale auth ticket on long-lived sessions** — The cached `C2S_CONNECT` payload contains the Steam auth ticket from the original connection. Steam auth tickets have a limited lifetime. If a player has been connected for hours before a transfer, the replayed ticket may be rejected by the new backend's `BeginAuthSession()`. The proxy can't refresh it — only the client can generate a new one. This is a design limitation with no easy fix; worth monitoring in production for `S2C_REJECT` with auth-related reasons after transfers.

### Transfer Player from one Server to another

- when trying to transfer an player, these daemon logs show up
2026-03-20 17:43:50.290  INFO Transfer 46.165.141.17:62897 → gmod-dev-2 (136.243.171.222:27055)
2026-03-20 17:43:50.290 DEBUG Snapshot: backend_seq=214, client_seq=141, challenge=0x014073E3
2026-03-20 17:43:50.290 DEBUG Sent disconnect to old backend 136.243.171.222:27050
2026-03-20 17:43:50.328 DEBUG [w0] Dropping packet from 46.165.141.17:62897 during transfer (CHAN(seq=142, ack=213, flags=CHAL, 52 bytes))
2026-03-20 17:43:50.380 DEBUG [w0] Dropping packet from 46.165.141.17:62897 during transfer (CHAN(seq=143, ack=214, flags=CHAL, 52 bytes))
2026-03-20 17:43:50.392  INFO Sent signon reset to 46.165.141.17:62897 (seq=215, 3x)
2026-03-20 17:43:50.392 DEBUG Transfer handshake: payload len=292, payload[0..16]=18 00 00 00 03 00 00 00 05 18 F1 5A 5A 31 09 07, client_challenge=0x0709315A (118042970)
2026-03-20 17:43:50.392 DEBUG A2S_GETCHALLENGE raw (20 bytes): FF FF FF FF 71 5A 31 09 07 30 30 30 30 30 30 30 30 30 30 00
2026-03-20 17:43:50.392 DEBUG Sent challenge request to 136.243.171.222:27055
2026-03-20 17:43:50.437 DEBUG S2C_CHALLENGE raw (39 bytes): FF FF FF FF 41 33 49 4F 5A 76 71 A4 40 5A 31 09 07 03 00 00 00 00 00 16 58 8B D7 1D C0 40 01 01 30 30 30 30 30 30 00
2026-03-20 17:43:50.437 DEBUG Received server_challenge=0x40A47176 (1084518774) from 136.243.171.222:27055
2026-03-20 17:43:50.437 DEBUG C2S_CONNECT raw (297 bytes): FF FF FF FF 6B 18 00 00 00 03 00 00 00 76 71 A4 40 5A 31 09 07 E7 CD B0
2026-03-20 17:43:50.437 DEBUG Sent connect packet to 136.243.171.222:27055
2026-03-20 17:43:50.485  INFO Handshake acceptance: received OOB:S2C_CONNECTION(0x42, 20 bytes) from 136.243.171.222:27055
2026-03-20 17:43:50.485 DEBUG Connection accepted by 136.243.171.222:27055
2026-03-20 17:43:50.485  INFO OOB handshake with 136.243.171.222:27055 succeeded via :51654 (challenge=0x40A47176)
2026-03-20 17:43:50.485 DEBUG New SeqTranslator(out+215, in-215, chal 0x014073E3→0x40A47176)
2026-03-20 17:43:50.485  INFO Transfer complete: 46.165.141.17:62897 is now on gmod-dev-2 (136.243.171.222:27055)
2026-03-20 17:43:50.485  INFO Transfer 46.165.141.17:62897 → gmod-dev-2 completed
2026-03-20 17:43:50.485 DEBUG Relay task started for 46.165.141.17:62897 (backend 136.243.171.222:27055)
2026-03-20 17:43:50.489  WARN Challenge swap: expected 0x014073E3 at bit 72, found 0x05057791 (flags=0x20, len=52)
2026-03-20 17:43:50.546  WARN Challenge swap: expected 0x014073E3 at bit 72, found 0x05051E6E (flags=0x20, len=52)
2026-03-20 17:43:50.574 DEBUG Backend → 46.165.141.17:62897: OOB:S2C_CONNECTION(0x42, 20 bytes)
2026-03-20 17:43:50.574  WARN Challenge swap: expected 0x40A47176 at bit 72, found 0x760053B5 (flags=0x20, len=16)
2026-03-20 17:43:50.597  WARN Challenge swap: expected 0x014073E3 at bit 72, found 0x0505CB2E (flags=0x20, len=52)
2026-03-20 17:43:50.649  WARN Challenge swap: expected 0x014073E3 at bit 72, found 0x0505BA7F (flags=0x20, len=52)
2026-03-20 17:43:51.574 DEBUG Backend → 46.165.141.17:62897: OOB:S2C_CONNECTION(0x42, 20 bytes)
2026-03-20 17:43:51.574  WARN Challenge swap: expected 0x40A47176 at bit 72, found 0x760053B5 (flags=0x20, len=16)
2026-03-20 17:43:51.629  WARN Challenge swap: expected 0x014073E3 at bit 72, found 0x05055966 (flags=0x20, len=52)
2026-03-20 17:43:51.738  WARN Challenge swap: expected 0x014073E3 at bit 72, found 0x050505E4 (flags=0x20, len=52)
- for the client it only says this after looking like the client is timing out
Server connection timed out.
Lost connection to server.

---

## Done

- [x] **Rejection if no Backend Online** - If no backends are online when a client attempts to connect, the proxy immediately responds with an OOB challenge containing a custom "offline" reason code. The client shows "Server is currently offline" instead of hanging or showing a generic timeout.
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
