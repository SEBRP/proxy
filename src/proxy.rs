use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use arc_swap::ArcSwap;
use dashmap::DashMap;
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::protocol;
use crate::session::{Session, SessionStore};

const MAX_PACKET_SIZE: usize = 1500;

const RATE_LIMITER_CLEANUP_INTERVAL: Duration = Duration::from_secs(30);
const RATE_LIMITER_ENTRY_TTL: Duration = Duration::from_secs(60);


pub struct RateLimiter {
    entries: DashMap<IpAddr, RateWindow>,
    limit: u32,
}

struct RateWindow {
    count: u32,
    window_start: Instant,
}

impl RateLimiter {
    pub fn new(limit: u32) -> Self {
        Self {
            entries: DashMap::new(),
            limit,
        }
    }

    pub fn check(&self, ip: IpAddr) -> bool {
        if self.limit == 0 {
            return true;
        }
        let now = Instant::now();
        let mut entry = self.entries.entry(ip).or_insert_with(|| RateWindow {
            count: 0,
            window_start: now,
        });

        // Reset window if expired (>= 1 second elapsed)
        if now.duration_since(entry.window_start) >= Duration::from_secs(1) {
            entry.count = 1;
            entry.window_start = now;
            return true;
        }

        entry.count += 1;
        entry.count <= self.limit
    }

    pub fn cleanup(&self, max_age: Duration) {
        let now = Instant::now();
        self.entries
            .retain(|_, v| now.duration_since(v.window_start) < max_age);
    }

    pub fn tracked_ips(&self) -> usize {
        self.entries.len()
    }
}

pub struct Proxy {
    config: Arc<ArcSwap<Config>>,
    sessions: SessionStore,
    listener: Arc<UdpSocket>,
    query_socket: Arc<UdpSocket>,
    rate_limiter: Arc<RateLimiter>,
}

impl Proxy {
    pub async fn new(config: Arc<ArcSwap<Config>>, sessions: SessionStore) -> Result<Self> {
        let cfg = config.load();
        let bind_addr: SocketAddr = cfg.proxy.bind.parse()?;
        let listener = UdpSocket::bind(bind_addr).await?;
        let query_socket = UdpSocket::bind("0.0.0.0:0").await?;
        let rate_limiter = Arc::new(RateLimiter::new(cfg.proxy.rate_limit_per_ip));
        info!("Proxy listening on {} (rate limit: {}/s per IP)", bind_addr, cfg.proxy.rate_limit_per_ip);

        Ok(Self {
            config,
            sessions,
            listener: Arc::new(listener),
            query_socket: Arc::new(query_socket),
            rate_limiter,
        })
    }

    pub fn listener(&self) -> Arc<UdpSocket> {
        self.listener.clone()
    }

    pub async fn run(&self) -> Result<()> {
        let worker_count = self.config.load().proxy.relay_workers.max(1) as usize;
        info!("Spawning {} relay worker(s)", worker_count);

        let mut join_set = tokio::task::JoinSet::new();

        // Periodic rate limiter cleanup
        let rl = self.rate_limiter.clone();
        join_set.spawn(async move {
            loop {
                tokio::time::sleep(RATE_LIMITER_CLEANUP_INTERVAL).await;
                rl.cleanup(RATE_LIMITER_ENTRY_TTL);
            }
        });

        for id in 0..worker_count {
            let listener = self.listener.clone();
            let sessions = self.sessions.clone();
            let config = self.config.clone();
            let query_socket = self.query_socket.clone();
            let rate_limiter = self.rate_limiter.clone();
            join_set.spawn(async move {
                if let Err(e) = Self::relay_worker(id, listener, sessions, config, query_socket, rate_limiter).await {
                    tracing::error!("Relay worker {} exited with error: {}", id, e);
                }
            });
        }

        // Wait for any worker to exit
        join_set.join_next().await;
        Ok(())
    }

    async fn relay_worker(
        id: usize,
        listener: Arc<UdpSocket>,
        sessions: SessionStore,
        config: Arc<ArcSwap<Config>>,
        query_socket: Arc<UdpSocket>,
        rate_limiter: Arc<RateLimiter>,
    ) -> Result<()> {
        let mut buf = [0u8; MAX_PACKET_SIZE];

        loop {
            let (len, src_addr) = listener.recv_from(&mut buf).await?;
            let data = &mut buf[..len];

            // ── Known client ───────────────────────────────────────────────────
            if sessions.contains(&src_addr) {
                if sessions.is_transferring(&src_addr) {
                    debug!("[w{}] Dropping packet from {} during transfer ({})", id, src_addr, protocol::describe_packet(data));
                    continue;
                }

                if protocol::sniff_disconnect(data) {
                    info!(
                        "Client {} sent disconnect — pkt: {} | hex: [{}]",
                        src_addr,
                        protocol::describe_packet(data),
                        protocol::hex_prefix(data, 16),
                    );
                    sessions.remove(&src_addr);
                    metrics::counter!("disconnects_total", "reason" => "client").increment(1);
                    continue;
                }

                // Log OOB handshake packets from client (C2S_CONNECT, etc.)
                if protocol::is_oob(data) {
                    debug!(
                        "[w{}] {} → backend: {}",
                        id, src_addr, protocol::describe_packet(data),
                    );
                }

                // Track client outgoing sequence (for transfer engine)
                if protocol::is_channel(data) {
                    if let Some(session) = sessions.get_session(&src_addr) {
                        session
                            .last_client_seq
                            .store(protocol::read_seq(data), Ordering::Release);

                        let translator = *session.seq_translator.lock().unwrap();
                        translator.translate_to_backend(data);
                    }
                }

                if protocol::is_oob(data) && protocol::oob_type(data) == protocol::C2S_CONNECT {
                    if let Some(payload) = protocol::extract_connect_payload(data) {
                        debug!("Cached connect payload for {} ({} bytes)", src_addr, payload.len());
                        sessions.set_cached_connect(&src_addr, payload);
                    }
                }

                if let Some(backend_socket) = sessions.get_backend_socket(&src_addr) {
                    if let Some(backend_addr) = sessions.get_backend_addr(&src_addr) {
                        backend_socket.send_to(data, backend_addr).await?;
                        sessions.touch(&src_addr);
                        metrics::counter!("packets_relayed_total", "direction" => "client_to_backend").increment(1);
                        metrics::counter!("bytes_relayed_total", "direction" => "client_to_backend").increment(len as u64);
                    }
                }
                continue;
            }

            // ── Unknown source ───────────────────────────────────────────────

            // A2S_INFO, A2S_PLAYER, A2S_RULES: forward statelessly.
            if protocol::is_query(data) {
                Self::handle_stateless_query(&listener, &config, &query_socket, data, src_addr).await;
                metrics::counter!("queries_forwarded_total").increment(1);
                continue;
            }

            // Only create a session for A2S_GETCHALLENGE (real handshake start).
            if !protocol::is_connection_start(data) {
                debug!(
                    "Dropping non-handshake packet from unknown source {} (len={}, first_byte=0x{:02X})",
                    src_addr, len, data.first().copied().unwrap_or(0)
                );
                continue;
            }

            if !rate_limiter.check(src_addr.ip()) {
                debug!("Rate-limited A2S_GETCHALLENGE from {} — dropping", src_addr);
                metrics::counter!("rate_limited_total").increment(1);
                continue;
            }

            // ── New client connection ──────────────────────────────────
            let cfg = config.load();
            let default_server = cfg.default_server();
            let backend_addr = default_server.socket_addr();
            let backend_name = default_server.name.clone();

            if sessions.active_count() as u32 >= cfg.proxy.max_players {
                warn!(
                    "Rejecting connection from {} — max_players ({}) reached",
                    src_addr, cfg.proxy.max_players
                );
                continue;
            }

            let backend_socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
            let local_port = backend_socket.local_addr()?.port();

            let relay_task = {
                let backend_socket = backend_socket.clone();
                let listener = listener.clone();
                let client_addr = src_addr;
                let sessions = sessions.clone();
                let expected_backend = backend_addr;
                tokio::spawn(async move {
                    tracing::debug!("Relay task started for {} (backend {})", client_addr, expected_backend);
                    let result = std::panic::AssertUnwindSafe(async {
                        let mut buf = [0u8; MAX_PACKET_SIZE];
                        let mut backend_pkt_count: u64 = 0;
                        loop {
                            match backend_socket.recv_from(&mut buf).await {
                                Ok((len, from)) => {
                                    if from != expected_backend {
                                        tracing::debug!(
                                            "Dropping packet from unexpected source {} on relay for {}",
                                            from, client_addr
                                        );
                                        continue;
                                    }
                                    let pkt = &mut buf[..len];
                                    backend_pkt_count += 1;

                                    // Log OOB handshake packets from backend
                                    if protocol::is_oob(pkt) {
                                        tracing::debug!(
                                            "Backend → {}: {}",
                                            client_addr, protocol::describe_packet(pkt),
                                        );
                                    }

                                    if protocol::sniff_disconnect(pkt) {
                                        tracing::info!(
                                            "Backend sent disconnect to {} — pkt: {} | hex: [{}] | after {} backend pkts",
                                            client_addr,
                                            protocol::describe_packet(pkt),
                                            protocol::hex_prefix(pkt, 16),
                                            backend_pkt_count,
                                        );
                                        let _ = listener.send_to(pkt, client_addr).await;
                                        sessions.remove(&client_addr);
                                        metrics::counter!("disconnects_total", "reason" => "backend").increment(1);
                                        break;
                                    }

                                    if protocol::is_channel(pkt) {
                                        if let Some(session) = sessions.get_session(&client_addr) {
                                            session.last_backend_seq.store(
                                                protocol::read_seq(pkt),
                                                Ordering::Release,
                                            );
                                        }
                                    }

                                    if let Err(e) = listener.send_to(pkt, client_addr).await {
                                        tracing::warn!(
                                            "Reverse relay send error for {} after {} pkts: {}",
                                            client_addr, backend_pkt_count, e,
                                        );
                                        break;
                                    }
                                    metrics::counter!("packets_relayed_total", "direction" => "backend_to_client").increment(1);
                                    metrics::counter!("bytes_relayed_total", "direction" => "backend_to_client").increment(len as u64);
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "Reverse relay recv error for {} after {} pkts: {}",
                                        client_addr, backend_pkt_count, e,
                                    );
                                    break;
                                }
                            }
                        }
                        tracing::debug!(
                            "Relay task for {} exiting (relayed {} backend packets)",
                            client_addr, backend_pkt_count,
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
                        sessions.remove(&client_addr);
                    }
                })
            };

            let session = Session::new(
                src_addr,
                backend_addr,
                backend_name.clone(),
                backend_socket.clone(),
                relay_task,
            );

            let is_new = sessions.insert(session);
            if is_new {
                info!(
                    "[w{}] New client {} → backend {} ({}) via :{}",
                    id, src_addr, backend_name, backend_addr, local_port
                );
                metrics::counter!("sessions_created_total", "server" => backend_name.clone()).increment(1);
                metrics::gauge!("sessions_active").set(sessions.active_count() as f64);
                metrics::gauge!("sessions_active_per_server", "server" => backend_name.clone()).set(
                    sessions.sessions_for_backend(backend_addr).len() as f64,
                );
            }

            // Forward the A2S_GETCHALLENGE to the backend
            backend_socket.send_to(data, backend_addr).await?;
        }
    }

    async fn handle_stateless_query(
        listener: &Arc<UdpSocket>,
        config: &Arc<ArcSwap<Config>>,
        query_socket: &Arc<UdpSocket>,
        data: &[u8],
        querier: SocketAddr,
    ) {
        let cfg = config.load();
        let default_server = cfg.default_server();
        let backend_addr = default_server.socket_addr();

        if let Err(e) = query_socket.send_to(data, backend_addr).await {
            debug!("Failed to forward query to backend: {}", e);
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
                if protocol::is_info_response(&resp_buf[..len]) {
                    protocol::rewrite_info_port(&mut resp_buf[..len], proxy_port);
                }
                if let Err(e) = listener.send_to(&resp_buf[..len], querier).await {
                    debug!("Failed to relay query response to {}: {}", querier, e);
                }
            }
            Ok(Err(e)) => {
                debug!("Query relay recv error: {}", e);
            }
            Err(_) => {
                debug!("Query relay timeout for {} from {}", backend_addr, querier);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn rate_limiter_allows_within_limit() {
        let rl = RateLimiter::new(3);
        let ip: IpAddr = Ipv4Addr::new(10, 0, 0, 1).into();
        assert!(rl.check(ip), "1st attempt should pass");
        assert!(rl.check(ip), "2nd attempt should pass");
        assert!(rl.check(ip), "3rd attempt should pass");
        assert!(!rl.check(ip), "4th attempt should be rejected");
        assert!(!rl.check(ip), "5th attempt should be rejected");
    }

    #[test]
    fn rate_limiter_different_ips_independent() {
        let rl = RateLimiter::new(1);
        let ip_a: IpAddr = Ipv4Addr::new(10, 0, 0, 1).into();
        let ip_b: IpAddr = Ipv4Addr::new(10, 0, 0, 2).into();
        assert!(rl.check(ip_a));
        assert!(rl.check(ip_b), "Different IP should have its own window");
        assert!(!rl.check(ip_a), "Same IP over limit should be rejected");
        assert!(!rl.check(ip_b), "Same IP over limit should be rejected");
    }

    #[test]
    fn rate_limiter_zero_disables() {
        let rl = RateLimiter::new(0);
        let ip: IpAddr = Ipv4Addr::new(10, 0, 0, 1).into();
        for _ in 0..100 {
            assert!(rl.check(ip), "limit=0 should always allow");
        }
    }

    #[test]
    fn rate_limiter_cleanup_removes_stale() {
        let rl = RateLimiter::new(3);
        let ip: IpAddr = Ipv4Addr::new(10, 0, 0, 1).into();
        rl.check(ip);
        assert_eq!(rl.tracked_ips(), 1);
        // Cleanup with zero TTL should remove everything
        rl.cleanup(Duration::from_secs(0));
        assert_eq!(rl.tracked_ips(), 0);
    }
}
