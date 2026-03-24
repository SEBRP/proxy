use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use arc_swap::ArcSwap;
use tokio::net::UdpSocket;

use crate::config::Config;
use crate::protocol::{OOB_HEADER, OobType, build_channel_disconnect};
use crate::proxy_state::ProxyState;
use crate::session::SessionStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerStatus {
    Unknown,
    Online,
    Reconnecting,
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

/// Spawn the legacy health checker (used when no daemon is configured).
///
/// Probes each backend via A2S_INFO and updates `ProxyState` server
/// online status.  Disconnects clients when a backend goes offline.
pub fn spawn_health_checker(
    config: Arc<ArcSwap<Config>>,
    sessions: SessionStore,
    listener: Arc<UdpSocket>,
    state: Arc<ProxyState>,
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

        // Track previous status locally for state-machine transitions
        // (Unknown → Online, Online → Reconnecting → Offline).
        let mut prev_status: std::collections::HashMap<String, ServerStatus> =
            std::collections::HashMap::new();

        loop {
            let cfg = config.load();
            let interval = Duration::from_secs(cfg.proxy.health_check_interval.max(1));
            let max_failures = cfg.proxy.health_check_failures.max(1);

            // Prune entries for servers removed during a config hot-reload.
            let known_names: std::collections::HashSet<String> =
                cfg.servers.iter().map(|s| s.name.clone()).collect();
            failure_counts.retain(|name, _| known_names.contains(name));
            prev_status.retain(|name, _| known_names.contains(name));

            tokio::time::sleep(interval).await;

            let mut still_offline_count: usize = 0;

            for server in &cfg.servers {
                let addr = server.socket_addr();
                let alive = probe_backend(&probe_socket, addr).await;

                let prev = prev_status
                    .get(&server.name)
                    .copied()
                    .unwrap_or(ServerStatus::Unknown);

                let count = failure_counts.entry(server.name.clone()).or_insert(0);

                if alive {
                    metrics::counter!("health_checks_total", "server" => server.name.clone(), "result" => "ok").increment(1);

                    if prev != ServerStatus::Online {
                        failure_counts.remove(&server.name);
                        prev_status.insert(server.name.clone(), ServerStatus::Online);
                        state.set_server_online(&server.name, true);
                        tracing::info!("Backend '{}' ({}) is online", server.name, server.address);
                    }
                } else {
                    *count += 1;
                    metrics::counter!("health_checks_total", "server" => server.name.clone(), "result" => "fail").increment(1);

                    if *count >= max_failures {
                        if prev != ServerStatus::Offline {
                            prev_status.insert(server.name.clone(), ServerStatus::Offline);
                            state.set_server_online(&server.name, false);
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
                            still_offline_count += 1;
                        }
                    } else if prev == ServerStatus::Online {
                        prev_status.insert(server.name.clone(), ServerStatus::Reconnecting);
                        tracing::info!(
                            "Backend '{}' ({}) heartbeat failed ({}/{})",
                            server.name,
                            server.address,
                            count,
                            max_failures
                        );
                    } else if prev == ServerStatus::Unknown {
                        prev_status.insert(server.name.clone(), ServerStatus::Offline);
                        state.set_server_online(&server.name, false);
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

            if still_offline_count > 0 {
                tracing::debug!("{} server(s) still offline", still_offline_count);
            }
        }
    })
}

/// A2S_INFO probe — any response means the server is alive.
async fn probe_backend(sock: &UdpSocket, addr: SocketAddr) -> bool {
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
        // Don't kill sessions mid-transfer — the client is reconnecting
        // to a different backend via the retry flow.
        if sessions.is_pending_retry(client_addr) {
            tracing::debug!(
                "Skipping pending-retry session {} during backend disconnect",
                client_addr
            );
            continue;
        }
        if let Some(session) = sessions.get_session(client_addr) {
            let out_seq = session
                .last_backend_seq
                .load(Ordering::Relaxed)
                .wrapping_add(1);
            let in_ack = session.last_client_seq.load(Ordering::Relaxed);
            let chal = session.channel_challenge.load(Ordering::Relaxed);

            let pkt = build_channel_disconnect(out_seq, in_ack, &reason, chal);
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
