use std::net::{SocketAddr, ToSocketAddrs};

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub proxy: ProxyConfig,
    /// Backend servers — only needed in legacy mode (no `[daemon]`).
    /// When a daemon is configured, server info comes from the daemon
    /// and this section is ignored.
    #[serde(default, rename = "server")]
    pub servers: Vec<ServerConfig>,
    /// Connector daemon connection.  When present, the proxy receives
    /// server list, routing rules, and health status from the daemon
    /// instead of using static `[[server]]` entries and local health
    /// checks.
    #[serde(default)]
    pub daemon: Option<DaemonConfig>,
    /// Optional Steam Game Server registration.  When enabled the proxy
    /// registers itself with Steam so it appears in the server browser.
    /// No actual game server is spawned — the Steamworks SDK handles
    /// heartbeats and A2S query responses directly.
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
    /// Only used in legacy mode (no daemon). Ignored when daemon is configured.
    #[serde(default = "default_health_check_interval")]
    pub health_check_interval: u64,
    /// Only used in legacy mode (no daemon). Ignored when daemon is configured.
    #[serde(default = "default_health_check_failures")]
    pub health_check_failures: u32,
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
    /// Displayed as a popup dialog in GMod. Defaults to a generic offline message.
    /// In daemon mode, this is overridden by the daemon-provided offline_message.
    #[serde(default)]
    pub offline_message: Option<String>,
}

fn default_session_timeout() -> u64 {
    60
}

fn default_relay_workers() -> u32 {
    3
}

fn default_health_check_interval() -> u64 {
    10
}

fn default_health_check_failures() -> u32 {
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

// ── Server config (legacy mode) ──────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    pub name: String,
    pub address: String,
    #[serde(default)]
    pub default: bool,
    pub max_players: u32,

    /// Lets you password-protect backends from direct joins while
    /// keeping the proxy seamless for players.
    #[serde(default)]
    pub password: Option<String>,

    /// Resolved at config load time via DNS. Avoids repeated lookups on the hot path.
    #[serde(skip)]
    pub addr: Option<SocketAddr>,
}

impl Config {
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let mut config: Config = multi_server_common::config::load_config(path)?;
        config.resolve_addresses()?;
        config.validate()?;
        Ok(config)
    }

    pub fn parse(content: &str) -> anyhow::Result<Self> {
        let mut config: Config = toml::from_str(content)
            .map_err(|e| anyhow::anyhow!("Failed to parse config: {}", e))?;
        config.resolve_addresses()?;
        config.validate()?;
        Ok(config)
    }

    fn resolve_addresses(&mut self) -> anyhow::Result<()> {
        for server in &mut self.servers {
            let addr = server
                .address
                .to_socket_addrs()
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to resolve address '{}' for server '{}': {}",
                        server.address,
                        server.name,
                        e
                    )
                })?
                .next()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Address '{}' for server '{}' resolved to no addresses",
                        server.address,
                        server.name,
                    )
                })?;
            server.addr = Some(addr);
        }
        Ok(())
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        // In daemon mode, servers come from the daemon — no static list needed.
        if self.daemon.is_some() {
            return Ok(());
        }

        // Legacy mode: require at least one server with exactly one default.
        if self.servers.is_empty() {
            anyhow::bail!(
                "Either [daemon] must be configured or at least one [[server]] must be defined"
            );
        }

        let default_count = self.servers.iter().filter(|s| s.default).count();
        if default_count == 0 {
            anyhow::bail!("Exactly one server must have default = true");
        }
        if default_count > 1 {
            anyhow::bail!("Only one server can have default = true");
        }

        let mut names = std::collections::HashSet::new();
        for server in &self.servers {
            if !names.insert(&server.name) {
                anyhow::bail!("Duplicate server name: {}", server.name);
            }
        }

        let mut addrs = std::collections::HashSet::new();
        for server in &self.servers {
            if !addrs.insert(&server.address) {
                anyhow::bail!("Duplicate server address: {}", server.address);
            }
        }

        Ok(())
    }

    /// Returns `true` if the proxy should connect to a daemon for
    /// server list and health info (as opposed to using static config).
    pub fn is_daemon_mode(&self) -> bool {
        self.daemon.is_some()
    }

    /// Returns the server marked `default = true`.
    ///
    /// # Panics
    /// Panics if no server has `default = true`.  Only valid in legacy
    /// mode after [`validate()`](Self::validate) succeeds.
    pub fn default_server(&self) -> &ServerConfig {
        self.servers.iter().find(|s| s.default).unwrap()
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

impl ServerConfig {
    /// Returns the resolved socket address.
    ///
    /// # Panics
    /// Panics if addresses have not been resolved yet.  Always use
    /// [`Config::load()`] or [`Config::parse()`] which call
    /// `resolve_addresses()` before returning.
    #[inline]
    pub fn socket_addr(&self) -> SocketAddr {
        self.addr
            .expect("ServerConfig::addr not resolved — use Config::load()")
    }
}
