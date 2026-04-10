use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::Result;
use arc_swap::ArcSwap;
use dashmap::DashMap;
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::daemon_client::DaemonClientHandle;
use crate::protocol::{
    MAX_PACKET_SIZE, OobType, Packet, build_a2s_info_response,
    build_oob_reject_with_challenge, build_s2c_challenge, classify, describe_packet,
    extract_connect_challenge, extract_getchallenge_client_challenge,
    extract_steam_id_64_from_packet, hex_prefix, inject_connect_password, oob_type, read_ack,
    read_seq, rewrite_info_port, sniff_disconnect, write_ack,
};
use crate::proxy_state::ProxyState;
use crate::rate_limiter::{CLEANUP_INTERVAL, ENTRY_TTL, RateLimiter};
use crate::relay::spawn_backend_relay;
use crate::routing::{self, RejectReason, ResolveResult, RouteReason, RoutingState};
use crate::session::{ChannelState, Session, SessionStore};
use crate::steam_auth::SteamAuthHandle;

/// Prevents trivially spoofed C2S_CONNECT from triggering the reject popup.
const OFFLINE_CHALLENGE_TTL: Duration = Duration::from_secs(30);


/// (server_challenge, client_challenge, issued_at, reject_message)
type PendingChallenges = Arc<DashMap<IpAddr, (i32, i32, Instant, String)>>;

pub struct Proxy {
    config: Arc<ArcSwap<Config>>,
    state: Arc<ProxyState>,
    sessions: SessionStore,
    routing: RoutingState,
    listener: Arc<UdpSocket>,
    query_socket: Arc<UdpSocket>,
    rate_limiter: Arc<RateLimiter>,
    steam_auth: Option<SteamAuthHandle>,
    daemon_client: Option<DaemonClientHandle>,
    pending_challenges: PendingChallenges,
}

impl std::fmt::Debug for Proxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Proxy")
            .field("listener", &self.listener.local_addr())
            .field("sessions", &self.sessions.active_count())
            .field("steam_auth", &self.steam_auth.is_some())
            .finish()
    }
}

impl Proxy {
    pub async fn new(
        config: Arc<ArcSwap<Config>>,
        sessions: SessionStore,
        state: Arc<ProxyState>,
    ) -> Result<Self> {
        let cfg = config.load();
        let bind_addr = cfg.proxy.bind;
        let listener = UdpSocket::bind(bind_addr).await?;
        let query_socket = UdpSocket::bind("0.0.0.0:0").await?;
        let rate_limiter = Arc::new(RateLimiter::new(cfg.proxy.rate_limit_per_ip));
        info!(
            "Proxy listening on {} (rate limit: {}/s per IP)",
            bind_addr, cfg.proxy.rate_limit_per_ip
        );

        Ok(Self {
            config,
            state,
            sessions,
            routing: RoutingState::new(),
            listener: Arc::new(listener),
            query_socket: Arc::new(query_socket),
            rate_limiter,
            steam_auth: None,
            daemon_client: None,
            pending_challenges: Arc::new(DashMap::new()),
        })
    }

    pub fn listener(&self) -> Arc<UdpSocket> {
        self.listener.clone()
    }

    pub fn routing(&self) -> RoutingState {
        self.routing.clone()
    }

    pub fn set_steam_auth(&mut self, handle: SteamAuthHandle) {
        self.steam_auth = Some(handle);
    }

    pub fn set_daemon_client(&mut self, handle: DaemonClientHandle) {
        self.daemon_client = Some(handle);
    }

    pub async fn run(&self) -> Result<()> {
        let worker_count = self.config.load().proxy.relay_workers.max(1) as usize;
        info!("Spawning {} relay worker(s)", worker_count);

        let mut join_set = tokio::task::JoinSet::new();

        // Periodic rate limiter cleanup
        let rl = self.rate_limiter.clone();
        join_set.spawn(async move {
            loop {
                tokio::time::sleep(CLEANUP_INTERVAL).await;
                rl.cleanup(ENTRY_TTL);
            }
        });

        let pc = self.pending_challenges.clone();
        let sessions_for_cleanup = self.sessions.clone();
        let config_for_cleanup = self.config.clone();
        let routing_for_cleanup = self.routing.clone();
        let state_for_cache_age = self.state.clone();
        join_set.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                pc.retain(|_, (_, _, issued_at, _)| issued_at.elapsed() < OFFLINE_CHALLENGE_TTL);
                let ttl = Duration::from_secs(config_for_cleanup.load().proxy.transfer_intent_ttl);
                sessions_for_cleanup.expire_transfer_intents(ttl);
                routing_for_cleanup.expire_triage();

                // Update daemon cache age metric.
                let last_ms = state_for_cache_age.last_update_epoch_ms();
                if last_ms > 0 {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let age_secs = (now_ms.saturating_sub(last_ms)) as f64 / 1000.0;
                    metrics::gauge!("daemon_cache_age_seconds").set(age_secs);
                }
            }
        });

        for id in 0..worker_count {
            let listener = self.listener.clone();
            let sessions = self.sessions.clone();
            let config = self.config.clone();
            let state = self.state.clone();
            let routing = self.routing.clone();
            let query_socket = self.query_socket.clone();
            let rate_limiter = self.rate_limiter.clone();
            let steam_auth = self.steam_auth.clone();
            let daemon_client = self.daemon_client.clone();
            let pending_challenges = self.pending_challenges.clone();
            join_set.spawn(async move {
                if let Err(e) = Self::relay_worker(
                    id,
                    listener,
                    sessions,
                    config,
                    state,
                    routing,
                    query_socket,
                    rate_limiter,
                    steam_auth,
                    daemon_client,
                    pending_challenges,
                )
                .await
                {
                    tracing::error!("Relay worker {} exited with error: {}", id, e);
                }
            });
        }

        // Wait for any worker to exit
        join_set.join_next().await;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn relay_worker(
        id: usize,
        listener: Arc<UdpSocket>,
        sessions: SessionStore,
        config: Arc<ArcSwap<Config>>,
        state: Arc<ProxyState>,
        routing: RoutingState,
        query_socket: Arc<UdpSocket>,
        rate_limiter: Arc<RateLimiter>,
        steam_auth: Option<SteamAuthHandle>,
        daemon_client: Option<DaemonClientHandle>,
        pending_challenges: PendingChallenges,
    ) -> Result<()> {
        let mut buf = [0u8; MAX_PACKET_SIZE];

        loop {
            let (len, src_addr) = listener.recv_from(&mut buf).await?;
            let data = &mut buf[..len];

            // ── Known client ───────────────────────────────────────────────────
            if sessions.contains(&src_addr) {
                Self::handle_known_client(
                    id, &sessions, &state, &routing, data, src_addr,
                ).await?;
                continue;
            }

            // ── Unknown source ───────────────────────────────────────────────

            match classify(data) {
                // A2S_INFO, A2S_PLAYER, A2S_RULES
                Packet::Oob(t) if t.is_query() => {
                    if t == OobType::A2sInfo {
                        let cfg = config.load();
                        if let Some(ref steam_cfg) = cfg.steam_auth {
                            let count = sessions.active_count().min(255) as u8;
                            let max_p = steam_cfg
                                .effective_max_players(cfg.proxy.max_players)
                                .min(128) as u8;
                            let hostname = steam_cfg.resolve_hostname(count as u32, max_p as u32);
                            let port = listener.local_addr().map(|a| a.port()).unwrap_or(27015);
                            let pkt = build_a2s_info_response(
                                &hostname,
                                &steam_cfg.map,
                                &steam_cfg.gamemode,
                                count,
                                max_p,
                                &steam_cfg.version,
                                port,
                            );
                            if let Err(e) = listener.send_to(&pkt, src_addr).await {
                                debug!("Failed to send A2S_INFO response to {}: {}", src_addr, e);
                            }
                            if let Some(ref sa) = steam_auth {
                                sa.set_player_count(count as u32);
                            }
                            metrics::counter!("queries_handled_total", "handler" => "proxy")
                                .increment(1);
                            continue;
                        }
                    }

                    let handled_by_steam = if let Some(ref sa) = steam_auth {
                        let fed = sa.feed_packet(data, src_addr);
                        if fed {
                            debug!("Steam handled {} from {}", describe_packet(data), src_addr);
                            sa.drain_outgoing(&listener).await;
                        } else {
                            debug!(
                                "Steam did NOT handle {} from {} — forwarding to backend",
                                describe_packet(data),
                                src_addr
                            );
                        }
                        fed
                    } else {
                        false
                    };

                    if !handled_by_steam {
                        Self::handle_stateless_query(
                            &listener,
                            &state,
                            &query_socket,
                            data,
                            src_addr,
                        )
                        .await;
                        metrics::counter!("queries_handled_total", "handler" => "backend")
                            .increment(1);
                    } else {
                        metrics::counter!("queries_handled_total", "handler" => "steam")
                            .increment(1);
                    }

                    if let Some(ref sa) = steam_auth {
                        sa.set_player_count(sessions.active_count() as u32);
                    }

                    continue;
                }
                // Only create a session for A2S_GETCHALLENGE (real handshake start).
                Packet::Oob(OobType::A2sGetChallenge) => {}
                // Rejection two-step: client echoes the challenge we issued,
                // we reply with the stored reject message (offline / full / …).
                Packet::Oob(OobType::C2sConnect) => {
                    if let Some(entry) = pending_challenges.get(&src_addr.ip()) {
                        let (server_challenge, client_challenge, issued_at, ref msg) = *entry;
                        let msg = msg.clone();
                        drop(entry);
                        if issued_at.elapsed() < OFFLINE_CHALLENGE_TTL {
                            if let Some(echoed) = extract_connect_challenge(data) {
                                if echoed == server_challenge {
                                    pending_challenges.remove(&src_addr.ip());
                                    let reject =
                                        build_oob_reject_with_challenge(client_challenge, &msg);
                                    let _ = listener.send_to(&reject, src_addr).await;
                                    info!("Sent reject popup to {}: {}", src_addr, msg);
                                }
                            }
                        } else {
                            pending_challenges.remove(&src_addr.ip());
                        }
                    }
                    continue;
                }
                _ => {
                    let steam_took_it = if let Some(ref sa) = steam_auth {
                        let fed = sa.feed_packet(data, src_addr);
                        if fed {
                            sa.drain_outgoing(&listener).await;
                        }
                        fed
                    } else {
                        false
                    };
                    if !steam_took_it {
                        debug!(
                            "Dropping unknown packet from {} (len={}, first_byte=0x{:02X})",
                            src_addr,
                            len,
                            data.first().copied().unwrap_or(0)
                        );
                    }
                    continue;
                }
            }

            if !rate_limiter.check(src_addr.ip()) {
                debug!("Rate-limited A2S_GETCHALLENGE from {} — dropping", src_addr);
                metrics::counter!("rate_limited_total").increment(1);
                continue;
            }

            // ── New client connection ──────────────────────────────────
            let cfg = config.load();

            let intent_ttl = Duration::from_secs(cfg.proxy.transfer_intent_ttl);
            let resolve = routing::resolve_backend(
                &src_addr, &sessions, &state, &routing, intent_ttl,
            );

            let (target, route_reason) = match resolve {
                ResolveResult::Server(s, reason) => (s, reason),
                ResolveResult::Reject(reject_reason) => {
                    let (log_reason, msg) = match reject_reason {
                        RejectReason::NoServers => (
                            "all servers offline",
                            state.offline_message().to_string(),
                        ),
                        RejectReason::AllFull => (
                            "all servers full",
                            crate::rejection_messages::BACKENDS_FULL.to_string(),
                        ),
                    };
                    warn!("Rejecting connection from {} — {}", src_addr, log_reason);
                    let client_challenge = extract_getchallenge_client_challenge(data).unwrap_or(0);
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .subsec_nanos();
                    let server_challenge = (nanos as i32)
                        ^ (src_addr.port() as i32).wrapping_shl(16)
                        ^ client_challenge.wrapping_mul(0x5851F42D_u32 as i32);
                    pending_challenges.insert(src_addr.ip(), (server_challenge, client_challenge, Instant::now(), msg));
                    let server_steam_id = steam_auth.as_ref().map_or(0u64, |sa| sa.steam_id());
                    let challenge_pkt =
                        build_s2c_challenge(server_challenge, client_challenge, server_steam_id);
                    let _ = listener.send_to(&challenge_pkt, src_addr).await;
                    debug!(
                        "Issued reject challenge {} to {} ({})",
                        server_challenge, src_addr, log_reason
                    );
                    continue;
                }
            };

            // Reject when the proxy is full.
            if sessions.active_count() as u32 >= cfg.proxy.max_players {
                warn!(
                    "Rejecting connection from {} — max_players ({}) reached",
                    src_addr, cfg.proxy.max_players
                );
                let client_challenge = extract_getchallenge_client_challenge(data).unwrap_or(0);
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .subsec_nanos();
                let server_challenge = (nanos as i32)
                    ^ (src_addr.port() as i32).wrapping_shl(16)
                    ^ client_challenge.wrapping_mul(0x5851F42D_u32 as i32);
                let msg = crate::rejection_messages::render_proxy_full(&state, &cfg.daemon.proxy_id);
                pending_challenges.insert(src_addr.ip(), (server_challenge, client_challenge, Instant::now(), msg));
                let server_steam_id = steam_auth.as_ref().map_or(0u64, |sa| sa.steam_id());
                let challenge_pkt =
                    build_s2c_challenge(server_challenge, client_challenge, server_steam_id);
                let _ = listener.send_to(&challenge_pkt, src_addr).await;
                metrics::counter!("connections_rejected_full_total").increment(1);
                continue;
            }

            Self::create_session(
                id, &listener, &sessions, &routing, &daemon_client,
                target, route_reason, src_addr, data,
            ).await?;
        }
    }

    /// Process a packet from a known (already-connected) client.
    async fn handle_known_client(
        id: usize,
        sessions: &SessionStore,
        state: &Arc<ProxyState>,
        routing: &RoutingState,
        data: &mut [u8],
        src_addr: SocketAddr,
    ) -> Result<()> {
        if sessions.is_pending_retry(&src_addr) {
            if sniff_disconnect(data) {
                info!("Client {} disconnected after transfer (expected — reconnecting to new server)", src_addr);
                if let Some(backend_socket) = sessions.get_backend_socket(&src_addr) {
                    if let Some(backend_addr) = sessions.get_backend_addr(&src_addr) {
                        let _ = backend_socket.send_to(data, backend_addr).await;
                    }
                }
                sessions.remove(&src_addr);
                metrics::counter!("disconnects_total", "reason" => "transfer")
                    .increment(1);
                return Ok(());
            }
            debug!(
                "[w{}] Dropping packet from {} during transfer ({})",
                id,
                src_addr,
                describe_packet(data)
            );
            return Ok(());
        }

        if sniff_disconnect(data) {
            info!(
                "Client {} sent disconnect — pkt: {} | hex: [{}]",
                src_addr,
                describe_packet(data),
                hex_prefix(data, 16),
            );
            if let Some(backend_socket) = sessions.get_backend_socket(&src_addr) {
                if let Some(backend_addr) = sessions.get_backend_addr(&src_addr) {
                    let _ = backend_socket.send_to(data, backend_addr).await;
                }
            }
            sessions.remove(&src_addr);
            metrics::counter!("disconnects_total", "reason" => "client").increment(1);
            return Ok(());
        }

        // Password injection may produce a new buffer for C2S_CONNECT.
        let mut pw_injected: Option<Vec<u8>> = None;

        match classify(data) {
            Packet::Oob(OobType::C2sConnect) => {
                debug!(
                    "[w{}] {} → backend: {}",
                    id,
                    src_addr,
                    describe_packet(data),
                );

                // Extract SteamID64 from auth ticket.
                if let Some(steam_id) = extract_steam_id_64_from_packet(data) {
                    debug!("Extracted SteamID64 {} from {}", steam_id, src_addr);
                    sessions.set_steam_id(&src_addr, steam_id);
                    routing.insert_triage(src_addr.ip(), steam_id);
                    metrics::counter!("steamid_extractions_total", "result" => "ok")
                        .increment(1);

                    // Check routing rules for mismatch.
                    if let Some(session) = sessions.get_session(&src_addr) {
                        if let Some(target) = routing::check_routing_mismatch(
                            steam_id,
                            &session.backend_name,
                            state,
                        ) {
                            info!(
                                "Routing mismatch for {} (SteamID {}) — current: {}, target: {}",
                                src_addr, steam_id, session.backend_name, target
                            );
                            drop(session);
                            sessions.set_needs_redirect(&src_addr, target);
                        }
                    }
                } else {
                    warn!(
                        "Failed to extract SteamID64 from {} ({} byte packet) — routing to default",
                        src_addr,
                        data.len(),
                    );
                    metrics::counter!("steamid_extractions_total", "result" => "fail")
                        .increment(1);
                }

                // Inject backend password if configured.
                if let Some(backend_addr) = sessions.get_backend_addr(&src_addr) {
                    if let Some(server) = state.get_server_by_addr(backend_addr) {
                        if let Some(ref pw) = server.password {
                            if let Some(pkt) = inject_connect_password(data, pw) {
                                debug!(
                                    "Injected password for {} → {}",
                                    src_addr, server.server_id
                                );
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
                    id,
                    src_addr,
                    describe_packet(data),
                );
            }
            Packet::Channel => {
                if let Some(session) = sessions.get_session(&src_addr) {
                    session
                        .channel.last_client_seq
                        .store(read_seq(data), Ordering::Release);

                    // Post-injection fixup: Client->Backend ACK must
                    // be decremented by 1 to undo the extra seq the
                    // client saw from the injected retry packet.
                    if session.channel.pending_retry.load(Ordering::Acquire) {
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
                metrics::counter!("packets_relayed_total", "direction" => "client_to_backend").increment(1);
                metrics::counter!("bytes_relayed_total", "direction" => "client_to_backend").increment(send_buf.len() as u64);
            }
        }

        Ok(())
    }

    /// Create a new session for a client and forward the initial packet to the backend.
    #[allow(clippy::too_many_arguments)]
    async fn create_session(
        id: usize,
        listener: &Arc<UdpSocket>,
        sessions: &SessionStore,
        routing: &RoutingState,
        daemon_client: &Option<DaemonClientHandle>,
        target: crate::proxy_state::BackendServerInfo,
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

        let is_new = sessions.insert(session);
        if is_new {
            let reason = route_reason;
            if reason == RouteReason::TransferIntent {
                info!(
                    "[w{}] Transfer reconnect {} → backend {} ({}) via :{}",
                    id, src_addr, backend_name, backend_addr, local_port
                );
                metrics::counter!("transfer_reconnects_total", "server" => backend_name.clone())
                    .increment(1);
            } else {
                info!(
                    "[w{}] New client {} → backend {} ({}) via :{} ({})",
                    id, src_addr, backend_name, backend_addr, local_port, reason
                );
            }
            metrics::counter!("sessions_created_total", "server" => backend_name.clone())
                .increment(1);
        }

        // Forward the A2S_GETCHALLENGE to the backend
        backend_socket.send_to(data, backend_addr).await?;
        Ok(())
    }

    async fn handle_stateless_query(
        listener: &Arc<UdpSocket>,
        state: &Arc<ProxyState>,
        query_socket: &Arc<UdpSocket>,
        data: &[u8],
        querier: SocketAddr,
    ) {
        let Some(default) = state.default_server() else {
            debug!("No default server available for stateless query from {}", querier);
            return;
        };
        let backend_addr = default.address;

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
            }
            Err(_) => {
                debug!("Query relay timeout for {} from {}", backend_addr, querier);
            }
        }
    }
}

