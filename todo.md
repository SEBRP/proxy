# sv-proxy — TODO

60 tests (36 unit + 24 integration), zero warnings.

---

## Done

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

- offline rejection
  - Logs:
    21:11:13 WARN  Rejecting connection from 46.165.179.90:55436 — all servers offline
    21:11:13 DEBUG Issued offline challenge -641392039 to 46.165.179.90:55436
  - client shows
    "Server has not updated to the most recent version."
  - there was no value defined for the offline message in the config
  - looks like the client didnt accept the server challenge and therefore didnt even try to send the C2S Connect where he would have received the offline message.
  - fix the challenge creation, also why couldnt the challenge be hardcoded / always the same?

- client transfer
  - in work, check challenge problems
2026-03-17 21:48:14.282  INFO Transfer 46.165.179.90:64436 → hive-2 (136.243.171.222:27050)
2026-03-17 21:48:14.282 DEBUG Snapshot: backend_seq=531, client_seq=397
2026-03-17 21:48:14.309 DEBUG [w1] Dropping packet from 46.165.179.90:64436 during transfer (CHAN(seq=398, ack=529, flags=CHAL, 52 bytes))
2026-03-17 21:48:14.361 DEBUG [w1] Dropping packet from 46.165.179.90:64436 during transfer (CHAN(seq=400, ack=531, flags=CHOKE|CHAL, 56 bytes))
2026-03-17 21:48:14.383  INFO Sent signon reset to 46.165.179.90:64436 (seq=532, 3x)
2026-03-17 21:48:14.383 DEBUG Transfer handshake: payload len=292, payload[0..16]=18 00 00 00 03 00 00 00 C2 8D 65 9A 59 17 52 04, client_challenge=0x04521759 (72488793)
2026-03-17 21:48:14.383 DEBUG A2S_GETCHALLENGE raw (17 bytes): FF FF FF FF 71 63 6F 6E 6E 65 63 74 00 59 17 52 04
2026-03-17 21:48:14.384 DEBUG Sent challenge request to 136.243.171.222:27050
2026-03-17 21:48:14.398 DEBUG S2C_CHALLENGE raw (39 bytes): FF FF FF FF 41 33 49 4F 5A C0 A2 97 AC 63 6F 6E 6E 03 00 00 00 00 00 16 20 79 F3 F5 BF 40 01 01 30 30 30 30 30 30 00
2026-03-17 21:48:14.398 DEBUG Received server_challenge=0x5A4F4933 (1515145523) from 136.243.171.222:27050
2026-03-17 21:48:14.398 DEBUG C2S_CONNECT raw (297 bytes): FF FF FF FF 6B 18 00 00 00 03 00 00 00 33 49 4F 5A 59 17 52 04 E7 CD B0
2026-03-17 21:48:14.398 DEBUG Sent connect packet to 136.243.171.222:27050
2026-03-17 21:48:14.418 DEBUG [w1] Dropping packet from 46.165.179.90:64436 during transfer (CHAN(seq=401, ack=531, flags=CHAL, 52 bytes))
2026-03-17 21:48:14.460  INFO Handshake acceptance: received OOB:S2C_REJECT(0x39, 42 bytes) from 136.243.171.222:27050
2026-03-17 21:48:14.460 DEBUG S2C_REJECT raw (42 bytes): FF FF FF FF 39 59 17 52 04 23 47 61 6D 65 55 49 5F 53 65 72 76 65 72 52 65 6A 65 63 74 42 61 64 43 68 61 6C 6C 65 6E 67 65 00
2026-03-17 21:48:14.460 ERROR OOB handshake failed: Error during connection acceptance: Backend rejected connection: YR#GameUI_ServerRejectBadChallenge. Disconnecting client.
2026-03-17 21:48:14.460 ERROR Transfer 46.165.179.90:64436 → hive-2 failed: Transfer failed: OOB handshake with new backend: Error during connection acceptance: Backend rejected connection: YR#GameUI_ServerRejectBadChallenge
2026-03-17 21:48:48.332 DEBUG Dropping unknown packet from 46.165.179.90:64436 (len=52, first_byte=0x7B)

- show proxy in server list
  - ranking needs to be optimized
  - show current player count for network capped at like 80 or so?

---

## Open

- check again if transfer is working, if not provide the logs here for debugging purposes

### Production

- [x] **Offline Server Routing** — Only send an player to an online player or sent an disconnect package
- [x] **Added more transfer diagnostics** — More Debug Output for the challenge
- [x] **Test against real SRCDS** — Validate auth ticket replay with a Steam-authenticated server (`BeginAuthSession()`). The #1 open risk. -> worked first try, there was a small issue with players timing out bc of new flags but they have been added.
- [x] ~~Fuzz protocol parsing~~ — Hardened directly; all parsing uses bounds-checked access with edge-case tests.
- [x] **Load test metrics** — Added `packet_relay_seconds` (per-packet proxy latency, both directions), `query_relay_seconds` (A2S round-trip), `session_duration_seconds` (session lifetime), and `process_start_time_seconds` (uptime gauge). Full metrics reference table added to README.
- [x] **Code Refactoring** - Removed unused code (`build_oob_disconnect`, dead EDF constants, `get_translator`, `get_cached_connect`), centralized `MAX_PACKET_SIZE` into `protocol.rs`, added Source Engine SDK reference links for all protocol constants (flags, signon states, OOB types, net message types), cleaned imports. Split monolithic `protocol.rs` into `src/protocol/` directory (types, seq, packet, packet_builder). Converted bare constants to rich enums (`OobType`, `NetMessage`, `SignonState`, `PacketFlags`, `Packet`) with match-based dispatch everywhere. Consolidated all tests into `tests/` directory for consistency. Extracted `RateLimiter` into `src/rate_limiter.rs`, extracted health checker logic into `src/health.rs`, extracted shared backend→client relay loop into `src/relay.rs` (used by both `proxy.rs` and `transfer.rs`), deduplicated TUI/headless branches in the binary. Docker Compose deployment stack moved into `deploy/` as a separate sub-project with its own README.
- [x] **Check the Logging Infra** - Reviewed: TUI receives events instantly via in-memory buffer; file logger writes via a separate OS thread with standard write buffering. The delay is expected `BufWriter` behavior in `multi_server_common`, not a bug on our side.
- [x] **Heartbeat Logs** - Reworked health checker: state machine (Unknown → Online / Reconnecting → Offline), TUI shows colored status tags per server, retry logs at debug level (aggregated), state transitions at info, client disconnect only after `health_check_failures` consecutive fails with warn, silent if no clients connected. Moved `ServerStatus` + `ServerHealthMap` into `src/health.rs`.

### Later

- [x] **Password Injection** — Added optional `password` field to `[[server]]` config. On `C2S_CONNECT`, the proxy replaces the client's password with the backend's configured password before forwarding — both on initial connection and during transfers. New protocol functions `replace_connect_password` / `inject_connect_password` in `packet.rs`. 7 unit tests + 3 integration tests (inject, passthrough, transfer inject). If no password is configured, the client's original password passes through unmodified.
- [x] **Transfer integration test** — Added `transfer_full_oob_handshake`: exercises the full successful transfer path with a mock backend (session creation → C2S_CONNECT caching → signon reset → OOB handshake → challenge/connect/accept → post-transfer data flow in both directions → old backend cutoff verification).
