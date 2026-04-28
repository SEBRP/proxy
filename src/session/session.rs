use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

use crate::constants::HANDSHAKE_DEADLINE;

use super::channel_state::ChannelState;
use super::session_phase::SessionPhase;

pub struct Session {
    pub client_addr: SocketAddr,
    pub backend_addr: SocketAddr,
    pub backend_name: String,
    pub backend_socket: Arc<UdpSocket>,
    pub relay_task: JoinHandle<()>,
    pub connected_at: Instant,
    pub last_activity: Instant,
    pub channel: ChannelState,
    /// Current lifecycle phase.  Mutated by the proxy worker and relay task;
    /// guarded by a `Mutex` so transitions are atomic across both.
    pub phase: Mutex<SessionPhase>,
}

impl Session {
    pub fn new(
        client_addr: SocketAddr,
        backend_addr: SocketAddr,
        backend_name: String,
        backend_socket: Arc<UdpSocket>,
        relay_task: JoinHandle<()>,
        channel: ChannelState,
    ) -> Self {
        let now = Instant::now();
        metrics::gauge!("session_phase_total", "phase" => "handshaking").increment(1.0);
        Self {
            client_addr,
            backend_addr,
            backend_name,
            backend_socket,
            relay_task,
            connected_at: now,
            last_activity: now,
            channel,
            phase: Mutex::new(SessionPhase::Handshaking {
                deadline: now + HANDSHAKE_DEADLINE,
            }),
        }
    }

    /// Transition to a new phase, updating the `session_phase_total` gauge
    /// and `session_phase_transitions_total` counter.
    pub fn transition(&self, new_phase: SessionPhase) {
        let mut guard = self.phase.lock().unwrap();
        Self::transition_inner(&mut guard, new_phase);
    }

    /// If the current phase is `PendingRedirect`, atomically transition to
    /// `Transferring` and return the target server name.  Otherwise return
    /// `None`.  This keeps the conditional check and the metric bookkeeping
    /// under a single lock acquisition — no TOCTOU window.
    pub fn try_start_transfer(&self, deadline: std::time::Instant) -> Option<String> {
        let mut guard = self.phase.lock().unwrap();
        if let SessionPhase::PendingRedirect { ref target, .. } = *guard {
            let target_name = target.clone();
            Self::transition_inner(
                &mut guard,
                SessionPhase::Transferring {
                    target: target_name.clone(),
                    deadline,
                },
            );
            Some(target_name)
        } else {
            None
        }
    }

    /// Shared implementation: update gauges/counters and overwrite the phase.
    fn transition_inner(
        guard: &mut std::sync::MutexGuard<'_, SessionPhase>,
        new_phase: SessionPhase,
    ) {
        let old_label = guard.label();
        let new_label = new_phase.label();
        metrics::gauge!("session_phase_total", "phase" => old_label).decrement(1.0);
        metrics::gauge!("session_phase_total", "phase" => new_label).increment(1.0);
        metrics::counter!("session_phase_transitions_total", "from" => old_label, "to" => new_label)
            .increment(1);
        **guard = new_phase;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.relay_task.abort();
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("client_addr", &self.client_addr)
            .field("backend_addr", &self.backend_addr)
            .field("backend_name", &self.backend_name)
            .field("connected_at", &self.connected_at)
            .field("last_activity", &self.last_activity)
            .field("phase", &self.phase.lock().unwrap().label())
            .finish()
    }
}
