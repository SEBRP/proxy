use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use anyhow::Result;
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use crate::constants::CONNECT_DEADLINE;
use crate::daemon::DaemonClientHandle;
use crate::protocol::{
    MAX_PACKET_SIZE, OobType, Packet, build_oob_reject_with_challenge, classify, describe_packet,
    extract_steam_id_64_from_packet, hex_prefix, inject_connect_password, oob_type, read_ack,
    read_seq, rewrite_info_port, sniff_disconnect, write_ack,
};
use crate::relay::spawn_backend_relay;
use crate::routing::{self, RouteReason, RoutingState};
use crate::session::{ChannelState, Session, SessionPhase, SessionStore};
use crate::state::ProxyState;

/// Process a packet from a known (already-connected) client.
pub async fn handle_known_client(
    worker_id: usize,
    listener: &Arc<UdpSocket>,
    sessions: &SessionStore,
    state: &Arc<ProxyState>,
    routing: &RoutingState,
    data: &mut [u8],
    src_addr: SocketAddr,
) -> Result<()> {
    if sniff_disconnect(data) {
        let reason = sessions
            .get_session(&src_addr)
            .map(|s| matches!(*s.phase.lock().unwrap(), SessionPhase::Transferring { .. }))
            .unwrap_or(false);

        if reason {
            info!(
                "Client {} disconnected after transfer (expected — reconnecting to new server)",
                src_addr
            );
        } else {
            info!(
                "Client {} sent disconnect — pkt: {} | hex: [{}]",
                src_addr,
                describe_packet(data),
                hex_prefix(data, 16),
            );
        }

        if let Some(backend_socket) = sessions.get_backend_socket(&src_addr) {
            if let Some(backend_addr) = sessions.get_backend_addr(&src_addr) {
                let _ = backend_socket.send_to(data, backend_addr).await;
            }
        }
        sessions.remove(&src_addr);
        let metric_reason = if reason { "transfer" } else { "client" };
        metrics::counter!("disconnects_total", "reason" => metric_reason).increment(1);
        return Ok(());
    }

    let mut pw_injected: Option<Vec<u8>> = None;

    match classify(data) {
        Packet::Oob(OobType::C2sConnect) => {
            debug!(
                "[w{}] {} → backend: {}",
                worker_id,
                src_addr,
                describe_packet(data)
            );

            if let Some(steam_id) = extract_steam_id_64_from_packet(data) {
                debug!("Extracted SteamID64 {} from {}", steam_id, src_addr);
                sessions.set_steam_id(&src_addr, steam_id);
                routing.insert_known_player(src_addr.ip(), steam_id);
                metrics::counter!("steamid_extractions_total", "result" => "ok").increment(1);

                if let Some(session) = sessions.get_session(&src_addr) {
                    if let Some(target) =
                        routing::check_routing_mismatch(steam_id, &session.backend_name, state)
                    {
                        info!(
                            "Routing mismatch for {} (SteamID {}) — current: {}, target: {}",
                            src_addr, steam_id, session.backend_name, target
                        );
                        session.transition(SessionPhase::PendingRedirect {
                            steam_id_64: steam_id,
                            target,
                            deadline: Instant::now() + CONNECT_DEADLINE,
                        });
                    } else {
                        session.transition(SessionPhase::Connecting {
                            steam_id_64: steam_id,
                            deadline: Instant::now() + CONNECT_DEADLINE,
                        });
                    }
                }
            } else {
                warn!(
                    "Failed to extract SteamID64 from {} ({} byte packet) — rejecting",
                    src_addr,
                    data.len(),
                );
                metrics::counter!("steamid_extractions_total", "result" => "fail").increment(1);
                let reject = build_oob_reject_with_challenge(0, "Connection error: invalid auth ticket.");
                let _ = listener.send_to(&reject, src_addr).await;
                sessions.remove(&src_addr);
                metrics::counter!("disconnects_total", "reason" => "invalid_auth_ticket").increment(1);
                return Ok(());
            }

            if let Some(backend_addr) = sessions.get_backend_addr(&src_addr) {
                if let Some(server) = state.get_server_by_addr(backend_addr) {
                    if let Some(ref pw) = server.password {
                        if let Some(pkt) = inject_connect_password(data, pw) {
                            debug!("Injected password for {} → {}", src_addr, server.server_id);
                            pw_injected = Some(pkt);
                            metrics::counter!("password_injections_total").increment(1);
                        }
                    }
                }
            }
        }
        Packet::Oob(_) | Packet::OobUnknown(_) => {
            debug!(
                "[w{}] {} → backend: {}",
                worker_id,
                src_addr,
                describe_packet(data)
            );
        }
        Packet::Channel => {
            if let Some(session) = sessions.get_session(&src_addr) {
                session
                    .channel
                    .last_client_seq
                    .store(read_seq(data), Ordering::Release);
                if matches!(
                    *session.phase.lock().unwrap(),
                    SessionPhase::Transferring { .. }
                ) {
                    let ack = read_ack(data);
                    write_ack(data, ack.wrapping_sub(1));
                }
            }
        }
        Packet::Split | Packet::Unknown => {}
    }

    if let Some(backend_socket) = sessions.get_backend_socket(&src_addr) {
        if let Some(backend_addr) = sessions.get_backend_addr(&src_addr) {
            let send_buf = pw_injected.as_deref().unwrap_or(data);
            backend_socket.send_to(send_buf, backend_addr).await?;
            sessions.touch(&src_addr);
            metrics::counter!("packets_relayed_total", "direction" => "client_to_backend")
                .increment(1);
            metrics::counter!("bytes_relayed_total", "direction" => "client_to_backend")
                .increment(send_buf.len() as u64);
        }
    }

    Ok(())
}

/// Create a new session for `src_addr` and forward the initial A2S_GETCHALLENGE.
#[allow(clippy::too_many_arguments)]
pub async fn create_session(
    worker_id: usize,
    listener: &Arc<UdpSocket>,
    sessions: &SessionStore,
    routing: &RoutingState,
    daemon_client: &Option<DaemonClientHandle>,
    target: crate::state::BackendServerInfo,
    route_reason: RouteReason,
    src_addr: SocketAddr,
    data: &[u8],
) -> Result<()> {
    let backend_addr = target.address;
    let backend_name = target.server_id.clone();

    let backend_socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
    let local_port = backend_socket.local_addr()?.port();

    let channel = ChannelState::new();
    let relay_task = spawn_backend_relay(
        backend_socket.clone(),
        listener.clone(),
        src_addr,
        backend_addr,
        backend_name.clone(),
        sessions.clone(),
        channel.clone(),
        routing.clone(),
        daemon_client.clone(),
    );

    let session = Session::new(
        src_addr,
        backend_addr,
        backend_name.clone(),
        backend_socket.clone(),
        relay_task,
        channel,
    );

    if !sessions.insert(session) {
        // Lost a race: another worker already created a session for this client.
        // The session we just built is dropped here (relay task aborted via Drop).
        return Ok(());
    }

    if route_reason == RouteReason::TransferIntent {
        info!(
            "[w{}] Transfer reconnect {} → backend {} ({}) via :{}",
            worker_id, src_addr, backend_name, backend_addr, local_port
        );
        metrics::counter!("transfer_reconnects_total", "server" => backend_name.clone())
            .increment(1);
    } else {
        info!(
            "[w{}] New client {} → backend {} ({}) via :{} ({})",
            worker_id, src_addr, backend_name, backend_addr, local_port, route_reason
        );
    }
    metrics::counter!("sessions_created_total", "server" => backend_name.clone()).increment(1);

    backend_socket.send_to(data, backend_addr).await?;
    Ok(())
}

/// Forward a stateless A2S query (A2S_PLAYER, A2S_RULES) to the default
/// backend and relay the response.  A2S_INFO is handled separately by the
/// proxy itself when Steam auth is configured.
///
/// If no default server is available the query is silently dropped — the
/// querier sees a normal UDP timeout, identical to an offline server.
///
/// Spawns a background task so the worker can continue processing packets
/// without blocking on the backend's response (up to 2 s timeout).
pub fn handle_stateless_query(
    listener: &Arc<UdpSocket>,
    state: &Arc<ProxyState>,
    query_socket: &Arc<UdpSocket>,
    data: &[u8],
    querier: SocketAddr,
) {
    let Some(default) = state.default_server() else {
        debug!(
            "No default server available for stateless query from {}",
            querier
        );
        return;
    };
    let backend_addr = default.address;

    let listener = listener.clone();
    let query_socket = query_socket.clone();
    let data = data.to_vec();

    tokio::spawn(async move {
        if let Err(e) = query_socket.send_to(&data, backend_addr).await {
            debug!("Failed to forward query to backend: {}", e);
            metrics::counter!("query_socket_errors_total").increment(1);
            return;
        }

        let mut resp_buf = [0u8; MAX_PACKET_SIZE];
        let proxy_port = listener.local_addr().map(|a| a.port()).unwrap_or(0);

        match tokio::time::timeout(
            std::time::Duration::from_secs(2),
            query_socket.recv_from(&mut resp_buf),
        )
        .await
        {
            Ok(Ok((len, _from))) => {
                if oob_type(&resp_buf[..len]) == Some(OobType::S2cInfo) {
                    rewrite_info_port(&mut resp_buf[..len], proxy_port);
                }
                if let Err(e) = listener.send_to(&resp_buf[..len], querier).await {
                    debug!("Failed to relay query response to {}: {}", querier, e);
                }
                metrics::counter!("queries_relayed_total").increment(1);
            }
            Ok(Err(e)) => {
                debug!("Query relay recv error: {}", e);
                metrics::counter!("query_socket_errors_total").increment(1);
            }
            Err(_) => {
                debug!("Query relay timeout for {} from {}", backend_addr, querier);
            }
        }
    });
}
