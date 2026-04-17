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

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use arc_swap::ArcSwap;
use tokio::net::UdpSocket;
use tracing::info;

use crate::config::Config;
use crate::state::ProxyState;
use crate::session::SessionStore;

use connection::daemon_client_loop;

// ── Status enum ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DaemonClientStatus {
    Stopped = 0,
    Connecting = 1,
    Connected = 2,
    Reconnecting = 3,
    Error = 4,
}

impl TryFrom<u8> for DaemonClientStatus {
    type Error = u8;
    fn try_from(b: u8) -> Result<Self, u8> {
        match b {
            0 => Ok(Self::Stopped),
            1 => Ok(Self::Connecting),
            2 => Ok(Self::Connected),
            3 => Ok(Self::Reconnecting),
            4 => Ok(Self::Error),
            other => Err(other),
        }
    }
}

impl std::fmt::Display for DaemonClientStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => write!(f, "stopped"),
            Self::Connecting => write!(f, "connecting"),
            Self::Connected => write!(f, "connected"),
            Self::Reconnecting => write!(f, "reconnecting"),
            Self::Error => write!(f, "error"),
        }
    }
}

// ── Internal report types (used by connection.rs) ─────────────────────

#[derive(Debug)]
pub(crate) enum ClientReport {
    Connect(ClientConnectReport),
    Disconnect(ClientDisconnectReport),
}

#[derive(Debug)]
pub(crate) struct ClientConnectReport {
    pub steam_id_64: String,
    pub client_ip: String,
    pub client_port: u32,
    pub backend_server_id: String,
}

#[derive(Debug)]
pub(crate) struct ClientDisconnectReport {
    pub steam_id_64: String,
}

// ── Handle (shared with proxy, TUI, etc.) ────────────────────────────

/// Thread-safe handle to the daemon gRPC client.
#[derive(Clone)]
pub struct DaemonClientHandle {
    pub(crate) inner: Arc<DaemonClientInner>,
}

pub(crate) struct DaemonClientInner {
    pub state: Arc<ProxyState>,
    pub status: AtomicU8,
    pub stop: AtomicBool,
    pub report_tx: tokio::sync::mpsc::UnboundedSender<ClientReport>,
}

impl DaemonClientHandle {
    pub fn status(&self) -> DaemonClientStatus {
        DaemonClientStatus::try_from(self.inner.status.load(Ordering::Relaxed))
            .unwrap_or(DaemonClientStatus::Stopped)
    }

    pub(crate) fn set_status(&self, s: DaemonClientStatus) {
        self.inner.status.store(s as u8, Ordering::Relaxed);
    }

    pub fn state(&self) -> &Arc<ProxyState> {
        &self.inner.state
    }

    /// Queue a client connect report for the daemon.  Best-effort: if the
    /// channel is closed the report is silently dropped.
    pub fn report_client_connect(
        &self,
        steam_id_64: &str,
        client_ip: &str,
        client_port: u32,
        backend_server_id: &str,
    ) {
        let _ = self.inner.report_tx.send(ClientReport::Connect(ClientConnectReport {
            steam_id_64: steam_id_64.to_string(),
            client_ip: client_ip.to_string(),
            client_port,
            backend_server_id: backend_server_id.to_string(),
        }));
    }

    /// Queue a client disconnect report for the daemon.
    pub fn report_client_disconnect(&self, steam_id_64: &str) {
        let _ = self.inner.report_tx.send(ClientReport::Disconnect(ClientDisconnectReport {
            steam_id_64: steam_id_64.to_string(),
        }));
    }

    pub fn request_stop(&self) {
        self.inner.stop.store(true, Ordering::Release);
    }

    pub(crate) fn is_stop_requested(&self) -> bool {
        self.inner.stop.load(Ordering::Acquire)
    }
}

// ── Spawn ────────────────────────────────────────────────────────────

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
