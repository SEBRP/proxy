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

---

## Open

- [x] **Steam Auth / Show up in Server** - Researched: Modern Source servers (GMod) register with Steam via the proprietary Steam CM protocol (TLS+protobuf), not raw UDP. Reimplementing this would require reverse-engineering the game server logon flow. The legacy `hl2master` UDP heartbeat still exists but doesn't list servers in the modern Steam browser for GMod. **Solution:** The default backend SRCDS already has Steamworks built-in — launch it with `+hostport 27015` (the proxy port) so Steam indexes `public_ip:27015`. This will make the proxy show up in the server list and players can find it. The Server can be registered to be part of the Proxys Known Servers but normally no players should be routed here (This is an administrative server). Also no Addons / anything is needed for this server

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