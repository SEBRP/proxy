use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

use crate::protocol::{
    MAX_PACKET_SIZE, Packet, SeqTranslator, build_channel_disconnect, classify, describe_packet,
    hex_prefix, read_channel_challenge, read_seq, sniff_disconnect,
};
use crate::session::SessionStore;

/// Spawn a backend→client relay task.
///
/// Used for both the initial connection (`SeqTranslator::ZERO`) and
/// post-transfer connections (with a real offset translator).
pub fn spawn_backend_relay(
    backend_socket: Arc<UdpSocket>,
    listener: Arc<UdpSocket>,
    client_addr: SocketAddr,
    expected_backend: SocketAddr,
    sessions: SessionStore,
    last_backend_seq: Arc<AtomicU32>,
    translator: SeqTranslator,
    channel_challenge: Arc<AtomicU32>,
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
            // Tracks whether we exited cleanly (backend disconnect handled)
            // or due to an error (need to notify client + clean up session).
            let mut clean_exit = false;
            loop {
                match backend_socket.recv_from(&mut buf).await {
                    Ok((len, from)) => {
                        let recv_time = Instant::now();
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

                        // Log OOB handshake packets from backend
                        if matches!(classify(pkt), Packet::Oob(_) | Packet::OobUnknown(_)) {
                            tracing::debug!("Backend → {}: {}", client_addr, describe_packet(pkt),);
                        }

                        if sniff_disconnect(pkt) {
                            tracing::info!(
                                "Backend sent disconnect to {} — pkt: {} | hex: [{}] | after {} backend pkts",
                                client_addr,
                                describe_packet(pkt),
                                hex_prefix(pkt, 16),
                                pkt_count,
                            );
                            translator.translate_to_client(pkt);
                            let _ = listener.send_to(pkt, client_addr).await;
                            sessions.remove(&client_addr);
                            metrics::counter!("disconnects_total", "reason" => "backend")
                                .increment(1);
                            clean_exit = true;
                            break;
                        }

                        if matches!(classify(pkt), Packet::Channel) {
                            let raw_seq = read_seq(pkt);
                            last_backend_seq.store(
                                raw_seq.wrapping_add(translator.backend_seq_offset),
                                Ordering::Release,
                            );
                            // Capture the netchannel challenge from the
                            // first packet that carries one (CAS avoids
                            // overwriting once set).
                            if channel_challenge.load(Ordering::Relaxed) == 0 {
                                if let Some(chal) = read_channel_challenge(pkt) {
                                    if channel_challenge.compare_exchange(
                                        0, chal,
                                        Ordering::Release,
                                        Ordering::Relaxed,
                                    ).is_ok() {
                                        tracing::info!(
                                            "Captured channel challenge 0x{:08X} for {} (from backend {})",
                                            chal, client_addr, expected_backend,
                                        );
                                    }
                                }
                            }
                        }

                        translator.translate_to_client(pkt);

                        if let Err(e) = listener.send_to(pkt, client_addr).await {
                            tracing::warn!(
                                "Reverse relay send error for {} after {} pkts: {}",
                                client_addr,
                                pkt_count,
                                e,
                            );
                            break;
                        }
                        metrics::histogram!("packet_relay_seconds", "direction" => "backend_to_client").record(recv_time.elapsed().as_secs_f64());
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

            // Error exit: relay died unexpectedly. Notify client and backend
            // so neither side holds a ghost connection for sv_timeout.
            if !clean_exit && sessions.contains(&client_addr) {
                let out_seq = last_backend_seq.load(Ordering::Relaxed).wrapping_add(1);
                let chal = channel_challenge.load(Ordering::Relaxed);
                let reason = "Connection to backend lost";
                let client_pkt = build_channel_disconnect(out_seq, 0, reason, chal);
                let backend_pkt = build_channel_disconnect(out_seq, 0, reason, translator.backend_challenge);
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
                let out_seq = last_backend_seq.load(Ordering::Relaxed).wrapping_add(1);
                let chal = channel_challenge.load(Ordering::Relaxed);
                let reason = "Internal proxy error";
                let client_pkt = build_channel_disconnect(out_seq, 0, reason, chal);
                let backend_pkt = build_channel_disconnect(out_seq, 0, reason, translator.backend_challenge);
                let _ = listener.send_to(&client_pkt, client_addr).await;
                let _ = backend_socket.send_to(&backend_pkt, expected_backend).await;
                sessions.remove(&client_addr);
                metrics::counter!("disconnects_total", "reason" => "relay_panic").increment(1);
            }
        }
    })
}
