use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

use crate::daemon::DaemonClientHandle;
use crate::disconnect::disconnect_one;
use crate::protocol::{
    MAX_PACKET_SIZE, Packet, build_retry_command, classify,
    describe_packet, hex_prefix, read_channel_challenge, read_seq, sniff_disconnect, write_seq,
};
use crate::routing::RoutingState;
use crate::session::{ChannelState, SessionPhase, SessionStore, TRANSFER_DEADLINE};

/// How many copies of the redirect retry packet to send (UDP loss tolerance).
const REDIRECT_RETRY_COPIES: u32 = 3;
const REDIRECT_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

async fn send_disconnect_and_cleanup(
    sessions: &SessionStore,
    listener: &UdpSocket,
    backend_socket: &UdpSocket,
    client_addr: SocketAddr,
    expected_backend: SocketAddr,
    last_backend_seq: u32,
    channel_challenge: u32,
    reason: &str,
    metric_reason: &'static str,
) {
    let out_seq = last_backend_seq.wrapping_add(1);
    let client_pkt = build_channel_disconnect(out_seq, 0, reason, channel_challenge);
    let backend_pkt = build_channel_disconnect(out_seq, 0, reason, channel_challenge);
    let _ = listener.send_to(&client_pkt, client_addr).await;
    let _ = backend_socket.send_to(&backend_pkt, expected_backend).await;
    sessions.remove(&client_addr);
    metrics::counter!("disconnects_total", "reason" => metric_reason).increment(1);
}

pub fn spawn_backend_relay(
    backend_socket: Arc<UdpSocket>,
    listener: Arc<UdpSocket>,
    client_addr: SocketAddr,
    expected_backend: SocketAddr,
    backend_name: String,
    sessions: SessionStore,
    channel: ChannelState,
    routing: RoutingState,
    daemon_client: Option<DaemonClientHandle>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        tracing::debug!(
            "Relay task started for {} (backend {})",
            client_addr,
            expected_backend
        );
        let result = std::panic::AssertUnwindSafe(async {
            let mut buf = [0u8; MAX_PACKET_SIZE];
            let mut pkt_count: u64 = 0;
            let mut clean_exit = false;
            loop {
                match backend_socket.recv_from(&mut buf).await {
                    Ok((len, from)) => {
                        if from != expected_backend {
                            tracing::debug!(
                                "Dropping packet from unexpected source {} on relay for {}",
                                from,
                                client_addr
                            );
                            continue;
                        }
                        let pkt = &mut buf[..len];
                        pkt_count += 1;

                        if matches!(classify(pkt), Packet::Oob(_) | Packet::OobUnknown(_)) {
                            tracing::debug!("Backend -> {}: {}", client_addr, describe_packet(pkt),);
                        }

                        if sniff_disconnect(pkt) {
                            tracing::info!(
                                "Backend sent disconnect to {} -- pkt: {} | hex: [{}] | after {} backend pkts",
                                client_addr,
                                describe_packet(pkt),
                                hex_prefix(pkt, 16),
                                pkt_count,
                            );
                            // Forward the backend's own disconnect packet verbatim, then clean up.
                            let _ = listener.send_to(pkt, client_addr).await;
                            sessions.remove(&client_addr);
                            metrics::counter!("disconnects_total", "reason" => "backend").increment(1);
                            clean_exit = true;
                            break;
                        }

                        if matches!(classify(pkt), Packet::Channel) {
                            let raw_seq = read_seq(pkt);
                            channel.last_backend_seq.store(raw_seq, Ordering::Release);

                            // Capture the netchannel challenge from the
                            // first packet that carries one.
                            if channel.channel_challenge.load(Ordering::Relaxed) == 0 {
                                if let Some(chal) = read_channel_challenge(pkt) {
                                    if channel.channel_challenge.compare_exchange(
                                        0, chal,
                                        Ordering::Release,
                                        Ordering::Relaxed,
                                    ).is_ok() {
                                        tracing::info!(
                                            "Captured channel challenge 0x{:08X} for {} (from backend {})",
                                            chal, client_addr, expected_backend,
                                        );

                                        // Atomically check PendingRedirect and transition to
                                        // Transferring under a single lock acquisition, so no
                                        // concurrent handler can change the phase in between.
                                        let pending_redirect_target =
                                            if let Some(session) = sessions.get_session(&client_addr) {
                                                let mut phase = session.phase.lock().unwrap();
                                                if let SessionPhase::PendingRedirect { ref target, .. } = *phase {
                                                    let target_name = target.clone();
                                                    let old_label = phase.label();
                                                    let new_phase = SessionPhase::Transferring {
                                                        target: target_name.clone(),
                                                        deadline: std::time::Instant::now() + TRANSFER_DEADLINE,
                                                    };
                                                    let new_label = new_phase.label();
                                                    metrics::gauge!("session_phase_total", "phase" => old_label).decrement(1.0);
                                                    metrics::gauge!("session_phase_total", "phase" => new_label).increment(1.0);
                                                    metrics::counter!("session_phase_transitions_total", "from" => old_label, "to" => new_label).increment(1);
                                                    *phase = new_phase;
                                                    Some(target_name)
                                                } else {
                                                    None
                                                }
                                            } else {
                                                None
                                            };

                                        if let Some(target_name) = pending_redirect_target {
                                            tracing::info!(
                                                "Redirect triggered for {} → {} (challenge captured)",
                                                client_addr, target_name
                                            );
                                            sessions.set_transfer_intent(
                                                client_addr.ip(),
                                                target_name.clone(),
                                            );
                                            let client_seq = channel.last_client_seq.load(Ordering::Acquire);
                                            let retry_seq = raw_seq.wrapping_add(1);
                                            let retry_pkt = build_retry_command(retry_seq, client_seq, chal);

                                            channel.pending_retry.store(true, Ordering::Release);
                                            for i in 0..REDIRECT_RETRY_COPIES {
                                                let _ = listener.send_to(&retry_pkt, client_addr).await;
                                                if i + 1 < REDIRECT_RETRY_COPIES {
                                                    tokio::time::sleep(REDIRECT_RETRY_INTERVAL).await;
                                                }
                                            }
                                            metrics::counter!("routing_redirects_total", "target" => target_name)
                                                .increment(1);
                                        }
                                    }
                                }
                            }

                            // Report client connect to the daemon once we see
                            // the first channel packet and have a SteamID.
                            // Decoupled from challenge capture — the challenge
                            // flag may not be present on early packets.
                            if !channel.connect_reported.load(Ordering::Acquire) {
                                let sid = channel.steam_id_64.load(Ordering::Acquire);
                                if sid != 0 {
                                    let should_report =
                                        if let Some(session) = sessions.get_session(&client_addr) {
                                            let phase = session.phase.lock().unwrap();
                                            matches!(*phase, SessionPhase::Connecting { .. })
                                        } else {
                                            false
                                        };

                                    if should_report {
                                        let c2p = sessions
                                            .get_session(&client_addr)
                                            .map(|s| s.connected_at.elapsed().as_secs_f64());
                                        if let Some(secs) = c2p {
                                            metrics::histogram!("connect_to_play_seconds").record(secs);
                                        }

                                        tracing::info!(
                                            "Client {} connected: SteamID {} → {} (reporting to daemon)",
                                            client_addr, sid, backend_name,
                                        );
                                        routing.insert_known_player(client_addr.ip(), sid);

                                        if let Some(session) = sessions.get_session(&client_addr) {
                                            session.transition(SessionPhase::Active);
                                        }

                                        if let Some(ref dc) = daemon_client {
                                            dc.report_client_connect(
                                                &sid.to_string(),
                                                &client_addr.ip().to_string(),
                                                client_addr.port() as u32,
                                                &backend_name,
                                            );
                                        }
                                    }
                                }
                            }

                            // Post-injection fixup: Backend->Client SEQ must
                            // be incremented by 1 to maintain continuity with
                            // the injected retry packet.
                            if channel.pending_retry.load(Ordering::Acquire) {
                                let seq = read_seq(pkt);
                                write_seq(pkt, seq.wrapping_add(1));
                            }
                        }

                        if let Err(e) = listener.send_to(pkt, client_addr).await {
                            tracing::warn!(
                                "Reverse relay send error for {} after {} pkts: {}",
                                client_addr,
                                pkt_count,
                                e,
                            );
                            break;
                        }
                        metrics::counter!("packets_relayed_total", "direction" => "backend_to_client").increment(1);
                        metrics::counter!("bytes_relayed_total", "direction" => "backend_to_client").increment(len as u64);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Reverse relay recv error for {} after {} pkts: {}",
                            client_addr,
                            pkt_count,
                            e,
                        );
                        break;
                    }
                }
            }

            if !clean_exit && sessions.contains(&client_addr) {
                let out_seq = channel.last_backend_seq.load(Ordering::Relaxed).wrapping_add(1);
                let chal = channel.channel_challenge.load(Ordering::Relaxed);
                let reason = "Connection to backend lost";
                let client_pkt = build_channel_disconnect(out_seq, 0, reason, chal);
                let backend_pkt = build_channel_disconnect(out_seq, 0, reason, chal);
                let _ = listener.send_to(&client_pkt, client_addr).await;
                let _ = backend_socket.send_to(&backend_pkt, expected_backend).await;
                sessions.remove(&client_addr);
                metrics::counter!("disconnects_total", "reason" => "relay_error").increment(1);
            }

            tracing::debug!(
                "Relay task for {} exiting (relayed {} backend packets)",
                client_addr,
                pkt_count,
            );
        });
        if let Err(panic) = futures::FutureExt::catch_unwind(result).await {
            let msg = panic
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic.downcast_ref::<String>().map(|s| s.as_str()))
                .unwrap_or("unknown");
            tracing::error!("Relay task for {} panicked: {}", client_addr, msg);
            metrics::counter!("relay_panics_total").increment(1);
            if sessions.contains(&client_addr) {
                let out_seq = channel.last_backend_seq.load(Ordering::Relaxed).wrapping_add(1);
                let chal = channel.channel_challenge.load(Ordering::Relaxed);
                let reason = "Internal proxy error";
                let client_pkt = build_channel_disconnect(out_seq, 0, reason, chal);
                let backend_pkt = build_channel_disconnect(out_seq, 0, reason, chal);
                let _ = listener.send_to(&client_pkt, client_addr).await;
                let _ = backend_socket.send_to(&backend_pkt, expected_backend).await;
                sessions.remove(&client_addr);
                metrics::counter!("disconnects_total", "reason" => "relay_panic").increment(1);
            }
        }
    })
}
