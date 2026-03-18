//! Source Engine thin proxy — seamless server transfers for GMod.
//!
//! Routes UDP traffic between GMod clients and multiple backend SRCDS
//! servers through a single public address, enabling invisible server
//! transfers without client reconnects.

pub mod config;
pub mod health;
pub mod protocol;
pub mod proxy;
pub mod rate_limiter;
pub mod relay;
pub mod session;
pub mod steam_auth;
pub mod transfer;
pub mod tui;

pub use health::{ServerHealthMap, ServerStatus};
