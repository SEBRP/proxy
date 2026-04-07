//! Shared state for the proxy, populated by the daemon gRPC client.
//! All query methods are lock-free for the hot path (packet relay).

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use arc_swap::ArcSwap;
use dashmap::DashMap;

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

/// Minimum number of slots always reserved for bots on every game server.
/// The proxy will never route players into these slots, even if fewer bots
/// are actually present.  Adjust once real-world bot counts are known.
const BOT_SLOT_RESERVE: i32 = 15;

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

/// Another proxy instance in the network (used for rejection messages).
#[derive(Debug, Clone)]
pub struct OtherProxy {
    pub proxy_id: String,
    pub address: String,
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
    /// Other proxies in the network (excluding self).
    other_proxies: ArcSwap<Vec<OtherProxy>>,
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
            other_proxies: ArcSwap::new(Arc::new(Vec::new())),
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

    pub fn other_proxies(&self) -> arc_swap::Guard<Arc<Vec<OtherProxy>>> {
        self.other_proxies.load()
    }

    pub fn all_servers(&self) -> Vec<BackendServerInfo> {
        self.servers.iter().map(|r| r.clone()).collect()
    }

    /// First known server (arbitrary order).
    pub fn first_server(&self) -> Option<BackendServerInfo> {
        self.servers.iter().next().map(|r| r.clone())
    }

    /// First known server with at least one free slot.
    pub fn first_server_with_slots(&self) -> Option<BackendServerInfo> {
        self.servers
            .iter()
            .find(|r| r.free_slots() > 0)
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

    pub fn remove_server(&self, server_id: &str) -> Option<BackendServerInfo> {
        let removed = self.servers.remove(server_id).map(|(_, v)| v);
        if removed.is_some() {
            self.touch_update();
        }
        removed
    }

    pub fn update_server_status(
        &self,
        server_id: &str,
        player_count: i32,
        bot_count: i32,
        max_players: i32,
    ) {
        if let Some(mut entry) = self.servers.get_mut(server_id) {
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

    pub fn set_other_proxies(&self, proxies: Vec<OtherProxy>) {
        self.other_proxies.store(Arc::new(proxies));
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
