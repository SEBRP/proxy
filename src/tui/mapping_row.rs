use std::net::IpAddr;
use std::time::Duration;

/// A row in the IP→SteamID mappings panel.
#[derive(Debug, Clone)]
pub struct MappingRow {
    pub ip: IpAddr,
    pub steam_id_64: u64,
    pub age: Duration,
    pub kind: MappingKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingKind {
    /// Active session — stays as long as the player is connected.
    Session,
    /// Cached known-player entry — persists after disconnect for configured time length (constants.rs)
    Cached,
}
