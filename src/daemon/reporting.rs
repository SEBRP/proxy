use std::sync::Arc;

use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use crate::disconnect::disconnect_one;
use crate::session::{SessionPhase, SessionStore};

/// Disconnect all clients currently routed to a backend that went offline.
/// Skips sessions that are mid-transfer (they're reconnecting to a new backend).
pub async fn disconnect_backend_clients(
    sessions: &SessionStore,
    listener: &Arc<UdpSocket>,
    backend_addr: std::net::SocketAddr,
    backend_name: &str,
) {
    let clients = sessions.sessions_for_backend(backend_addr);
    if clients.is_empty() {
        return;
    }

    let reason = format!("Server '{}' went offline", backend_name);
    warn!(
        "Backend '{}' went offline — disconnecting {} client(s)",
        backend_name,
        clients.len()
    );

    for client_addr in &clients {
        let is_transferring = sessions
            .get_session(client_addr)
            .map(|s| matches!(*s.phase.lock().unwrap(), SessionPhase::Transferring { .. }))
            .unwrap_or(false);
        if is_transferring {
            debug!(
                "Skipping transferring session {} during backend offline disconnect",
                client_addr
            );
            continue;
        }

        disconnect_one(sessions, listener, *client_addr, &reason, "daemon_offline").await;
        info!(
            "Disconnected client {} (backend {} offline)",
            client_addr, backend_name
        );
    }
}
