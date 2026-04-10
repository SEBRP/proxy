//! SteamID-based routing engine for the proxy.
//!
//! Provides `resolve_backend()` with a priority cascade:
//! TransferIntent → triage rule → SteamID rule → default → fallback → reject.
//!
//! Also manages the **triage map** (IP → TriageEntry, 10s TTL) and the
//! **permanent SteamID map** (SocketAddr → u64) used for routing lookups.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;

use crate::proxy_state::{BackendServerInfo, ProxyState};
use crate::session::SessionStore;

/// How long a triage entry survives before being discarded.
const TRIAGE_TTL: Duration = Duration::from_secs(10);

/// Why `resolve_backend()` chose a particular server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteReason {
    TransferIntent,
    TriageRule,
    SteamIdRule,
    DefaultServer,
    Fallback,
}

impl std::fmt::Display for RouteReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TransferIntent => write!(f, "transfer"),
            Self::TriageRule => write!(f, "triage_rule"),
            Self::SteamIdRule => write!(f, "steamid_rule"),
            Self::DefaultServer => write!(f, "default"),
            Self::Fallback => write!(f, "fallback"),
        }
    }
}

/// Why a connection was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// No backend servers are known / all offline.
    NoServers,
    /// Servers exist but all are at capacity.
    AllFull,
}

/// Result of `resolve_backend()`.
#[derive(Debug, Clone)]
pub enum ResolveResult {
    /// Route to this specific backend, with the reason why.
    Server(BackendServerInfo, RouteReason),
    /// No backend available.
    Reject(RejectReason),
}

/// Temporary mapping from client IP → SteamID + metadata, stored when
/// `C2S_CONNECT` is received but before the session is fully established.
/// Keyed by IP (not IP:port) because the client port may change on reconnect.
#[derive(Debug, Clone)]
pub struct TriageEntry {
    pub steam_id_64: u64,
    pub created_at: Instant,
}

/// Shared routing state: triage map + permanent SteamID map.
#[derive(Debug, Clone)]
pub struct RoutingState {
    /// Temporary: IP → SteamID, populated at C2S_CONNECT, consumed on
    /// successful connect or expired after TRIAGE_TTL.
    triage: Arc<DashMap<IpAddr, TriageEntry>>,
    /// Permanent: client SocketAddr → SteamID64, populated after a successful
    /// connection (no redirect needed).
    steam_ids: Arc<DashMap<SocketAddr, u64>>,
}

impl RoutingState {
    pub fn new() -> Self {
        Self {
            triage: Arc::new(DashMap::new()),
            steam_ids: Arc::new(DashMap::new()),
        }
    }

    // ── Triage map ──────────────────────────────────────────────────

    pub fn insert_triage(&self, ip: IpAddr, steam_id_64: u64) {
        self.triage.insert(
            ip,
            TriageEntry {
                steam_id_64,
                created_at: Instant::now(),
            },
        );
        metrics::counter!("triage_insertions_total").increment(1);
    }

    pub fn get_triage(&self, ip: &IpAddr) -> Option<u64> {
        let entry = self.triage.get(ip)?;
        if entry.created_at.elapsed() < TRIAGE_TTL {
            Some(entry.steam_id_64)
        } else {
            drop(entry);
            self.triage.remove(ip);
            None
        }
    }

    pub fn remove_triage(&self, ip: &IpAddr) {
        self.triage.remove(ip);
    }

    /// Remove expired triage entries.
    pub fn expire_triage(&self) {
        self.triage
            .retain(|_, entry| entry.created_at.elapsed() < TRIAGE_TTL);
    }

    // ── Permanent SteamID map ───────────────────────────────────────

    pub fn insert_steam_id(&self, addr: SocketAddr, steam_id_64: u64) {
        self.steam_ids.insert(addr, steam_id_64);
    }

    pub fn get_steam_id(&self, addr: &SocketAddr) -> Option<u64> {
        self.steam_ids.get(addr).map(|r| *r)
    }

    pub fn remove_steam_id(&self, addr: &SocketAddr) {
        self.steam_ids.remove(addr);
    }

    /// Snapshot of the triage map for TUI display.
    /// Returns (IP, SteamID64, elapsed since creation).
    pub fn triage_snapshot(&self) -> Vec<(IpAddr, u64, Duration)> {
        self.triage
            .iter()
            .map(|entry| {
                let ip = *entry.key();
                let te = entry.value();
                (ip, te.steam_id_64, te.created_at.elapsed())
            })
            .collect()
    }

    /// Snapshot of the permanent SteamID map for TUI display.
    pub fn steam_id_snapshot(&self) -> Vec<(SocketAddr, u64)> {
        self.steam_ids
            .iter()
            .map(|entry| (*entry.key(), *entry.value()))
            .collect()
    }
}

impl Default for RoutingState {
    fn default() -> Self {
        Self::new()
    }
}

/// Resolve which backend a client should connect to.
///
/// Priority cascade:
/// 1. **TransferIntent** — active transfer in progress (consumed on use).
/// 2. **Triage rule** — IP in triage map → SteamID → matching routing rule.
/// 3. **Permanent SteamID rule** — known SteamID → matching routing rule.
/// 4. **Default server** (if it has capacity).
/// 5. **First known server** with free slots (fallback).
/// 6. **Reject** — nothing available.
pub fn resolve_backend(
    client_addr: &SocketAddr,
    sessions: &SessionStore,
    state: &ProxyState,
    routing: &RoutingState,
    transfer_intent_ttl: Duration,
) -> ResolveResult {
    // 1. TransferIntent
    if let Some((target_name, _elapsed)) =
        sessions.take_transfer_intent(client_addr.ip(), transfer_intent_ttl)
    {
        if let Some(server) = state.get_server(&target_name) {
            metrics::counter!("routing_decisions_total", "method" => "transfer_intent").increment(1);
            return ResolveResult::Server(server, RouteReason::TransferIntent);
        }
    }

    // 2. Triage map → SteamID → routing rule
    if let Some(steam_id) = routing.get_triage(&client_addr.ip()) {
        if let Some(server) = find_rule_target(steam_id, state) {
            metrics::counter!("routing_decisions_total", "method" => "triage_rule").increment(1);
            return ResolveResult::Server(server, RouteReason::TriageRule);
        }
    }

    // 3. Permanent SteamID map → routing rule
    if let Some(steam_id) = routing.get_steam_id(client_addr) {
        if let Some(server) = find_rule_target(steam_id, state) {
            metrics::counter!("routing_decisions_total", "method" => "steamid_rule").increment(1);
            return ResolveResult::Server(server, RouteReason::SteamIdRule);
        }
    }

    // 4. Default server (if it has capacity)
    if let Some(default) = state.default_server() {
        if default.free_slots() > 0 {
            metrics::counter!("routing_decisions_total", "method" => "default").increment(1);
            return ResolveResult::Server(default, RouteReason::DefaultServer);
        }
    }

    // 5. First server with free slots (fallback)
    if let Some(server) = state.first_server_with_slots() {
        metrics::counter!("routing_decisions_total", "method" => "fallback").increment(1);
        return ResolveResult::Server(server, RouteReason::Fallback);
    }

    // 6. Reject — distinguish "no servers known" from "all full"
    let reason = if state.has_servers() {
        RejectReason::AllFull
    } else {
        RejectReason::NoServers
    };
    metrics::counter!("routing_decisions_total", "method" => "reject").increment(1);
    ResolveResult::Reject(reason)
}

/// Check if there's a routing rule for this SteamID and return the target server.
fn find_rule_target(steam_id: u64, state: &ProxyState) -> Option<BackendServerInfo> {
    let rules = state.routing_rules();
    let steam_id_str = steam_id.to_string();

    // Find the highest-priority matching rule.
    let mut best: Option<&crate::proxy_state::RoutingRuleEntry> = None;
    for rule in rules.iter() {
        if rule.steam_id_64 == steam_id_str {
            match best {
                None => best = Some(rule),
                Some(current) if rule.priority > current.priority => best = Some(rule),
                _ => {}
            }
        }
    }

    let rule = best?;
    state.get_server(&rule.target_server_id)
}

/// Determine if a client's current backend mismatches the routing rule target.
/// Returns the target server name if a redirect is needed, `None` otherwise.
pub fn check_routing_mismatch(
    steam_id_64: u64,
    current_backend: &str,
    state: &ProxyState,
) -> Option<String> {
    let server = find_rule_target(steam_id_64, state)?;
    if server.server_id != current_backend {
        Some(server.server_id)
    } else {
        None
    }
}
