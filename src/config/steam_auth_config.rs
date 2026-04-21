use serde::Deserialize;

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
