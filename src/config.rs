use std::net::SocketAddr;

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub proxy: ProxyConfig,
    /// Connector daemon connection.
    pub daemon: DaemonConfig,
    /// Optional Steam Game Server registration.  When enabled the proxy
    /// registers itself with Steam so it appears in the server browser.
    #[serde(default)]
    pub steam_auth: Option<SteamAuthConfig>,
}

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
    /// to be routed to the target backend. Defaults to 15 s.
    #[serde(default = "default_transfer_intent_ttl")]
    pub transfer_intent_ttl: u64,
    /// HTTP port for Prometheus /metrics endpoint. Disabled when omitted.
    #[serde(default)]
    pub metrics_bind: Option<SocketAddr>,
    /// Directory for daily log files (`YYYY/MM/DD.log`). Disabled when omitted.
    /// In Docker this is typically mounted as a volume at `/logs`.
    #[serde(default)]
    pub log_dir: Option<String>,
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
    15
}

// ── Daemon config ────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct DaemonConfig {
    /// Daemon gRPC address (e.g. `"127.0.0.1:50052"`).
    pub address: String,
    /// Unique identifier for this proxy instance.
    pub proxy_id: String,
    /// Public address (ip:port) players use to connect to this proxy.
    /// Sent to the daemon so other proxies and game servers can reference it
    /// in rejection messages (e.g. "try connecting to 1.2.3.4:27015 instead").
    pub public_address: String,
    /// TLS configuration. When omitted, connects without TLS (for
    /// local Docker networks).
    #[serde(default)]
    pub tls: Option<DaemonTlsConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DaemonTlsConfig {
    /// Path to the CA certificate (PEM) that signed the daemon's cert.
    pub ca_cert: String,
    /// Path to the proxy's client certificate (PEM).
    pub cert: String,
    /// Path to the proxy's private key (PEM).
    pub key: String,
    /// Expected server name in the daemon's certificate.
    pub server_name: String,
}

// ── Steam auth config ────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct SteamAuthConfig {
    /// Game Server Login Token — obtain from
    /// <https://steamcommunity.com/dev/managegameservers> with App ID 4000.
    pub gslt: String,

    /// Server hostname shown in the Steam browser.
    /// Supports placeholders:
    ///   `{players}`     — current connected player count
    ///   `{max_players}` — proxy `max_players` value
    ///
    /// Example: `"My Server [{players}/{max_players}]"`
    #[serde(default = "default_hostname")]
    pub hostname: String,

    /// Map name shown in the browser (e.g. `"gm_construct"`).
    #[serde(default = "default_map")]
    pub map: String,

    /// Gamemode shown in the browser.
    #[serde(default = "default_gamemode")]
    pub gamemode: String,

    /// Max players reported to Steam. Defaults to `proxy.max_players`.
    /// When omitted, the value from `[proxy]` is used at runtime.
    #[serde(default)]
    pub max_players: Option<u32>,

    /// Game version string reported to the Steam master servers.
    /// Must match the current GMod version or the server will appear
    /// as "outdated" in the browser.  Find the correct value by running
    /// `version` in a vanilla GMod server console (e.g. `"2024.10.01"`).
    #[serde(default = "default_game_version")]
    pub version: String,

    /// ISO 3166-1 alpha-2 country code (e.g. `"de"`, `"us"`).
    /// Sets the country flag shown next to the server name in the
    /// GMod server browser via `sv_location`.
    #[serde(default)]
    pub sv_location: Option<String>,

    /// Loading screen URL shown to clients while connecting.
    #[serde(default)]
    pub sv_loadingurl: Option<String>,
}

fn default_hostname() -> String {
    "sv-proxy [{players}/{max_players}]".to_string()
}

fn default_map() -> String {
    "gm_construct".to_string()
}

fn default_gamemode() -> String {
    "sandbox".to_string()
}

fn default_game_version() -> String {
    "1".to_string()
}

impl SteamAuthConfig {
    /// Resolve the hostname template, substituting placeholders with
    /// live values.
    pub fn resolve_hostname(&self, players: u32, max_players: u32) -> String {
        self.hostname
            .replace("{players}", &players.to_string())
            .replace("{max_players}", &max_players.to_string())
    }

    /// Effective max_players — falls back to the proxy-level value.
    pub fn effective_max_players(&self, proxy_max: u32) -> u32 {
        self.max_players.unwrap_or(proxy_max)
    }
}

impl Config {
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let config: Config = multi_server_common::config::load_config(path)?;
        Ok(config)
    }

    pub fn parse(content: &str) -> anyhow::Result<Self> {
        let config: Config = toml::from_str(content)
            .map_err(|e| anyhow::anyhow!("Failed to parse config: {}", e))?;
        Ok(config)
    }

    /// Attempt to reload a config file into an existing `ArcSwap`. On
    /// success the new config is swapped in atomically and `Ok(())` is
    /// returned. On failure the old config remains active and the error
    /// is returned (caller should log it).
    pub fn hot_reload(
        path: &std::path::Path,
        store: &arc_swap::ArcSwap<Config>,
    ) -> anyhow::Result<()> {
        let new = Self::load(path)?;
        store.store(std::sync::Arc::new(new));
        Ok(())
    }
}
