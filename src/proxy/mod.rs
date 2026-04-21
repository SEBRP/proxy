pub mod handlers;
pub mod rejection;
pub mod worker;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use arc_swap::ArcSwap;
use tokio::net::UdpSocket;
use tracing::info;

use crate::config::Config;
use crate::constants::{RATE_LIMITER_CLEANUP_INTERVAL, RATE_LIMITER_ENTRY_TTL};
use crate::daemon::DaemonClientHandle;
use crate::proxy::rejection::RejectionHandler;
use crate::proxy::worker::{WorkerContext, run_worker};
use crate::rate_limiter::RateLimiter;
use crate::routing::RoutingState;
use crate::session::SessionStore;
use crate::state::ProxyState;
use crate::steam_auth::SteamAuthHandle;

pub struct Proxy {
    config: Arc<ArcSwap<Config>>,
    state: Arc<ProxyState>,
    sessions: SessionStore,
    routing: RoutingState,
    listener: Arc<UdpSocket>,
    rate_limiter: Arc<RateLimiter>,
    steam_auth: Option<SteamAuthHandle>,
    daemon_client: Option<DaemonClientHandle>,
    rejection: RejectionHandler,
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
            rate_limiter,
            steam_auth: None,
            daemon_client: None,
            rejection: RejectionHandler::new(),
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

        // Periodic rate limiter cleanup.
        let rl = self.rate_limiter.clone();
        join_set.spawn(async move {
            loop {
                tokio::time::sleep(RATE_LIMITER_CLEANUP_INTERVAL).await;
                rl.cleanup(RATE_LIMITER_ENTRY_TTL);
            }
        });

        // Periodic cleanup: rejection challenges, transfer intents, known-player entries, cache age.
        let rejection_cleanup = self.rejection.clone();
        let sessions_cleanup = self.sessions.clone();
        let config_cleanup = self.config.clone();
        let routing_cleanup = self.routing.clone();
        let state_cleanup = self.state.clone();
        join_set.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                rejection_cleanup.cleanup();
                metrics::gauge!("handshake_challenge_pending")
                    .set(rejection_cleanup.pending_count() as f64);
                let ttl = Duration::from_secs(config_cleanup.load().proxy.transfer_intent_ttl);
                sessions_cleanup.expire_transfer_intents(ttl);
                routing_cleanup.expire_known_players();

                let last_ms = state_cleanup.last_update_epoch_ms();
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
            // Each worker gets its own ephemeral query socket (fixes contention bug).
            let query_socket = WorkerContext::bind_query_socket().await?;

            let ctx = WorkerContext {
                id,
                listener: self.listener.clone(),
                query_socket,
                sessions: self.sessions.clone(),
                config: self.config.clone(),
                state: self.state.clone(),
                routing: self.routing.clone(),
                rate_limiter: self.rate_limiter.clone(),
                rejection: self.rejection.clone(),
                steam_auth: self.steam_auth.clone(),
                daemon_client: self.daemon_client.clone(),
            };

            join_set.spawn(async move {
                if let Err(e) = run_worker(ctx).await {
                    tracing::error!("Relay worker {} exited with error: {}", id, e);
                }
            });
        }

        join_set.join_next().await;
        Ok(())
    }
}
