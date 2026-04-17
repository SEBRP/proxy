# sv-proxy — Clean Rework Plan

## Goals

- **Modular**: small, focused modules with clear single responsibilities
- **Readable**: code is self-explanatory; only "why" comments where non-obvious
- **KISS**: simplest solution that works; no premature abstraction
- **DRY**: shared logic extracted; no copy-paste across modules

---

## Problems in Current Code

### 1. God Modules

- **`proxy.rs` (670 lines)**: `relay_worker` takes 11 arguments (`#[allow(clippy::too_many_arguments)]`). Handles packet classification, query responses, rejection flow, session creation, known-client forwarding, rate limiting, cleanup tasks — all in one module.
- **`session.rs` (540 lines)**: `SessionStore` has ~30 accessor methods that individually reach into `DashMap<SessionId, Session>` to read/write single atomic fields. This is essentially a "God Store" — every piece of state is accessed through thin wrappers.
- **`relay.rs` (235 lines)**: single function doing challenge capture, redirect injection, connect reporting, seq/ack fixup, disconnect handling, and panic recovery.

### 2. Duplicated Logic

- **Challenge generation**: identical nanos-xor-port-xor-client challenge computation at two places in `proxy.rs` (lines 360-366 and 387-393).
- **Disconnect notification**: building and sending disconnect packets repeated in `sv-proxy.rs` (reaper + shutdown), `relay.rs` (error + panic), and `daemon_client.rs` (backend offline).
- **Routing rule parsing**: `RoutingRuleEntry` construction from proto is duplicated in `daemon_client.rs` (lines 477-485 and 570-579).

### 3. Implicit State Machine

- Session lifecycle is tracked via scattered booleans: `channel_challenge == 0` means "handshake incomplete", `connect_reported == false` means "daemon not notified", `pending_retry == true` means "mid-transfer", `needs_redirect == true` means "routing mismatch detected".
- These flags can reach impossible combinations (e.g., `pending_retry` + `needs_redirect` both true). Every code path must check individual flags to determine "where is this session?"
- `ChannelState` is `Clone` with 8 `Arc<Atomic*>` fields, shared between relay task and proxy — but some fields are only relevant in certain phases.

### 4. Leaky Abstractions

- `SessionStore` exposes individual atomic fields via methods like `get_last_backend_seq_atomic()`, `get_needs_redirect_atomic()`, `get_redirect_target_lock()`. Callers reach through the store to manipulate internal session state directly.
- `ChannelState` is `Clone` with 8 `Arc<Atomic*>` fields, shared between relay task and proxy — but the relay task only needs a subset.

### 5. Scattered Concerns

- **Metrics**: `metrics::counter!` / `metrics::gauge!` calls are sprinkled across every module with ad-hoc string labels. No central registry of metric names.
- **Rejection flow**: the two-step challenge-then-reject protocol spans `relay_worker` (issue challenge) and a separate match arm (echo + reject). Logic is interleaved with unrelated packet handling.

### 6. Query Socket Contention

- `handle_stateless_query()` uses a single shared `query_socket` for all relay workers. When two workers forward queries simultaneously (e.g., worker A sends A2S_PLAYER, worker B sends A2S_RULES), both call `recv_from` on the same socket — whichever wakes first gets whichever response arrived, regardless of which worker sent the original query. The 2-second timeout masks this by letting the "wrong" worker time out.

### 7. Main Binary Bloat

- `sv-proxy.rs` (268 lines) contains inline reaper logic, inline disconnect-all logic, inline metrics bucket setup, and wiring that could be encapsulated.

---

## New Module Structure

```text
sv_proxy (crate)
│
├── src/
│   ├── lib.rs                        # Module declarations + re-exports
│   ├── bin/
│   │   └── sv-proxy.rs               # Minimal: parse args, build App, run
│   │
│   ├── app.rs                        # Application lifecycle (setup, run, shutdown)
│   │
│   ├── config.rs                     # Config parsing + hot reload (unchanged)
│   │
│   ├── proxy/
│   │   ├── mod.rs                    # Proxy struct + run (spawn workers + background tasks)
│   │   ├── worker.rs                 # Single relay worker: recv → classify → dispatch
│   │   ├── handlers.rs               # Packet handlers (known client, new connection, queries)
│   │   └── rejection.rs              # Challenge-based rejection protocol (offline/full)
│   │
│   ├── session/
│   │   ├── mod.rs                    # Session + SessionStore (data + insert/remove/expire)
│   │   └── transfer_intent.rs        # TransferIntent store (IP → target, with TTL)
│   │
│   ├── relay.rs                      # Backend→client relay task (slimmed down)
│   │
│   ├── transfer.rs                   # Transfer engine (retry injection) — mostly unchanged
│   │
│   ├── routing.rs                    # Routing resolution (unchanged)
│   │
│   ├── protocol/
│   │   ├── mod.rs                    # Re-exports
│   │   ├── types.rs                  # Constants, Packet/OobType enums
│   │   ├── packet.rs                 # Parsing + inspection
│   │   ├── packet_builder.rs         # Construction
│   │   └── bits.rs                   # Bit-level ops (renamed from seq.rs for clarity)
│   │
│   ├── daemon/
│   │   ├── mod.rs                    # DaemonClientHandle + spawn
│   │   ├── connection.rs             # Connect, register, subscribe loop
│   │   ├── events.rs                 # Event dispatch (ServerStatus, Transfer, etc.)
│   │   └── reporting.rs              # Client connect/disconnect reporting
│   │
│   ├── steam_auth.rs                 # Steam Game Server SDK (unchanged)
│   │
│   ├── state.rs                      # ProxyState — renamed from proxy_state.rs
│   │
│   ├── rate_limiter.rs               # Per-IP rate limiting (unchanged)
│   │
│   ├── disconnect.rs                 # Shared disconnect notification logic
│   │
│   └── tui/
│       ├── mod.rs                    # Event loop
│       ├── app.rs                    # TUI state
│       └── render.rs                 # TUI rendering
│
├── proto/
│   └── proxy.proto
│
└── grafana/
    └── dashboards/
        └── proxy.json
```

---

## Module Responsibilities

### `bin/sv-proxy.rs` — Entry Point

**Before**: 268 lines with inline reaper, shutdown, metrics setup, signal handling.
**After**: ~30 lines. Parse config path, call `app::run()`.

### `app.rs` — Application Lifecycle

Owns the full startup/shutdown sequence:

- Load config, init tracing + metrics
- Create `ProxyState`, `SessionStore`, `Proxy`
- Spawn daemon client, steam auth, session expiry task
- Run proxy (with TUI or headless)
- Graceful shutdown (disconnect all clients)

Extracts all the wiring currently scattered in `main()`. The session expiry task is simpler than the current reaper — it just calls `sessions.expire()` which checks `phase.is_expired()` per session.

### `proxy/mod.rs` — Proxy Core

**Before**: `Proxy` struct with `run()`, `relay_worker()`, `handle_known_client()`, `create_session()`, `handle_stateless_query()` — all in one 670-line file.
**After**: `Proxy` struct holds shared state. `run()` spawns workers and background tasks. Delegates to sub-modules.

### `proxy/worker.rs` — Relay Worker

Single worker loop: `recv_from` → `classify` → dispatch to handler.
No business logic here, just the dispatch table. ~50 lines.

### `proxy/handlers.rs` — Packet Handlers

Three clear handlers:

- `handle_known_client()` — forward to backend, password injection, seq/ack fixup
- `handle_new_connection()` — route, create session, forward A2S_GETCHALLENGE
- `handle_query()` — A2S_INFO (local or steam), A2S_PLAYER/RULES (steam or backend relay)

Each handler is a standalone function with minimal parameters (receives a shared context struct instead of 11 individual args).

### `proxy/rejection.rs` — Rejection Protocol

Encapsulates the two-step challenge-reject flow:

- `issue_challenge()` — generate server challenge, store pending, send S2C_CHALLENGE
- `handle_connect_echo()` — verify echoed challenge, send S2C_REJECT with message
- `cleanup_expired()` — purge stale pending challenges

Eliminates the duplicated challenge generation code.

### `session/mod.rs` — Session Management

**Before**: `SessionStore` with ~30 accessor methods reaching into individual atomic fields. `ChannelState` with 8 `Arc<Atomic*>` fields including boolean flags for implicit lifecycle tracking.
**After**:

- `Session` owns `SessionPhase` (explicit state machine) + reduced `ChannelState` (only seq/ack/challenge/steamid atomics)
- `SessionStore` exposes `get()`, `insert()`, `remove()`, `touch()`, `expire()`, snapshots
- Callers work with the `Session` directly via `get()` instead of through 30 proxy methods
- Transfer intents moved to their own sub-module
- Session reaper simplifies to `phase.is_expired() || (Active && idle > timeout)` — no special-casing

### `session/transfer_intent.rs` — Transfer Intent Store

Small focused module: `insert()`, `take()`, `expire()`. Currently embedded in `SessionStore`.

### `relay.rs` — Backend Relay Task

**Before**: 235-line single function doing 6 things.
**After**: Slimmed relay loop. The core loop does:

1. Recv from backend
2. Check disconnect → remove session
3. Channel packet processing (challenge capture, seq fixup, connect report)
4. Send to client
5. Error/panic recovery → send disconnect to both sides

The redirect-on-challenge-capture logic moves to `transfer.rs` or a helper called from relay, since it's transfer-related behavior.

### `disconnect.rs` — Shared Disconnect Logic

One place for building + sending disconnect notifications:

- `disconnect_client()` — notify client + backend, remove session
- `disconnect_all()` — bulk disconnect (shutdown)
- `disconnect_backend_clients()` — disconnect all clients of a specific backend

Eliminates the 4 places this logic is currently duplicated.

### `daemon/mod.rs` — Daemon Client Handle

**Before**: 688-line file with handle, spawn, connection loop, event handlers, helpers all together.
**After**: Handle struct + `spawn()`. Connection logic and event handling in sub-modules.

### `daemon/connection.rs` — Connection Management

Connect → RegisterProxy → Subscribe → event loop. Reconnect with backoff.

### `daemon/events.rs` — Event Dispatch

`handle_event()` + individual event handlers. Proto-to-domain conversions.

### `daemon/reporting.rs` — Client Reporting

Connect/disconnect report queue, bridge from SessionStore disconnect channel.

### `state.rs` — Proxy State (rename)

Rename `proxy_state.rs` → `state.rs`. The `ProxyState` name is sufficient without the file also being called `proxy_state`.

### `protocol/bits.rs` — Bit Operations (rename)

Rename `seq.rs` → `bits.rs`. The module does bit-level reading/writing, not just sequence numbers.

---

## Key Refactoring Details

### 1. Worker Context Struct

Replace the 11-argument `relay_worker()` with a shared context:

```rust
/// Shared immutable context for all relay workers.
struct WorkerContext {
    sessions: SessionStore,
    config: Arc<ArcSwap<Config>>,
    state: Arc<ProxyState>,
    routing: RoutingState,
    rate_limiter: Arc<RateLimiter>,
    steam_auth: Option<SteamAuthHandle>,
    daemon_client: Option<DaemonClientHandle>,
    rejection: RejectionHandler,
}
```

Each worker additionally owns its own `listener` (via `SO_REUSEPORT`) and `query_socket` — these are per-worker, not shared.

Workers receive `Arc<WorkerContext>` — one struct instead of 11 clones.

### 2. Simplify SessionStore API

**Before** (30+ methods):

```rust
sessions.get_backend_socket(&addr)
sessions.get_backend_addr(&addr)
sessions.is_pending_retry(&addr)
sessions.set_pending_retry(&addr, true)
sessions.set_steam_id(&addr, id)
sessions.get_steam_id(&addr)
sessions.set_needs_redirect(&addr, target)
sessions.needs_redirect(&addr)
sessions.take_redirect_target(&addr)
sessions.get_last_backend_seq_atomic(&addr)
sessions.get_channel_challenge(&addr)
sessions.get_needs_redirect_atomic(&addr)
sessions.get_redirect_target_lock(&addr)
// ... etc
```

**After**: callers use `sessions.get(&addr)` and work with the `Session` directly:

```rust
if let Some(session) = sessions.get(&addr) {
    session.channel.pending_retry.store(true, Ordering::Release);
    let socket = session.backend_socket.clone();
    // ...
}
```

Keep only the methods that do something beyond field access: `insert()`, `remove()`, `touch()`, `expire_inactive()`, `snapshot()`, `find_by_steam_id()`.

### 3. Unified Disconnect Helper

```rust
// disconnect.rs
pub async fn disconnect_session(
    session: &Session,
    client_addr: SocketAddr,
    listener: &UdpSocket,
    reason: &str,
) {
    let out_seq = session.channel.last_backend_seq.load(Ordering::Relaxed).wrapping_add(1);
    let in_ack = session.channel.last_client_seq.load(Ordering::Relaxed);
    let chal = session.channel.channel_challenge.load(Ordering::Relaxed);

    let client_pkt = build_channel_disconnect(out_seq, in_ack, reason, chal);
    let _ = listener.send_to(&client_pkt, client_addr).await;

    let backend_pkt = build_channel_disconnect(out_seq, 0, reason, chal);
    let _ = session.backend_socket.send_to(&backend_pkt, session.backend_addr).await;
}
```

### 4. Session State Machine

Replace scattered booleans in `ChannelState` with an explicit phase enum.

**Current implicit states** (tracked via 4 independent flags):

```rust
// ChannelState today — caller must check flags to figure out what phase we're in
pub pending_retry: Arc<AtomicBool>,
pub needs_redirect: Arc<AtomicBool>,
pub redirect_target: Arc<Mutex<Option<String>>>,
pub connect_reported: Arc<AtomicBool>,
```

**New explicit state machine:**

```rust
/// The lifecycle phase of a client session.
///
/// Transitions:
///   Handshaking → Connecting → Active → Transferring
///                     ↓
///               PendingRedirect → (redirect triggers transfer on challenge capture)
pub enum SessionPhase {
    /// A2S_GETCHALLENGE forwarded, waiting for C2S_CONNECT.
    Handshaking { deadline: Instant },

    /// C2S_CONNECT received, SteamID extracted, waiting for channel challenge capture.
    Connecting { steam_id_64: u64, deadline: Instant },

    /// Channel challenge captured, redirect needed before going Active.
    PendingRedirect { steam_id_64: u64, target: String, deadline: Instant },

    /// Fully connected — challenge captured, daemon notified.
    Active,

    /// Retry packet sent, waiting for client disconnect + reconnect.
    Transferring { target: String, deadline: Instant },
}

impl SessionPhase {
    /// Check if this phase has exceeded its deadline.
    /// Active sessions don't have a phase deadline — they use last_activity instead.
    pub fn is_expired(&self) -> bool {
        match self {
            Self::Active => false,
            Self::Handshaking { deadline }
            | Self::Connecting { deadline, .. }
            | Self::PendingRedirect { deadline, .. }
            | Self::Transferring { deadline, .. } => Instant::now() >= *deadline,
        }
    }
}
```

**What this replaces:**

- `pending_retry` → `SessionPhase::Transferring`
- `needs_redirect` + `redirect_target` → `SessionPhase::PendingRedirect`
- `connect_reported` → implicit: `Active` means reported
- `channel_challenge == 0` → implicit: still in `Connecting` phase

**What stays as atomics** (concurrent read/write between relay + worker):

- `last_backend_seq`, `last_client_seq` — updated on every packet
- `channel_challenge` — written once by relay, read by worker/transfer
- `steam_id_64` — written once by worker, read by relay/routing

**Concurrency:** The phase is behind `Arc<Mutex<SessionPhase>>`. Transitions are infrequent (a few per session lifetime), so lock contention is negligible compared to the per-packet atomic ops.

**Impact on session reaper:** The reaper simplifies significantly. Instead of two separate timeouts (normal + transfer) with special-casing for `pending_retry`, it just checks `phase.is_expired()` for non-Active sessions and `last_activity` for Active sessions. Per-phase deadlines are set at transition time using config values:

```rust
// In the reaper loop — one check covers all phases
for entry in sessions.iter() {
    let session = entry.value();
    let phase = session.phase.lock().unwrap();
    let should_reap = match *phase {
        SessionPhase::Active => session.last_activity.elapsed() >= idle_timeout,
        _ => phase.is_expired(),
    };
    if should_reap {
        to_remove.push(*entry.key());
    }
}
```

**Crate evaluation — hand-rolled vs library:**

| Crate | Verdict | Notes |
| --- | --- | --- |
| `statig` | Best option if a crate is desired | Async support, state-local storage, derive macro. But adds hierarchical superstate machinery we don't need. |
| `rust-fsm` | Not a fit | No async, states can't carry data in macro mode. |
| `state-machines-rs` | Interesting but heavy | Typestate pattern, async guards/callbacks. Educational focus, adds more abstraction than needed. |
| **Hand-rolled enum** | **Recommended** | 5 states, linear transitions, ~40 lines. A match block is more readable than macro DSL for this complexity level. |

The session lifecycle is simple enough that a hand-rolled enum keeps it readable and dependency-free. If the state machine grows beyond ~8 states or needs guards/callbacks, reconsider `statig`.

### 5. Per-Worker Query Socket

**Problem:** All workers share one `query_socket`. When worker A forwards A2S_PLAYER and worker B forwards A2S_RULES simultaneously, both call `recv_from` on the same socket. Whichever wakes first gets whichever response arrived — the response may not match the query that worker sent. The 2-second timeout masks this: the "wrong" worker eventually times out and the client retries.

**Fix:** Each worker gets its own ephemeral UDP socket for stateless queries:

```rust
struct WorkerContext {
    listener: Arc<UdpSocket>,
    sessions: SessionStore,
    config: Arc<ArcSwap<Config>>,
    state: Arc<ProxyState>,
    routing: RoutingState,
    rate_limiter: Arc<RateLimiter>,
    steam_auth: Option<SteamAuthHandle>,
    daemon_client: Option<DaemonClientHandle>,
    rejection: RejectionHandler,
    // No shared query_socket — each worker owns one
}

// In worker spawn:
let query_socket = UdpSocket::bind("0.0.0.0:0").await?;
// query_socket is local to this worker's task — no contention
```

This eliminates the response mix-up entirely. Each worker's `recv_from` only sees responses to its own queries. The extra sockets are cheap (one per worker, not one per session).

### 6. Threading & Worker Model

**Tokio runtime:** `#[tokio::main]` spawns OS threads equal to CPU core count. All tasks (workers, backend relays, background jobs) are green-threaded across these OS threads. This is correct — there's no CPU-bound work that would benefit from dedicated threads.

**Task breakdown for N players:**

```text
OS threads:      CPU cores (e.g., 2-4 on a VPS)
Worker tasks:    relay_workers (config, default 3)
Backend relays:  1 per session (N tasks, each with its own UDP socket)
Background:      ~5 (expiry, daemon client, steam auth, rate limiter, cleanup)
Total tasks:     relay_workers + N + ~5
```

- 10 players: ~18 tasks across 2-4 OS threads — trivial
- 100 players: ~108 tasks across 2-4 OS threads — still trivial for tokio
- 500 players: ~508 tasks — fine, tokio handles thousands with epoll

**Backend relays scale well as-is.** Each per-session task sits idle in `recv_from` until its backend sends a packet (~66 Hz for GMod). Tokio's epoll handles thousands of idle sockets at near-zero cost. No reason to pool or multiplex these.

**Worker count should default to CPU cores, not a fixed 3:**

With `SO_REUSEPORT`, each worker owns its own listener socket. The kernel distributes inbound packets by source-IP hash. This means:

- More workers than cores = context switching overhead (tasks compete for CPU)
- Fewer workers than cores = unused CPU capacity for the inbound path
- Workers = cores = each worker can be scheduled on its own core with no contention

Change the default from `3` to `num_cpus::get()` (or `std::thread::available_parallelism()`). Keep it configurable for tuning.

```rust
fn default_relay_workers() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(2)
}
```

**Inbound packet rates at scale:**

| Players | Inbound pkt/s (66 Hz) | Workers needed |
| --- | --- | --- |
| 10 | ~660 | 1 (single worker handles this easily) |
| 50 | ~3,300 | 1-2 |
| 100 | ~6,600 | 2-4 |
| 500 | ~33,000 | 4+ |

Per-packet work is minimal (DashMap lookup + `send_to`), so even a single worker can handle ~10k pkt/s. Multiple workers help at scale by reducing DashMap shard contention and spreading syscall overhead.

### 7. Linux-Only Socket Optimization

This proxy targets Linux exclusively. Take advantage of Linux-specific socket options:

**`SO_REUSEPORT` for listener sockets:** Instead of N workers sharing one `Arc<UdpSocket>` (where tokio arbitrates wakeups), bind N sockets to the same port. The kernel distributes incoming packets across sockets using a consistent hash on the source address — better cache locality and no cross-thread wakeup contention.

```rust
// Per-worker socket setup:
let listener = socket2::Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
listener.set_reuse_port(true)?;
listener.bind(&bind_addr.into())?;
let listener = UdpSocket::from_std(listener.into())?;
```

**Benefits:**

- Kernel-level load balancing (no userspace contention on `recv_from`)
- Same source IP consistently hits same worker → better DashMap shard locality
- Eliminates the thundering-herd wakeup on shared sockets

**Dependency:** `socket2` crate (already commonly used in the Rust networking ecosystem).

### 7. Rejection as Self-Contained Module

```rust
// proxy/rejection.rs
pub struct RejectionHandler {
    pending: Arc<DashMap<IpAddr, PendingChallenge>>,
}

struct PendingChallenge {
    server_challenge: i32,
    client_challenge: i32,
    issued_at: Instant,
    message: String,
}

impl RejectionHandler {
    pub fn issue_challenge(&self, addr: SocketAddr, client_challenge: i32, message: String) -> Vec<u8>;
    pub fn try_reject(&self, addr: SocketAddr, data: &[u8]) -> Option<Vec<u8>>;
    pub fn cleanup_expired(&self);
}
```

---

## Proto Changes

### Rename for Clarity

```protobuf
// Current → New
BackendServer      → ServerInfo         // "Backend" is an implementation detail
ProxyConfig        → SyncConfig         // Avoids confusion with the TOML ProxyConfig
ProxyEvent         → DaemonEvent        // It's an event FROM the daemon
```

### Add Disconnect Reason to ReportClientDisconnect

```protobuf
message ReportClientDisconnectRequest {
  string session_id = 1;
  string steam_id_64 = 2;
  string reason = 3;             // NEW: "client", "timeout", "transfer", "backend_offline", "shutdown"
}
```

### Add Transfer Result Reporting

```protobuf
message ReportTransferResultRequest {
  string session_id = 1;
  string steam_id_64 = 2;
  string target_server_id = 3;
  bool success = 4;
  string error_message = 5;      // Empty on success
}

service ProxyService {
  // ... existing RPCs ...
  rpc ReportTransferResult(ReportTransferResultRequest) returns (google.protobuf.Empty);
}
```

---

## Metrics Cleanup

### Consolidate Metric Names

Some metrics have inconsistent naming. Standardize to `{subsystem}_{name}_{unit}`:

| Current | New | Reason |
| --- | --- | --- |
| `packets_relayed_total` | `relay_packets_total` | Prefix with subsystem |
| `bytes_relayed_total` | `relay_bytes_total` | Prefix with subsystem |
| `queries_handled_total` | `query_total` | Simpler |
| `queries_relayed_total` | `query_forwarded_total` | Distinguish from locally handled |
| `connections_rejected_full_total` | `rejection_total{reason="proxy_full"}` | Unify all rejections |
| `rate_limited_total` | `rejection_total{reason="rate_limited"}` | Unify all rejections |
| `steamid_extractions_total` | `handshake_steamid_total` | Better subsystem name |
| `password_injections_total` | `handshake_password_injections_total` | Better subsystem name |
| `sessions_reaped_total` | `session_reaped_total` | Singular subsystem |
| `connect_to_play_seconds` | `session_handshake_seconds` | Clearer meaning |

### Add Missing Metrics

| Metric | Type | Description |
| --- | --- | --- |
| `rejection_total{reason}` | counter | All rejection reasons unified: `offline`, `full`, `proxy_full`, `rate_limited` |
| `session_transfer_reconnect_total` | counter | Successful transfer reconnects (currently `transfer_reconnects_total`) |
| `relay_worker_active` | gauge | Number of active relay workers |
| `session_phase_total{phase}` | gauge | Live count of sessions per `SessionPhase` variant (`handshaking`, `connecting`, `pending_redirect`, `active`, `transferring`) |
| `handshake_challenge_pending` | gauge | Current depth of `RejectionHandler`'s pending challenge map — spike indicates challenge flood / amplification attempt |
| `query_socket_errors_total` | counter | Per-worker query send/recv failures — would have surfaced the contention bug as an observable signal |
| `session_phase_transitions_total{from,to}` | counter | State machine transition rate — detects abnormal flows (e.g. `connecting→handshaking` should never occur) |

#### Implementation note

`session_phase_total{phase}` is updated on every phase transition, not via polling. In `SessionPhase`'s transition helpers:

```rust
// decrement old phase, increment new phase
metrics::gauge!("session_phase_total", "phase" => old.label()).decrement(1.0);
metrics::gauge!("session_phase_total", "phase" => new.label()).increment(1.0);
```

`session_phase_transitions_total{from,to}` fires in the same transition helper, giving a complete audit trail of state machine activity.

---

## Grafana Dashboard Updates

Update panel queries to match renamed metrics. Add panels for:

- **Rejection breakdown**: stacked bar by reason (`offline`, `full`, `proxy_full`, `rate_limited`)
- **Transfer success rate**: `transfer_total{result="retry_sent"}` vs `session_transfer_reconnect_total`
- **Worker utilization**: packets/s per worker (if worker ID label added)
- **Session phase breakdown**: stacked gauge of `session_phase_total{phase}` — immediately shows sessions stuck in non-`active` states
- **Challenge pending depth**: `handshake_challenge_pending` — alert threshold for flood detection
- **Abnormal transitions**: rate of `session_phase_transitions_total` for illegal `{from,to}` pairs

---

## Implementation Order

### Phase 1: Structural Refactor (no behavior changes)

1. Create `disconnect.rs` — extract shared disconnect logic
2. Introduce `SessionPhase` enum — replace scattered booleans with explicit state machine
3. Create `proxy/rejection.rs` — extract rejection protocol from `proxy.rs`
4. Create `session/transfer_intent.rs` — extract from `session.rs`
5. Create `proxy/worker.rs` + `proxy/handlers.rs` — split `proxy.rs`
6. Create `app.rs` — extract lifecycle from `sv-proxy.rs`
7. Introduce `WorkerContext` — eliminate 11-arg functions
8. Per-worker query sockets — fix query response contention
9. Simplify `SessionStore` API — remove thin accessor wrappers
10. Split `daemon_client.rs` into `daemon/{mod, connection, events, reporting}.rs`
11. Rename `proxy_state.rs` → `state.rs`, `seq.rs` → `bits.rs`

### Phase 2: Linux Socket Optimization + Proto + Metrics

1. `SO_REUSEPORT` listener — per-worker kernel-balanced sockets (via `socket2`)
2. Update proto with renames and new fields
3. Rename metrics to standardized names
4. Update Grafana dashboard queries

### Phase 3: Polish

1. Review and clean up imports
2. Ensure all tests pass with new structure
3. Update README if module paths changed

---

## Platform Target

Linux only. All `#[cfg(not(unix))]` stubs and Windows-specific signal handling can be removed. This simplifies:

- Socket setup (`SO_REUSEPORT`, signal handling)
- Config reload (SIGHUP only, no Windows fallback)
- Shutdown (SIGTERM + Ctrl-C, no Windows-only path)

## What Stays the Same

- **`protocol/`** — already well-structured, just the `seq.rs` rename
- **`routing.rs`** — clean, focused, no changes needed
- **`transfer.rs`** — small and focused
- **`rate_limiter.rs`** — minimal, no changes needed
- **`steam_auth.rs`** — self-contained, no changes needed
- **`config.rs`** — clean, no changes needed
- **`tui/`** — separate concern, no changes needed
- **Core relay logic** — the actual packet forwarding doesn't change

---

## Line Count Targets

| Module | Current | Target | Notes |
| --- | --- | --- | --- |
| `bin/sv-proxy.rs` | 268 | ~30 | Most logic moves to `app.rs` |
| `app.rs` | — | ~180 | Lifecycle extracted from main, simpler expiry task |
| `proxy/mod.rs` | 670 (all) | ~80 | Struct + run + background tasks |
| `proxy/worker.rs` | — | ~60 | recv → classify → dispatch (owns listener + query socket) |
| `proxy/handlers.rs` | — | ~250 | The actual packet handling logic |
| `proxy/rejection.rs` | — | ~80 | Self-contained rejection flow |
| `session/mod.rs` | 540 | ~250 | State machine replaces boolean flags, accessor wrappers removed |
| `session/transfer_intent.rs` | — | ~50 | Small focused store |
| `relay.rs` | 235 | ~160 | Slimmer: matches on SessionPhase, disconnect extracted |
| `disconnect.rs` | — | ~60 | Shared disconnect helpers |
| `daemon/mod.rs` | 688 (all) | ~80 | Handle + spawn |
| `daemon/connection.rs` | — | ~150 | Connect + register + subscribe loop |
| `daemon/events.rs` | — | ~180 | Event dispatch + helpers |
| `daemon/reporting.rs` | — | ~60 | Report queue bridge |
| `state.rs` | 241 | ~240 | Mostly unchanged, just renamed |
