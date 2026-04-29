use std::net::IpAddr;
use std::time::Duration;

use crate::session::SessionStore;
use crate::state::{BackendServerInfo, ProxyState};

use super::known_players::RoutingState;

/// Why `resolve_backend()` chose a particular server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteReason {
    TransferIntent,
    KnownPlayerRule,
    DefaultServer,
}

impl std::fmt::Display for RouteReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TransferIntent => write!(f, "transfer"),
            Self::KnownPlayerRule => write!(f, "known_player_rule"),
            Self::DefaultServer => write!(f, "default"),
        }
    }
}

/// Why a connection was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// No default server configured, or default server is offline.
    NoServers,
    /// Default server is online but at capacity.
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

/// Resolve which backend a client should connect to.
///
/// Priority cascade:
/// 1. **TransferIntent** — active transfer in progress (consumed on use).
/// 2. **KnownPlayerRule** — cached IP→SteamID → matching routing rule.
/// 3. **Default server** (if online and has capacity).
/// 4. **Reject** — default is offline/full or no servers known.
pub fn resolve_backend(
    client_ip: IpAddr,
    sessions: &SessionStore,
    state: &ProxyState,
    routing: &RoutingState,
    transfer_intent_ttl: Duration,
) -> ResolveResult {
    if let Some((target_name, _elapsed)) =
        sessions.take_transfer_intent(client_ip, transfer_intent_ttl)
    {
        if let Some(server) = state.get_server(&target_name) {
            metrics::counter!("routing_decisions_total", "method" => "transfer_intent")
                .increment(1);
            return ResolveResult::Server(server, RouteReason::TransferIntent);
        }
    }

    if let Some(steam_id) = routing.get_known_player(&client_ip) {
        if let Some(server) = find_rule_target(steam_id, state) {
            metrics::counter!("routing_decisions_total", "method" => "known_player_rule")
                .increment(1);
            return ResolveResult::Server(server, RouteReason::KnownPlayerRule);
        }
    }

    if let Some(default) = state.default_server() {
        if default.free_slots() > 0 {
            metrics::counter!("routing_decisions_total", "method" => "default").increment(1);
            return ResolveResult::Server(default, RouteReason::DefaultServer);
        }
    }

    let reason = match state.default_server() {
        Some(default) if default.free_slots() == 0 => RejectReason::AllFull,
        _ => RejectReason::NoServers,
    };
    metrics::counter!("routing_decisions_total", "method" => "reject").increment(1);
    ResolveResult::Reject(reason)
}

/// Check if there's a routing rule for this SteamID and return the target server.
fn find_rule_target(steam_id: u64, state: &ProxyState) -> Option<BackendServerInfo> {
    let rules = state.routing_rules();
    let steam_id_str = steam_id.to_string();

    // Find the highest-priority matching rule.
    let mut best: Option<&crate::state::RoutingRuleEntry> = None;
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
