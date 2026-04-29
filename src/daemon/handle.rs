use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::state::ProxyState;

use super::status::DaemonClientStatus;
use super::{ClientConnectReport, ClientDisconnectReport, ClientReport};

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
        let _ = self
            .inner
            .report_tx
            .send(ClientReport::Connect(ClientConnectReport {
                steam_id_64: steam_id_64.to_string(),
                client_ip: client_ip.to_string(),
                client_port,
                backend_server_id: backend_server_id.to_string(),
            }));
    }

    /// Queue a client disconnect report for the daemon.
    pub fn report_client_disconnect(&self, steam_id_64: &str) {
        let _ = self
            .inner
            .report_tx
            .send(ClientReport::Disconnect(ClientDisconnectReport {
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
