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

    /// Pre-parsed SocketAddr (populated during validation, avoids
    /// repeated `.parse()` on the hot path).
    #[serde(skip)]
    pub addr: Option<SocketAddr>,
}

impl Config {
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("Failed to read config file {:?}: {}", path, e))?;
        Self::parse(&content)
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
            let addr: SocketAddr = server
                .address
                .parse()
                .map_err(|e| anyhow::anyhow!("Invalid address '{}' for server '{}': {}", server.address, server.name, e))?;
            server.addr = Some(addr);
        }
        Ok(())
    }

    fn validate(&self) -> anyhow::Result<()> {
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
}

impl Config {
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
        self.addr.expect("ServerConfig::addr not resolved — use Config::load()")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_example_config() {
        let toml_str = r#"
            [proxy]
            bind = "0.0.0.0:27015"
            max_players = 128

            [[server]]
            name = "lobby"
            address = "127.0.0.1:27016"
            default = true
            max_players = 32

            [[server]]
            name = "darkrp-1"
            address = "127.0.0.1:27017"
            max_players = 64
        "#;

        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.servers.len(), 2);
        assert_eq!(config.default_server().name, "lobby");
        assert!(config.validate().is_ok());
    }

    #[test]
    fn reject_no_default() {
        let toml_str = r#"
            [proxy]
            bind = "0.0.0.0:27015"
            max_players = 128

            [[server]]
            name = "lobby"
            address = "127.0.0.1:27016"
            max_players = 32
        "#;

        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn hot_reload_swaps_config() {
        let dir = std::env::temp_dir().join("sv_proxy_test_hot_reload");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");

        let v1 = r#"
            [proxy]
            bind = "0.0.0.0:27015"
            max_players = 64

            [[server]]
            name = "lobby"
            address = "127.0.0.1:27016"
            default = true
            max_players = 32
        "#;
        std::fs::write(&path, v1).unwrap();

        let config = Config::load(&path).unwrap();
        let store = arc_swap::ArcSwap::new(std::sync::Arc::new(config));
        assert_eq!(store.load().proxy.max_players, 64);

        let v2 = v1.replace("max_players = 64", "max_players = 128");
        std::fs::write(&path, v2).unwrap();

        Config::hot_reload(&path, &store).unwrap();
        assert_eq!(store.load().proxy.max_players, 128);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hot_reload_keeps_old_on_error() {
        let dir = std::env::temp_dir().join("sv_proxy_test_hot_reload_err");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");

        let valid = r#"
            [proxy]
            bind = "0.0.0.0:27015"
            max_players = 64

            [[server]]
            name = "lobby"
            address = "127.0.0.1:27016"
            default = true
            max_players = 32
        "#;
        std::fs::write(&path, valid).unwrap();

        let config = Config::load(&path).unwrap();
        let store = arc_swap::ArcSwap::new(std::sync::Arc::new(config));

        std::fs::write(&path, "garbage {{{{ not toml").unwrap();
        assert!(Config::hot_reload(&path, &store).is_err());
        assert_eq!(store.load().proxy.max_players, 64, "Old config must survive bad reload");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
