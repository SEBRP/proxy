use std::net::SocketAddr;

use crate::constants::BOT_SLOT_RESERVE;

/// Information about a backend game server.
/// All servers in `ProxyState` are implicitly online — when a server goes
/// offline the daemon sends `ServerRemovedUpdate` and the proxy removes it.
#[derive(Debug, Clone)]
pub struct BackendServerInfo {
    pub server_id: String,
    pub address: SocketAddr,
    pub max_players: i32,
    pub player_count: i32,
    pub bot_count: i32,
    pub password: Option<String>,
}

impl BackendServerInfo {
    /// Effective slots reserved for bots: whichever is larger — the hard
    /// minimum or the actual bot count reported by the server.
    pub fn bot_reserve(&self) -> i32 {
        self.bot_count.max(BOT_SLOT_RESERVE)
    }

    /// Slots available for real players, never negative.
    pub fn free_slots(&self) -> i32 {
        (self.max_players - self.bot_reserve() - self.player_count).max(0)
    }

    /// Player-visible capacity (max minus the bot reserve).
    pub fn effective_max(&self) -> i32 {
        (self.max_players - self.bot_reserve()).max(0)
    }
}
