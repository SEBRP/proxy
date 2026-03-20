use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use arc_swap::ArcSwap;
use dashmap::DashMap;
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::health::{ServerHealthMap, ServerStatus};
use crate::protocol::{
    MAX_PACKET_SIZE, OobType, Packet, SeqTranslator, build_a2s_info_response,
    build_oob_reject_with_challenge, build_s2c_challenge, classify, describe_packet,
    extract_connect_challenge, extract_connect_payload, extract_getchallenge_client_challenge,
    hex_prefix, inject_connect_password, oob_type, read_seq, rewrite_info_port, sniff_disconnect,
};
use crate::rate_limiter::{CLEANUP_INTERVAL, ENTRY_TTL, RateLimiter};
use crate::relay::spawn_backend_relay;
use crate::session::{Session, SessionStore};
use crate::steam_auth::SteamAuthHandle;

/// Prevents trivially spoofed C2S_CONNECT from triggering the reject popup.
const OFFLINE_CHALLENGE_TTL: Duration = Duration::from_secs(30);

/// (server_challenge, client_challenge, issued_at)
type PendingChallenges = Arc<DashMap<IpAddr, (i32, i32, Instant)>>;

pub struct Proxy {
    config: Arc<ArcSwap<Config>>,
    sessions: SessionStore,
    listener: Arc<UdpSocket>,
    query_socket: Arc<UdpSocket>,
    rate_limiter: Arc<RateLimiter>,
    health_map: ServerHealthMap,
    steam_auth: Option<SteamAuthHandle>,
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
        health_map: ServerHealthMap,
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
            sessions,
            listener: Arc::new(listener),
            query_socket: Arc::new(query_socket),
            rate_limiter,
            health_map,
            steam_auth: None,
            pending_challenges: Arc::new(DashMap::new()),
        })
    }

    pub fn listener(&self) -> Arc<UdpSocket> {
        self.listener.clone()
    }

    pub fn set_steam_auth(&mut self, handle: SteamAuthHandle) {
        self.steam_auth = Some(handle);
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
        join_set.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                pc.retain(|_, (_, _, issued_at)| issued_at.elapsed() < OFFLINE_CHALLENGE_TTL);
            }
        });

        for id in 0..worker_count {
            let listener = self.listener.clone();
            let sessions = self.sessions.clone();
            let config = self.config.clone();
            let query_socket = self.query_socket.clone();
            let rate_limiter = self.rate_limiter.clone();
            let health_map = self.health_map.clone();
            let steam_auth = self.steam_auth.clone();
            let pending_challenges = self.pending_challenges.clone();
            join_set.spawn(async move {
                if let Err(e) = Self::relay_worker(
                    id,
                    listener,
                    sessions,
                    config,
                    query_socket,
                    rate_limiter,
                    health_map,
                    steam_auth,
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

    async fn relay_worker(
        id: usize,
        listener: Arc<UdpSocket>,
        sessions: SessionStore,
        config: Arc<ArcSwap<Config>>,
        query_socket: Arc<UdpSocket>,
        rate_limiter: Arc<RateLimiter>,
        health_map: ServerHealthMap,
        steam_auth: Option<SteamAuthHandle>,
        pending_challenges: PendingChallenges,
    ) -> Result<()> {
        let mut buf = [0u8; MAX_PACKET_SIZE];

        loop {
            let (len, src_addr) = listener.recv_from(&mut buf).await?;
            let recv_time = Instant::now();
            let data = &mut buf[..len];

            // ── Known client ───────────────────────────────────────────────────
            if sessions.contains(&src_addr) {
                if sessions.is_transferring(&src_addr) {
                    // Still honour disconnects during transfer — the client
                    // may quit or time out while loading.  Removing the
                    // session makes execute_transfer() fail at the
                    // "Session disappeared" check so it won't complete into
                    // the void.
                    if sniff_disconnect(data) {
                        info!("Client {} disconnected during transfer", src_addr,);
                        // Forward to whichever backend the session currently
                        // points at (old backend — new one isn't wired yet).
                        if let Some(backend_socket) = sessions.get_backend_socket(&src_addr) {
                            if let Some(backend_addr) = sessions.get_backend_addr(&src_addr) {
                                let _ = backend_socket.send_to(data, backend_addr).await;
                            }
                        }
                        sessions.remove(&src_addr);
                        metrics::counter!("disconnects_total", "reason" => "client_mid_transfer")
                            .increment(1);
                        continue;
                    }
                    debug!(
                        "[w{}] Dropping packet from {} during transfer ({})",
                        id,
                        src_addr,
                        describe_packet(data)
                    );
                    continue;
                }

                if sniff_disconnect(data) {
                    info!(
                        "Client {} sent disconnect — pkt: {} | hex: [{}]",
                        src_addr,
                        describe_packet(data),
                        hex_prefix(data, 16),
                    );
                    // Forward the disconnect to the backend so it frees the
                    // player slot immediately instead of waiting for sv_timeout.
                    if let Some(backend_socket) = sessions.get_backend_socket(&src_addr) {
                        if let Some(backend_addr) = sessions.get_backend_addr(&src_addr) {
                            let _ = backend_socket.send_to(data, backend_addr).await;
                        }
                    }
                    sessions.remove(&src_addr);
                    metrics::counter!("disconnects_total", "reason" => "client").increment(1);
                    continue;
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
                        if let Some(payload) = extract_connect_payload(data) {
                            debug!(
                                "Cached connect payload for {} ({} bytes)",
                                src_addr,
                                payload.len()
                            );
                            sessions.set_cached_connect(&src_addr, payload);
                        }
                        // Inject backend password if configured.
                        if let Some(backend_addr) = sessions.get_backend_addr(&src_addr) {
                            let cfg = config.load();
                            if let Some(server) =
                                cfg.servers.iter().find(|s| s.socket_addr() == backend_addr)
                            {
                                if let Some(ref pw) = server.password {
                                    if let Some(pkt) = inject_connect_password(data, pw) {
                                        debug!(
                                            "Injected password for {} → {}",
                                            src_addr, server.name
                                        );
                                        pw_injected = Some(pkt);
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
                                .last_client_seq
                                .store(read_seq(data), Ordering::Release);

                            let translator = *session.seq_translator.lock().unwrap();
                            translator.translate_to_backend(data);
                        }
                    }
                    Packet::Split | Packet::Unknown => {}
                }

                if let Some(backend_socket) = sessions.get_backend_socket(&src_addr) {
                    if let Some(backend_addr) = sessions.get_backend_addr(&src_addr) {
                        let send_buf = pw_injected.as_deref().unwrap_or(data);
                        backend_socket.send_to(send_buf, backend_addr).await?;
                        sessions.touch(&src_addr);
                        metrics::histogram!("packet_relay_seconds", "direction" => "client_to_backend").record(recv_time.elapsed().as_secs_f64());
                        metrics::counter!("packets_relayed_total", "direction" => "client_to_backend").increment(1);
                        metrics::counter!("bytes_relayed_total", "direction" => "client_to_backend").increment(send_buf.len() as u64);
                    }
                }
                continue;
            }

            // ── Unknown source ───────────────────────────────────────────────

            match classify(data) {
                // A2S_INFO, A2S_PLAYER, A2S_RULES
                Packet::Oob(t) if t.is_query() => {
                    // Steam SDK always reports 0 players (proxy has no
                    // auth sessions), so we answer A2S_INFO ourselves.
                    if t == OobType::A2sInfo {
                        let cfg = config.load();
                        if let Some(ref steam_cfg) = cfg.steam_auth {
                            let count = sessions.active_count().min(255) as u8;
                            let max_p = steam_cfg
                                .effective_max_players(cfg.proxy.max_players)
                                .min(128) as u8; // gmod is capped at 128 in the SDK‚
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

                    // A2S_PLAYER / A2S_RULES (or A2S_INFO without steam_auth):
                    // let Steam handle them if active, else forward to backend.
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
                            &config,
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
                // Offline-rejection two-step: the client echoes our challenge in
                // C2S_CONNECT, allowing us to send a reject popup with the matching
                // challenge value (otherwise GMod silently drops it).
                Packet::Oob(OobType::C2sConnect) => {
                    if let Some(entry) = pending_challenges.get(&src_addr.ip()) {
                        let (server_challenge, client_challenge, issued_at) = *entry;
                        drop(entry);
                        if issued_at.elapsed() < OFFLINE_CHALLENGE_TTL {
                            if let Some(echoed) = extract_connect_challenge(data) {
                                if echoed == server_challenge {
                                    pending_challenges.remove(&src_addr.ip());
                                    let cfg = config.load();
                                    let msg = cfg.proxy.offline_message.as_deref().unwrap_or(
                                        "The server is currently offline. Please try again later.",
                                    );
                                    // S2C_CONNREJECT validates against m_retryChallenge
                                    // (the client_challenge), not m_nChallengeNr.
                                    // Src: engine/baseclientstate.cpp ProcessConnectionlessPacket
                                    let reject =
                                        build_oob_reject_with_challenge(client_challenge, msg);
                                    let _ = listener.send_to(&reject, src_addr).await;
                                    info!("Sent offline reject popup to {}", src_addr);
                                    metrics::counter!("connections_rejected_offline_total")
                                        .increment(1);
                                }
                            }
                        } else {
                            pending_challenges.remove(&src_addr.ip());
                        }
                    }
                    continue;
                }
                _ => {
                    // Steam master server uses OOB types we don't enumerate;
                    // let the SDK handle them before dropping.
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

            // Prefer the default backend; fall back to any online server.
            let target_server = {
                let default = cfg.default_server();
                let status = health_map
                    .get(&default.name)
                    .map(|v| *v)
                    .unwrap_or(ServerStatus::Unknown);

                if status == ServerStatus::Offline {
                    // Default is offline — find any online alternative.
                    cfg.servers.iter().find(|s| {
                        health_map
                            .get(&s.name)
                            .map(|v| *v == ServerStatus::Online)
                            .unwrap_or(false)
                    })
                } else {
                    Some(default)
                }
            };

            let Some(target_server) = target_server else {
                warn!(
                    "Rejecting connection from {} — all servers offline",
                    src_addr
                );
                // S2C_REJECT at A2S_GETCHALLENGE time is ignored because the
                // client hasn't stored m_nChallengeNr yet.  Issue a challenge
                // first, then reject on the subsequent C2S_CONNECT.
                // Src: engine/cl_main.cpp CClientState::ConnectionCrashed
                let client_challenge = extract_getchallenge_client_challenge(data).unwrap_or(0);
                // Non-crypto randomness is fine — just prevents blind C2S_CONNECT spoofs.
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .subsec_nanos();
                let server_challenge = (nanos as i32)
                    ^ (src_addr.port() as i32).wrapping_shl(16)
                    ^ client_challenge.wrapping_mul(0x5851F42D_u32 as i32);
                pending_challenges.insert(src_addr.ip(), (server_challenge, client_challenge, Instant::now()));
                let server_steam_id = steam_auth.as_ref().map_or(0u64, |sa| sa.steam_id());
                let challenge_pkt =
                    build_s2c_challenge(server_challenge, client_challenge, server_steam_id);
                let _ = listener.send_to(&challenge_pkt, src_addr).await;
                debug!(
                    "Issued offline challenge {} to {}",
                    server_challenge, src_addr
                );
                continue;
            };

            let backend_addr = target_server.socket_addr();
            let backend_name = target_server.name.clone();

            if sessions.active_count() as u32 >= cfg.proxy.max_players {
                warn!(
                    "Rejecting connection from {} — max_players ({}) reached",
                    src_addr, cfg.proxy.max_players
                );
                continue;
            }

            let backend_socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
            let local_port = backend_socket.local_addr()?.port();

            let last_backend_seq = Arc::new(AtomicU32::new(0));
            let channel_challenge = Arc::new(AtomicU32::new(0));
            let relay_task = spawn_backend_relay(
                backend_socket.clone(),
                listener.clone(),
                src_addr,
                backend_addr,
                sessions.clone(),
                last_backend_seq.clone(),
                SeqTranslator::ZERO,
                channel_challenge.clone(),
            );

            let session = Session::new(
                src_addr,
                backend_addr,
                backend_name.clone(),
                backend_socket.clone(),
                relay_task,
                last_backend_seq,
                channel_challenge,
            );

            let is_new = sessions.insert(session);
            if is_new {
                info!(
                    "[w{}] New client {} → backend {} ({}) via :{}",
                    id, src_addr, backend_name, backend_addr, local_port
                );
                metrics::counter!("sessions_created_total", "server" => backend_name.clone())
                    .increment(1);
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
        let start = Instant::now();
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
                if oob_type(&resp_buf[..len]) == Some(OobType::S2cInfo) {
                    rewrite_info_port(&mut resp_buf[..len], proxy_port);
                }
                if let Err(e) = listener.send_to(&resp_buf[..len], querier).await {
                    debug!("Failed to relay query response to {}: {}", querier, e);
                }
                metrics::histogram!("query_relay_seconds").record(start.elapsed().as_secs_f64());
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
