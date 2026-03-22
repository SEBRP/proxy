# sv-proxy — TODO

60 tests (36 unit + 24 integration), zero warnings.

---

## Open

- fix log scrolling, it just doesnt work
- add metric for connection time of clients, show for currently connected & mean over last day or so in grafana
- remove the simple Total Session Count, it doesnt add any value (shown in tui top & perhaps metrics?)
- make proxy also send the sv_location so the flag is shown in the server list aswell as the sv_loadingurl (https://www.porn-hub.at/sleekloadl/) so the client sees it

---

## Later

- if proxy is full / capped at max_players, send rejection with message and info to try another proxy entry if we have multiple

## Done

- [x] **Initial Implementation** — Basic proxying of client connections to backends, with health checks and a TUI dashboard.
- [x] **Transfer Implementation** — Seamless in-session transfers between backends using the retry concommand, with full OOB handshake and signon reset. The most complex part of the project, involving intricate protocol handling and edge cases.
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
