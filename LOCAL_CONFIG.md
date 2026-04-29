# Feature: Compile-Time Config Source Selection

Select between **daemon gRPC stream** or **local TOML file** as the source for
backend servers, routing rules, and topology — chosen at compile time via Cargo
features.

## Complexity

Low–medium.  All the runtime machinery already exists — `ProxyState` has
`upsert_server()`, `set_default_server_id()`, and `set_routing_rules()`.  The
daemon client is just one caller of those methods; local-config mode adds a
second caller that reads from TOML instead of gRPC.

**Core work (~100–150 lines):** config structs + serde for `[[servers]]` /
`[[routing_rules]]`, an `apply_local_config()` function that calls the existing
`ProxyState` methods, and a conditional startup path in `main()`.

**`#[cfg]` gating (mechanical):** only needed if you want to drop the gRPC
*dependencies* from the binary.  `DaemonClientHandle` is already passed as
`Option<DaemonClientHandle>` in handlers, and `disconnect_tx` / `report_disconnect`
are already no-ops when the sender is unset.  So passing `None` in local-config
mode makes everything work without touching those paths.

---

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
transfer_intent_ttl = 30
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

- Add optional fields (only populated in local-config mode):
  - `default_server: Option<String>`
  - `servers: Option<Vec<ServerEntry>>`
  - `routing_rules: Option<Vec<RoutingRuleEntry>>`
- `#[cfg(feature = "daemon")]` keep `daemon: DaemonConfig` field.
- Both features keep `proxy: ProxyConfig` and optional `steam_auth`.

### 3. New: `src/config/local_servers.rs`

- Define `ServerEntry { id, address, password, max_players }`.
- `pub fn apply_local_config(config: &Config, state: &ProxyState)`:
  - Iterates `config.servers`, calls `state.upsert_server()` for each.
  - Calls `state.set_default_server_id()`.
  - Calls `state.set_routing_rules()`.
- Reuses the same `ProxyState` mutation methods the daemon events use.

### 4. `src/daemon/` — gate behind feature (optional)

- `#[cfg(feature = "daemon")]` on `mod daemon` in `src/lib.rs`.
- Only needed to drop gRPC dependencies from the binary.  For correctness,
  passing `None` as the daemon handle is sufficient — all daemon-specific paths
  (`disconnect_tx`, `report_connect`, `report_disconnect`) are already no-ops
  when unset.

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

In local-config mode, pass `None` for `daemon_client` — the proxy, handlers,
relay, and session store all handle this already.

---

## What local-config mode loses

| Capability | Daemon mode | Local-config mode |
| --- | --- | --- |
| Backend discovery | Daemon pushes servers | Static TOML list |
| Server status (player counts) | Daemon pushes updates | Not available (capacity checks skipped) |
| Daemon-initiated transfers | TransferCommand event | Not available |
| Disconnect reporting | Reports to daemon | Logged only |
| Multi-proxy topology | ProxyListUpdate | Not available |
| Hot reload of servers | Daemon stream | SIGHUP or file-watch re-reads TOML |

---

## Implementation Order

1. Add `[features]` to Cargo.toml, move gRPC deps behind `daemon`.
2. Gate `mod daemon` and `DaemonConfig` behind `#[cfg(feature = "daemon")]`.
3. Create `src/config/local_servers.rs` with `ServerEntry` + `apply_local_config`.
4. Extend `Config` with local-config fields.
5. Update `sv-proxy.rs` main() with conditional startup path.
6. Build with `--features local-config --no-default-features` and fix any
   compile errors (most daemon paths are already `Option`-guarded no-ops).
7. Test: start proxy with local server definitions, verify routing works.
