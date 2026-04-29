use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::net::UdpSocket;

use crate::protocol::build_channel_disconnect;
use crate::session::{Session, SessionStore};

/// Send disconnect packets to both client and backend for a session.
///
/// This only sends the packets; the caller is responsible for removing the
/// session from the store. Used by [`disconnect_all`] and [`disconnect_one`],
/// which handle removal, as well as any other path that needs to send the
/// packets before cleaning up — keeping the seq/ack/challenge logic in one
/// place.
pub async fn disconnect_session(session: &Session, listener: &Arc<UdpSocket>, reason: &str) {
    let out_seq = session
        .channel
        .last_backend_seq
        .load(Ordering::Relaxed)
        .wrapping_add(1);
    let in_ack = session.channel.last_client_seq.load(Ordering::Relaxed);
    let chal = session.channel.channel_challenge.load(Ordering::Relaxed);

    let client_pkt = build_channel_disconnect(out_seq, in_ack, reason, chal);
    let _ = listener.send_to(&client_pkt, session.client_addr).await;

    let backend_pkt = build_channel_disconnect(out_seq, 0, reason, chal);
    let _ = session
        .backend_socket
        .send_to(&backend_pkt, session.backend_addr)
        .await;
}

/// Disconnect every session in the store and remove them all.
/// Used on proxy shutdown.
pub async fn disconnect_all(sessions: &SessionStore, listener: &Arc<UdpSocket>, reason: &str) {
    let clients = sessions.all_client_addrs();
    if clients.is_empty() {
        return;
    }
    tracing::info!("Disconnecting {} client(s): {}", clients.len(), reason);

    for client_addr in &clients {
        if let Some(session) = sessions.get_session(client_addr) {
            disconnect_session(&session, listener, reason).await;
            drop(session);
        }
        sessions.remove(client_addr);
        metrics::counter!("disconnects_total", "reason" => "shutdown").increment(1);
    }
}

/// Disconnect a single session by client address, remove it from the store,
/// and increment the given disconnect reason counter.
pub async fn disconnect_one(
    sessions: &SessionStore,
    listener: &Arc<UdpSocket>,
    client_addr: SocketAddr,
    reason: &str,
    metric_reason: &'static str,
) {
    if let Some(session) = sessions.get_session(&client_addr) {
        disconnect_session(&session, listener, reason).await;
        drop(session);
    }
    sessions.remove(&client_addr);
    metrics::counter!("disconnects_total", "reason" => metric_reason).increment(1);
}
