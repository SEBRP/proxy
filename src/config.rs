use std::net::SocketAddr;

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub proxy: ProxyConfig,
    #[serde(rename = "server")]
    pub servers: Vec<ServerConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProxyConfig {
    pub bind: String,
    pub max_players: u32,
    /// Matches Source Engine's `sv_timeout` default (60s). Sessions
    /// mid-transfer are exempt (client isn't sending packets during loading).
    #[serde(default = "default_session_timeout")]
    pub session_timeout: u64,
    #[serde(default = "default_relay_workers")]
    pub relay_workers: u32,
    #[serde(default = "default_health_check_interval")]
    pub health_check_interval: u64,
    #[serde(default = "default_health_check_failures")]
    pub health_check_failures: u32,
    #[serde(default = "default_rate_limit_per_ip")]
    pub rate_limit_per_ip: u32,
    /// HTTP port for Prometheus /metrics endpoint. Disabled when omitted.
    #[serde(default)]
    pub metrics_bind: Option<String>,
    /// Directory for daily log files (`YYYY/MM/DD.log`). Disabled when omitted.
    /// In Docker this is typically mounted as a volume at `/logs`.
    #[serde(default)]
    pub log_dir: Option<String>,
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

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    pub name: String,
    pub address: String,
    #[serde(default)]
    pub default: bool,
    pub max_players: u32,

    /// Optional server password.  When set the proxy **replaces** the
    /// password field inside every `C2S_CONNECT` packet destined for this
    /// backend — both on the initial connection and on transfers.  This
    /// lets you password-protect backends from direct joins while keeping
    /// the proxy seamless for players.
    #[serde(default)]
    pub password: Option<String>,

    /// Pre-parsed SocketAddr (populated during validation, avoids
    /// repeated `.parse()` on the hot path).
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
            let addr: SocketAddr = server.address.parse().map_err(|e| {
                anyhow::anyhow!(
                    "Invalid address '{}' for server '{}': {}",
                    server.address,
                    server.name,
                    e
                )
            })?;
            server.addr = Some(addr);
        }
        Ok(())
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.servers.is_empty() {
            anyhow::bail!("At least one [[server]] must be defined");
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
    #[inline]
    pub fn socket_addr(&self) -> SocketAddr {
        self.addr
            .expect("ServerConfig::addr not resolved — use Config::load()")
    }
}
