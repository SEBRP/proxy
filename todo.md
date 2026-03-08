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

### Production

- [ ] **Test against real SRCDS** — Validate auth ticket replay with a Steam-authenticated server (`BeginAuthSession()`). The #1 open risk.
- [x] ~~Fuzz protocol parsing~~ — Hardened directly; all parsing uses bounds-checked access with edge-case tests.
- [ ] **Load test** — Max sustained pps, concurrent sessions, transfers/sec. Identify DashMap contention, syscall overhead, allocation pressure.
