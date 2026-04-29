use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use arc_swap::ArcSwap;
use tokio::net::UdpSocket;
use tracing::debug;

use crate::config::Config;
use crate::daemon::DaemonClientHandle;
use crate::protocol::MAX_PACKET_SIZE;
use crate::protocol::{OobType, Packet, build_a2s_info_response, classify, describe_packet};
use crate::proxy::handlers::{create_session, handle_known_client, handle_stateless_query};
use crate::proxy::rejection::{RejectionHandler, reject_backends, reject_proxy_full};
use crate::rate_limiter::RateLimiter;
use crate::routing::{self, RejectReason, ResolveResult, RoutingState};
use crate::session::SessionStore;
use crate::state::ProxyState;
use crate::steam_auth::SteamAuthHandle;

/// All shared state a relay worker needs — passed as a single struct instead
/// of 11 individual arguments.
pub struct WorkerContext {
    pub id: usize,
    pub listener: Arc<UdpSocket>,
    /// Per-worker query socket — fixes the shared-socket contention bug.
    /// Each worker owns its own ephemeral UDP socket for A2S queries.
    pub query_socket: Arc<UdpSocket>,
    pub sessions: SessionStore,
    pub config: Arc<ArcSwap<Config>>,
    pub state: Arc<ProxyState>,
    pub routing: RoutingState,
    pub rate_limiter: Arc<RateLimiter>,
    pub rejection: RejectionHandler,
    pub steam_auth: Option<SteamAuthHandle>,
    pub daemon_client: Option<DaemonClientHandle>,
}

impl WorkerContext {
    /// Bind a fresh ephemeral query socket for this worker.
    pub async fn bind_query_socket() -> Result<Arc<UdpSocket>> {
        Ok(Arc::new(UdpSocket::bind("0.0.0.0:0").await?))
    }
}

/// Main receive loop for one relay worker.
pub async fn run_worker(ctx: WorkerContext) -> Result<()> {
    let WorkerContext {
        id,
        listener,
        query_socket,
        sessions,
        config,
        state,
        routing,
        rate_limiter,
        rejection,
        steam_auth,
        daemon_client,
    } = ctx;

    let mut buf = [0u8; MAX_PACKET_SIZE];

    loop {
        let (len, src_addr) = listener.recv_from(&mut buf).await?;
        let data = &mut buf[..len];

        // ── Known client ─────────────────────────────────────────────────────
        if sessions.contains(&src_addr) {
            handle_known_client(id, &listener, &sessions, &state, &routing, data, src_addr).await?;
            continue;
        }

        // ── Unknown source ───────────────────────────────────────────────────
        match classify(data) {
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
                    handle_stateless_query(&listener, &state, &query_socket, data, src_addr);
                    metrics::counter!("queries_handled_total", "handler" => "backend").increment(1);
                } else {
                    metrics::counter!("queries_handled_total", "handler" => "steam").increment(1);
                }

                if let Some(ref sa) = steam_auth {
                    sa.set_player_count(sessions.active_count() as u32);
                }
                continue;
            }
            Packet::Oob(OobType::A2sGetChallenge) => {}
            Packet::Oob(OobType::C2sConnect) => {
                rejection
                    .handle_connect_echo(&listener, src_addr, data)
                    .await;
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

        let cfg = config.load();
        let intent_ttl = Duration::from_secs(cfg.proxy.transfer_intent_ttl);
        let resolve =
            routing::resolve_backend(src_addr.ip(), &sessions, &state, &routing, intent_ttl);

        let (target, route_reason) = match resolve {
            ResolveResult::Server(s, reason) => (s, reason),
            ResolveResult::Reject(reject_reason) => {
                let (log_reason, msg) = match reject_reason {
                    RejectReason::NoServers => {
                        ("all servers offline", state.offline_message().to_string())
                    }
                    RejectReason::AllFull => (
                        "all servers full",
                        crate::rejection_messages::BACKENDS_FULL.to_string(),
                    ),
                };
                tracing::warn!("Rejecting connection from {} — {}", src_addr, log_reason);
                reject_backends(
                    &rejection,
                    &listener,
                    src_addr,
                    data,
                    msg,
                    reject_reason,
                    steam_auth.as_ref(),
                )
                .await;
                continue;
            }
        };

        if sessions.active_count() as u32 >= cfg.proxy.max_players {
            tracing::warn!(
                "Rejecting connection from {} — max_players ({}) reached",
                src_addr,
                cfg.proxy.max_players
            );
            reject_proxy_full(
                &rejection,
                &listener,
                src_addr,
                data,
                &state,
                &cfg.daemon.proxy_id,
                steam_auth.as_ref(),
            )
            .await;
            continue;
        }

        create_session(
            id,
            &listener,
            &sessions,
            &routing,
            &daemon_client,
            target,
            route_reason,
            src_addr,
            data,
        )
        .await?;
    }
}
