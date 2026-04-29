//! Source Engine thin proxy — seamless server transfers for GMod.
//!
//! Routes UDP traffic between GMod clients and multiple backend SRCDS
//! servers through a single public address, enabling invisible server
//! transfers without client reconnects.

pub mod app;
pub mod config;
pub mod constants;
pub mod daemon;
pub mod disconnect;
pub mod protocol;
pub mod proxy;
pub mod rate_limiter;
pub mod rejection_messages;
pub mod relay;
pub mod retry_send;
pub mod routing;
pub mod session;
pub mod state;
pub mod steam_auth;
pub mod transfer;
pub mod tui;

/// Generated gRPC client stubs and message types from `proxy.proto`.
pub mod proto {
    tonic::include_proto!("proxy");
}

pub use state::ProxyState;
