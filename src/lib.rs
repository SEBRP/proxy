//! Source Engine thin proxy — seamless server transfers for GMod.
//!
//! Routes UDP traffic between GMod clients and multiple backend SRCDS
//! servers through a single public address, enabling invisible server
//! transfers without client reconnects.

pub mod config;
pub mod daemon_client;
pub mod health;
pub mod protocol;
pub mod proxy;
pub mod proxy_state;
pub mod rate_limiter;
pub mod relay;
pub mod routing;
pub mod session;
pub mod steam_auth;
pub mod transfer;
pub mod tui;

/// Generated gRPC client stubs and message types from `proxy.proto`.
pub mod proto {
    tonic::include_proto!("proxy");
}

pub use health::ServerStatus;
pub use proxy_state::ProxyState;
