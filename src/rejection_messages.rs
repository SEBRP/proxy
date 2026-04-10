//! Rejection messages shown to players when a connection is refused.
//!
//! Templates live here (not in config / not networked) so that operators can
//! tweak the wording per-deployment by editing this single file. Each template
//! supports a small set of `{placeholder}` tokens that are filled at runtime.
//!
//! Supported placeholders:
//!   {proxies}   — newline-separated list of other online proxy ip:ports
//!
//! If the proxy list is empty, the `*_NO_PROXIES` fallback is used instead.

use crate::proxy_state::ProxyState;

/// Shown when all backend game servers are at capacity (no free slots).
pub const BACKENDS_FULL: &str = "All servers are full. Please try again later.";

/// Shown when this proxy is full and other proxies exist.
pub const PROXY_FULL: &str = "\
This proxy is full.\n\
Try one of the other online proxies:\n\
{proxies}";

/// Shown when this proxy is full and no other proxies are online.
pub const PROXY_FULL_NO_PROXIES: &str = "Server is full. Please try again later.";

/// Render the "proxy full" rejection message for the given proxy state.
/// `own_proxy_id` is excluded from the proxy list.
pub fn render_proxy_full(state: &ProxyState, own_proxy_id: &str) -> String {
    let proxies = state.other_proxies();
    let others: Vec<&str> = proxies
        .iter()
        .filter(|p| p.proxy_id != own_proxy_id)
        .map(|p| p.address.as_str())
        .collect();

    if others.is_empty() {
        PROXY_FULL_NO_PROXIES.to_string()
    } else {
        PROXY_FULL.replace("{proxies}", &others.join("\n"))
    }
}
