//! gRPC client for the connector daemon.
//!
//! Runs on a dedicated OS thread (same pattern as [`steam_auth`](crate::steam_auth)).
//! Connects to the daemon, calls `RegisterProxy`, then subscribes to a
//! long-lived event stream.  Events update the shared [`ProxyState`].
//!
//! When the daemon is unreachable the proxy keeps using cached state
//! (last-known server list, routing rules, etc.) and reconnects with
//! exponential back-off capped at 5 s.

pub mod connection;
pub mod events;
pub mod reporting;

mod client_report;
mod handle;
mod status;

pub(crate) use client_report::{ClientConnectReport, ClientDisconnectReport, ClientReport};
pub use handle::DaemonClientHandle;
pub(crate) use handle::DaemonClientInner;
pub use status::DaemonClientStatus;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8};

use arc_swap::ArcSwap;
use tokio::net::UdpSocket;
use tracing::info;

use crate::config::Config;
use crate::session::SessionStore;
use crate::state::ProxyState;

use connection::daemon_client_loop;

/// Create the handle and spawn the background gRPC client thread.
pub fn spawn_daemon_client(
    config: Arc<ArcSwap<Config>>,
    state: Arc<ProxyState>,
    sessions: SessionStore,
    listener: Arc<UdpSocket>,
) -> DaemonClientHandle {
    let (report_tx, report_rx) = tokio::sync::mpsc::unbounded_channel();

    // Wire session removal → disconnect reports.
    let (disconnect_tx, mut disconnect_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
    sessions.set_disconnect_tx(disconnect_tx);
    let report_tx_clone = report_tx.clone();
    tokio::spawn(async move {
        while let Some(steam_id) = disconnect_rx.recv().await {
            let _ = report_tx_clone.send(ClientReport::Disconnect(ClientDisconnectReport {
                steam_id_64: steam_id.to_string(),
            }));
        }
    });

    let handle = DaemonClientHandle {
        inner: Arc::new(DaemonClientInner {
            state,
            status: AtomicU8::new(DaemonClientStatus::Stopped as u8),
            stop: AtomicBool::new(false),
            report_tx,
        }),
    };

    let h = handle.clone();
    let rt = tokio::runtime::Handle::current();

    std::thread::Builder::new()
        .name("daemon-client".into())
        .spawn(move || {
            rt.block_on(daemon_client_loop(h, config, sessions, listener, report_rx));
        })
        .expect("Failed to spawn daemon-client thread");

    info!("Daemon client thread spawned");
    handle
}
