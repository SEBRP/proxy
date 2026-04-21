//! SteamID-based routing engine for the proxy.
//!
//! Provides `resolve_backend()` with a priority cascade:
//! TransferIntent → known-player routing rule → default → reject.

mod known_players;
mod resolve;

pub use known_players::RoutingState;
pub use resolve::{
    RejectReason, ResolveResult, RouteReason, check_routing_mismatch, resolve_backend,
};
