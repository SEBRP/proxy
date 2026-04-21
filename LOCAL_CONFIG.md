# Feature: Compile-Time Config Source Selection

Select between **daemon gRPC stream** or **local TOML file** as the source for
backend servers, routing rules, and topology — chosen at compile time via Cargo
features.

## Features

```toml
[features]
default = ["daemon"]
daemon = ["tonic", "tonic-build", "prost", "prost-types"]
local-config = ["notify"]   # optional: file-watch for hot reload
```

Only one of `daemon` / `local-config` should be active at a time.

---

## TOML Schema (local-config mode)

Extends the existing `config.toml` with server definitions that currently only
come from the daemon stream:

```toml
# --- existing sections (unchanged) ---
[proxy]
bind = "0.0.0.0:27015"
max_players = 32
session_timeout = 60
relay_workers = 3
rate_limit_per_ip = 3
transfer_intent_ttl = 15
offline_message = "Server is offline"

# [daemon] section only present when feature = "daemon"
# [daemon]
# address = "127.0.0.1:50052"
# proxy_id = "proxy-1"
# public_address = "1.2.3.4:27015"

# --- new sections (local-config only) ---
default_server = "server-1"

[[servers]]
id = "server-1"
address = "127.0.0.1:27025"
password = ""           # optional, server password
max_players = 32

[[servers]]
id = "server-2"
address = "127.0.0.1:27035"
password = ""
max_players = 32

[[routing_rules]]
steam_id_64 = "76561198012345678"
target_server_id = "server-2"
priority = 10
```

---

## Files to Change

### 1. `Cargo.toml` — add features + conditional deps

- Add `[features]` section (see above).
- Move `tonic`, `prost`, `prost-types` under `daemon` feature.
- Optionally add `notify` under `local-config` for file-watch reload.

### 2. `src/config/mod.rs` — extend Config struct

- `#[cfg(feature = "local-config")]` add fields:
  - `default_server: String`
  - `servers: Vec<ServerEntry>`
  - `routing_rules: Vec<RoutingRuleEntry>` (reuse existing type)
- `#[cfg(feature = "daemon")]` keep `daemon: DaemonConfig` field.
- Both features keep `proxy: ProxyConfig` and optional `steam_auth`.

### 3. New: `src/config/local_servers.rs`

- Define `ServerEntry { id, address, password, max_players }`.
- `pub fn apply_local_config(config: &Config, state: &ProxyState)`:
  - Iterates `config.servers`, calls `state.upsert_server()` for each.
  - Calls `state.set_default_server_id()`.
  - Calls `state.set_routing_rules()`.
- This reuses the same `ProxyState` mutation methods the daemon events use.

### 4. `src/daemon/` — gate entire module

- `#[cfg(feature = "daemon")]` on `mod daemon` in `src/lib.rs`.
- All daemon types (`DaemonClientHandle`, connection, events, reporting) become
  daemon-only.

### 5. `src/bin/sv-proxy.rs` — conditional startup

```rust
// After creating ProxyState...

#[cfg(feature = "daemon")]
{
    // existing: spawn daemon client thread, register, subscribe
}

#[cfg(feature = "local-config")]
{
    config::local_servers::apply_local_config(&cfg, &state);
    // optionally: spawn file-watcher that re-applies on change
}
```

### 6. `src/proxy/mod.rs` + `src/proxy/worker.rs` — gate daemon_client

- `DaemonClientHandle` parameter becomes `Option<DaemonClientHandle>`:
  - `Some(handle)` when `feature = "daemon"`
  - `None` when `feature = "local-config"`
- Or: use a trait / `#[cfg]` to compile out daemon reporting calls entirely.

### 7. `src/proxy/handlers.rs` — gate connect reporting

- The `report_connect` call to daemon is `#[cfg(feature = "daemon")]`.
- In local-config mode, session creation still works — just no daemon report.

### 8. `src/session/session_store.rs` — gate disconnect_tx

- `set_disconnect_tx` / `report_disconnect` only meaningful with daemon.
- Gate with `#[cfg(feature = "daemon")]` or keep as no-op (sender is `Option`
  already, so it naturally does nothing when unset).

---

## What local-config mode loses

| Capability | Daemon mode | Local-config mode |
|---|---|---|
| Backend discovery | Daemon pushes servers | Static TOML list |
| Server status (player counts) | Daemon pushes updates | Not available (capacity checks skipped or polled) |
| Daemon-initiated transfers | TransferCommand event | Not available |
| Disconnect reporting | Reports to daemon | Logged only |
| Multi-proxy topology | ProxyListUpdate | Not available |
| Hot reload of servers | Daemon stream | SIGHUP or file-watch re-reads TOML |

---

## Implementation Order

1. Add `[features]` to Cargo.toml, move gRPC deps behind `daemon`.
2. Gate `mod daemon` and `DaemonConfig` behind `#[cfg(feature = "daemon")]`.
3. Create `src/config/local_servers.rs` with `ServerEntry` + `apply_local_config`.
4. Extend `Config` with `#[cfg(feature = "local-config")]` fields.
5. Update `sv-proxy.rs` main() with conditional startup paths.
6. Gate daemon-specific calls in proxy/handlers and session_store (or rely on
   `Option::None` naturally skipping them).
7. Build with `--features local-config --no-default-features` and fix errors.
8. Test: start proxy with local server definitions, verify routing works.
