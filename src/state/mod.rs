//! Shared state for the proxy, populated by the daemon gRPC client.

mod backend_server_info;
mod other_proxy;
mod proxy_state;
mod routing_rule_entry;

pub use backend_server_info::BackendServerInfo;
pub use other_proxy::OtherProxy;
pub use proxy_state::ProxyState;
pub use routing_rule_entry::RoutingRuleEntry;
