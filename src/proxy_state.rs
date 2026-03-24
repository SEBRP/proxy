//! Shared state for the proxy, populated by the daemon gRPC client.
//! All query methods are lock-free for the hot path (packet relay).

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use arc_swap::ArcSwap;
use dashmap::DashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerStatus {
    Unknown,
    Online,
    Reconnecting,
    Offline,
}

impl std::fmt::Display for ServerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServerStatus::Unknown => write!(f, "unknown"),
            ServerStatus::Online => write!(f, "online"),
            ServerStatus::Reconnecting => write!(f, "reconnecting"),
            ServerStatus::Offline => write!(f, "offline"),
        }
    }
}

/// Information about a backend game server.
#[derive(Debug, Clone)]
pub struct BackendServerInfo {
    pub server_id: String,
    pub address: SocketAddr,
    pub max_players: i32,
    pub player_count: i32,
    pub bot_count: i32,
    pub online: bool,
    pub password: Option<String>,
}

impl BackendServerInfo {
    pub fn free_slots(&self) -> i32 {
        self.max_players - self.player_count - self.bot_count
    }

    pub fn status(&self) -> ServerStatus {
        if self.online {
            ServerStatus::Online
        } else {
            ServerStatus::Offline
        }
    }
}

/// Routing rule entry from the daemon.
#[derive(Debug, Clone)]
pub struct RoutingRuleEntry {
    pub steam_id_64: String,
    pub target_server_id: String,
    pub priority: i32,
    pub ttl_seconds: i64,
}

/// Shared state for the proxy, populated by the daemon gRPC client.
/// Thread-safe, lock-free reads.
pub struct ProxyState {
    servers: DashMap<String, BackendServerInfo>,
    routing_rules: ArcSwap<Vec<RoutingRuleEntry>>,
    default_server_id: ArcSwap<String>,
    offline_message: ArcSwap<String>,
    daemon_connected: AtomicBool,
    last_update_epoch_ms: AtomicU64,
}

impl ProxyState {
    pub fn new() -> Self {
        Self {
            servers: DashMap::new(),
            routing_rules: ArcSwap::new(Arc::new(Vec::new())),
            default_server_id: ArcSwap::new(Arc::new(String::new())),
            offline_message: ArcSwap::new(Arc::new(
                "The server is currently offline. Please try again later.".to_string(),
            )),
            daemon_connected: AtomicBool::new(false),
            last_update_epoch_ms: AtomicU64::new(0),
        }
    }

    // ── Query methods (hot path — lock-free) ─────────────────────────

    pub fn get_server(&self, server_id: &str) -> Option<BackendServerInfo> {
        self.servers.get(server_id).map(|r| r.clone())
    }

    pub fn get_server_by_addr(&self, addr: SocketAddr) -> Option<BackendServerInfo> {
        self.servers
            .iter()
            .find(|r| r.address == addr)
            .map(|r| r.clone())
    }

    /// Returns the default server if it exists and is known.
    pub fn default_server(&self) -> Option<BackendServerInfo> {
        let id = self.default_server_id.load();
        if id.is_empty() {
            return None;
        }
        self.get_server(&id)
    }

    pub fn default_server_id(&self) -> arc_swap::Guard<Arc<String>> {
        self.default_server_id.load()
    }

    pub fn offline_message(&self) -> arc_swap::Guard<Arc<String>> {
        self.offline_message.load()
    }

    pub fn is_daemon_connected(&self) -> bool {
        self.daemon_connected.load(Ordering::Acquire)
    }

    pub fn routing_rules(&self) -> arc_swap::Guard<Arc<Vec<RoutingRuleEntry>>> {
        self.routing_rules.load()
    }

    pub fn all_servers(&self) -> Vec<BackendServerInfo> {
        self.servers.iter().map(|r| r.clone()).collect()
    }

    /// First online server (arbitrary order).
    pub fn first_online_server(&self) -> Option<BackendServerInfo> {
        self.servers
            .iter()
            .find(|r| r.online)
            .map(|r| r.clone())
    }

    /// First online server with at least one free slot.
    pub fn first_online_server_with_slots(&self) -> Option<BackendServerInfo> {
        self.servers
            .iter()
            .find(|r| r.online && r.free_slots() > 0)
            .map(|r| r.clone())
    }

    pub fn has_servers(&self) -> bool {
        !self.servers.is_empty()
    }

    pub fn last_update_epoch_ms(&self) -> u64 {
        self.last_update_epoch_ms.load(Ordering::Relaxed)
    }

    // ── Mutation methods ─────────────────────────────────────────────

    pub fn upsert_server(&self, info: BackendServerInfo) {
        self.servers.insert(info.server_id.clone(), info);
        self.touch_update();
    }

    pub fn set_server_online(&self, server_id: &str, online: bool) {
        if let Some(mut entry) = self.servers.get_mut(server_id) {
            entry.online = online;
        }
        self.touch_update();
    }

    pub fn update_server_status(
        &self,
        server_id: &str,
        online: bool,
        player_count: i32,
        bot_count: i32,
        max_players: i32,
    ) {
        if let Some(mut entry) = self.servers.get_mut(server_id) {
            entry.online = online;
            entry.player_count = player_count;
            entry.bot_count = bot_count;
            entry.max_players = max_players;
        }
        self.touch_update();
    }

    pub fn set_default_server_id(&self, id: &str) {
        self.default_server_id.store(Arc::new(id.to_string()));
    }

    pub fn set_offline_message(&self, msg: &str) {
        self.offline_message.store(Arc::new(msg.to_string()));
    }

    pub fn set_routing_rules(&self, rules: Vec<RoutingRuleEntry>) {
        self.routing_rules.store(Arc::new(rules));
        self.touch_update();
    }

    pub fn set_daemon_connected(&self, connected: bool) {
        self.daemon_connected.store(connected, Ordering::Release);
    }

    /// Replace all servers atomically (used for FullConfigUpdate).
    pub fn replace_all_servers(&self, servers: Vec<BackendServerInfo>) {
        self.servers.clear();
        for s in servers {
            self.servers.insert(s.server_id.clone(), s);
        }
        self.touch_update();
    }

    fn touch_update(&self) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.last_update_epoch_ms.store(now, Ordering::Relaxed);
    }
}

impl Default for ProxyState {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ProxyState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyState")
            .field("servers", &self.servers.len())
            .field("daemon_connected", &self.is_daemon_connected())
            .finish()
    }
}
