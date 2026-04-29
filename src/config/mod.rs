mod daemon_config;
mod proxy_config;
mod steam_auth_config;

pub use daemon_config::{DaemonConfig, DaemonTlsConfig};
pub use proxy_config::ProxyConfig;
pub use steam_auth_config::SteamAuthConfig;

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
