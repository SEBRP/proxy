use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use arc_swap::ArcSwap;
use dashmap::DashMap;
use tokio::net::UdpSocket;

use crate::config::Config;
use crate::protocol::{OOB_HEADER, OobType, build_channel_disconnect};
use crate::session::SessionStore;

/// Health status of a backend server, updated by the health checker
/// and read by the TUI for display tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerStatus {
    /// Never probed yet (initial state before first health check cycle).
    Unknown,
    /// Last probe succeeded.
    Online,
    /// Probe failed but still retrying (below failure threshold).
    Reconnecting,
    /// Failed `health_check_failures` consecutive probes; clients disconnected.
    Offline,
}

impl std::fmt::Display for ServerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServerStatus::Unknown => write!(f, "unknown"),
            ServerStatus::Online => write!(f, "online"),
            ServerStatus::Reconnecting => write!(f, "reconnecting"),
            ServerStatus::Offline => write!(f, "offline"),
        }
    }
}

/// Shared map of server name → current health status.
pub type ServerHealthMap = Arc<DashMap<String, ServerStatus>>;

pub fn spawn_health_checker(
    config: Arc<ArcSwap<Config>>,
    sessions: SessionStore,
    listener: Arc<UdpSocket>,
    health_map: ServerHealthMap,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let probe_socket = match UdpSocket::bind("0.0.0.0:0").await {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Failed to bind health probe socket: {}", e);
                return;
            }
        };

        let mut failure_counts: std::collections::HashMap<String, u32> =
            std::collections::HashMap::new();

        loop {
            let cfg = config.load();
            let interval = Duration::from_secs(cfg.proxy.health_check_interval.max(1));
            let max_failures = cfg.proxy.health_check_failures.max(1);

            tokio::time::sleep(interval).await;

            let mut retrying_count: usize = 0;

            for server in &cfg.servers {
                let addr = server.socket_addr();
                let alive = probe_backend(&probe_socket, addr).await;

                let prev = health_map
                    .get(&server.name)
                    .map(|v| *v)
                    .unwrap_or(ServerStatus::Unknown);

                let count = failure_counts.entry(server.name.clone()).or_insert(0);

                if alive {
                    metrics::counter!("health_checks_total", "server" => server.name.clone(), "result" => "ok").increment(1);

                    if prev != ServerStatus::Online {
                        failure_counts.remove(&server.name);
                        health_map.insert(server.name.clone(), ServerStatus::Online);
                        tracing::info!("Backend '{}' ({}) is online", server.name, server.address);
                    }
                } else {
                    *count += 1;
                    metrics::counter!("health_checks_total", "server" => server.name.clone(), "result" => "fail").increment(1);

                    if *count >= max_failures {
                        // Threshold reached — transition to Offline, disconnect clients
                        if prev != ServerStatus::Offline {
                            health_map.insert(server.name.clone(), ServerStatus::Offline);
                            failure_counts.remove(&server.name);

                            let clients = sessions.sessions_for_backend(addr);
                            if !clients.is_empty() {
                                tracing::warn!(
                                    "Backend '{}' ({}) is offline — disconnecting {} client(s)",
                                    server.name,
                                    server.address,
                                    clients.len()
                                );
                                disconnect_backend_clients(
                                    &sessions,
                                    &listener,
                                    addr,
                                    &server.name,
                                )
                                .await;
                            }
                        } else {
                            // Already Offline — keep retrying silently
                            retrying_count += 1;
                        }
                    } else if prev == ServerStatus::Online || prev == ServerStatus::Unknown {
                        // First failure(s) — mark as Reconnecting
                        health_map.insert(server.name.clone(), ServerStatus::Reconnecting);
                        tracing::info!(
                            "Backend '{}' ({}) heartbeat failed ({}/{})",
                            server.name,
                            server.address,
                            count,
                            max_failures
                        );
                    } else if prev == ServerStatus::Reconnecting {
                        tracing::debug!(
                            "Backend '{}' ({}) heartbeat failed ({}/{})",
                            server.name,
                            server.address,
                            count,
                            max_failures
                        );
                    }
                }
            }

            if retrying_count > 0 {
                tracing::debug!("Retrying {} offline server(s)", retrying_count);
            }
        }
    })
}

async fn probe_backend(sock: &UdpSocket, addr: SocketAddr) -> bool {
    // A2S_INFO query
    let query = {
        let mut q = Vec::from(OOB_HEADER);
        q.push(OobType::A2sInfo as u8);
        q.extend_from_slice(b"Source Engine Query\0");
        q
    };

    if sock.send_to(&query, addr).await.is_err() {
        return false;
    }

    let mut buf = [0u8; 1500];
    matches!(
        tokio::time::timeout(Duration::from_secs(3), sock.recv_from(&mut buf)).await,
        Ok(Ok(_))
    )
}

async fn disconnect_backend_clients(
    sessions: &SessionStore,
    listener: &Arc<UdpSocket>,
    backend_addr: SocketAddr,
    backend_name: &str,
) {
    let clients = sessions.sessions_for_backend(backend_addr);
    let reason = format!("Server '{}' stopped responding", backend_name);

    for client_addr in &clients {
        if let Some(session) = sessions.get_session(client_addr) {
            let out_seq = session
                .last_backend_seq
                .load(Ordering::Relaxed)
                .wrapping_add(1);
            let in_ack = session.last_client_seq.load(Ordering::Relaxed);

            let pkt = build_channel_disconnect(out_seq, in_ack, &reason);
            let _ = listener.send_to(&pkt, *client_addr).await;
        }

        sessions.remove(client_addr);
        metrics::counter!("disconnects_total", "reason" => "health").increment(1);
        tracing::info!(
            "Disconnected client {} (backend {} down)",
            client_addr,
            backend_name
        );
    }
}
