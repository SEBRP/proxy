use std::net::SocketAddr;

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct ProxyConfig {
    pub bind: SocketAddr,
    pub max_players: u32,
    /// Matches Source Engine's `sv_timeout` default (60s). Mid-transfer
    /// sessions are exempt since the client can't send packets during loading.
    #[serde(default = "default_session_timeout")]
    pub session_timeout: u64,
    #[serde(default = "default_relay_workers")]
    pub relay_workers: u32,
    #[serde(default = "default_rate_limit_per_ip")]
    pub rate_limit_per_ip: u32,
    /// How long (in seconds) a transfer intent stays valid after the proxy
    /// sends the retry command. The client must reconnect within this window
    /// to be routed to the target backend. Must be ≥ `TRANSFER_DEADLINE`
    /// (30 s) so the intent outlives the `Transferring` session. Defaults to 30 s.
    #[serde(default = "default_transfer_intent_ttl")]
    pub transfer_intent_ttl: u64,
    /// HTTP port for Prometheus /metrics endpoint. Disabled when omitted.
    #[serde(default)]
    pub metrics_bind: Option<SocketAddr>,
    /// Message shown to clients who try to connect when all backends are offline.
    /// Displayed as a popup dialog in GMod. Overridden by the daemon-provided
    /// offline_message once connected.
    #[serde(default)]
    pub offline_message: Option<String>,
}

fn default_session_timeout() -> u64 {
    60
}

fn default_relay_workers() -> u32 {
    3
}

fn default_rate_limit_per_ip() -> u32 {
    3
}

fn default_transfer_intent_ttl() -> u64 {
    30
}
