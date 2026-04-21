use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;

use crate::constants::KNOWN_PLAYER_TTL;

/// IP → SteamID mapping that survives across reconnects.
#[derive(Debug, Clone)]
pub struct KnownPlayer {
    pub steam_id_64: u64,
    /// Updated on insert and on disconnect — NOT on every packet.
    pub last_seen: Instant,
    /// True while this IP has an active session.
    pub connected: bool,
}

/// Shared routing state: known-players map.
#[derive(Debug, Clone)]
pub struct RoutingState {
    known_players: Arc<DashMap<IpAddr, KnownPlayer>>,
}

impl RoutingState {
    pub fn new() -> Self {
        Self {
            known_players: Arc::new(DashMap::new()),
        }
    }

    /// Record that this IP belongs to this SteamID (called on C2S_CONNECT).
    pub fn insert_known_player(&self, ip: IpAddr, steam_id_64: u64) {
        self.known_players.insert(
            ip,
            KnownPlayer {
                steam_id_64,
                last_seen: Instant::now(),
                connected: true,
            },
        );
    }

    /// Look up the SteamID for this IP (if known and not expired).
    pub fn get_known_player(&self, ip: &IpAddr) -> Option<u64> {
        let entry = self.known_players.get(ip)?;
        if entry.connected || entry.last_seen.elapsed() < KNOWN_PLAYER_TTL {
            Some(entry.steam_id_64)
        } else {
            drop(entry);
            self.known_players.remove(ip);
            None
        }
    }

    /// Mark an IP as disconnected — starts the TTL countdown.
    pub fn mark_disconnected(&self, ip: &IpAddr) {
        if let Some(mut entry) = self.known_players.get_mut(ip) {
            entry.connected = false;
            entry.last_seen = Instant::now();
        }
    }

    /// Remove entries that are disconnected and older than the TTL.
    pub fn expire_known_players(&self) {
        self.known_players
            .retain(|_, entry| entry.connected || entry.last_seen.elapsed() < KNOWN_PLAYER_TTL);
        metrics::gauge!("known_players").set(self.known_players.len() as f64);
    }

    /// Snapshot for TUI display.
    /// Returns (IP, SteamID64, age since last_seen, connected).
    pub fn known_players_snapshot(&self) -> Vec<(IpAddr, u64, Duration, bool)> {
        self.known_players
            .iter()
            .map(|entry| {
                let ip = *entry.key();
                let kp = entry.value();
                (ip, kp.steam_id_64, kp.last_seen.elapsed(), kp.connected)
            })
            .collect()
    }
}

impl Default for RoutingState {
    fn default() -> Self {
        Self::new()
    }
}
