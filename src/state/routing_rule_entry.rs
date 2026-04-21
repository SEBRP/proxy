/// Routing rule entry from the daemon.
#[derive(Debug, Clone)]
pub struct RoutingRuleEntry {
    pub steam_id_64: String,
    pub target_server_id: String,
    pub priority: i32,
    pub ttl_seconds: i64,
}
