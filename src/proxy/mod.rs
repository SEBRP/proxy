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
use crate::constants::{
    MAINTENANCE_INTERVAL, RATE_LIMITER_CLEANUP_INTERVAL, RATE_LIMITER_ENTRY_TTL,
    WORKER_MAX_FAST_FAILURES, WORKER_RESPAWN_BASE_DELAY, WORKER_RESPAWN_MAX_DELAY,
    WORKER_RESPAWN_WINDOW,
};
use crate::daemon::DaemonClientHandle;
use crate::proxy::rejection::RejectionHandler;
use crate::proxy::worker::{WorkerContext, run_worker};
use crate::rate_limiter::RateLimiter;
use crate::routing::RoutingState;
use crate::session::SessionStore;
use crate::state::ProxyState;
use crate::steam_auth::SteamAuthHandle;

/// Cloneable bag of shared handles used to construct a `WorkerContext`.
/// Exists so `run_worker_supervised` can be a plain `async fn` without
/// borrowing `&Proxy` (which would prevent moving it into a spawned task).
#[derive(Clone)]
struct WorkerCtxArgs {
    listener: Arc<UdpSocket>,
    sessions: SessionStore,
    config: Arc<ArcSwap<Config>>,
    state: Arc<ProxyState>,
    routing: RoutingState,
    rate_limiter: Arc<RateLimiter>,
    rejection: RejectionHandler,
    steam_auth: Option<SteamAuthHandle>,
    daemon_client: Option<DaemonClientHandle>,
}

impl WorkerCtxArgs {
    async fn build(&self, id: usize) -> Result<WorkerContext> {
        let query_socket = WorkerContext::bind_query_socket().await?;
        Ok(WorkerContext {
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
        })
    }
}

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

        // Background tasks that run forever — kept in a separate set so their
        // exit is never mistaken for a worker crash.
        let mut bg_set = tokio::task::JoinSet::new();

        // Periodic rate limiter cleanup.
        let rl = self.rate_limiter.clone();
        bg_set.spawn(async move {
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
        bg_set.spawn(async move {
            loop {
                tokio::time::sleep(MAINTENANCE_INTERVAL).await;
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

        // Spawn each relay worker as a self-respawning task.  A dedicated task
        // per worker keeps the supervisor loop simple: it only needs to watch
        // bg_set for the (unexpected) case where a background task dies.
        for id in 0..worker_count {
            let proxy = self.build_worker_ctx_args();
            bg_set.spawn(Self::run_worker_supervised(id, proxy));
        }

        // Block until a background task exits — that should never happen.
        if let Some(result) = bg_set.join_next().await {
            bg_set.abort_all();
            match result {
                Ok(()) => return Err(anyhow::anyhow!("A proxy background task exited unexpectedly")),
                Err(e) => return Err(anyhow::anyhow!("A proxy background task panicked: {}", e)),
            }
        }

        Ok(())
    }

    /// Bundles all cloneable fields needed to build a `WorkerContext`.
    fn build_worker_ctx_args(&self) -> WorkerCtxArgs {
        WorkerCtxArgs {
            listener: self.listener.clone(),
            sessions: self.sessions.clone(),
            config: self.config.clone(),
            state: self.state.clone(),
            routing: self.routing.clone(),
            rate_limiter: self.rate_limiter.clone(),
            rejection: self.rejection.clone(),
            steam_auth: self.steam_auth.clone(),
            daemon_client: self.daemon_client.clone(),
        }
    }

    /// Runs worker `id`, automatically respawning it on failure.
    /// Gives up (and propagates the error) only when it crashes too fast too
    /// many times in a row (`WORKER_MAX_FAST_FAILURES` within `WORKER_RESPAWN_WINDOW`).
    async fn run_worker_supervised(id: usize, args: WorkerCtxArgs) {
        let mut fast_failures: u32 = 0;
        let mut backoff = WORKER_RESPAWN_BASE_DELAY;

        loop {
            let ctx = match args.build(id).await {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!(
                        "Relay worker {} failed to initialise (query socket): {} — retrying in {:?}",
                        id, e, backoff
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(WORKER_RESPAWN_MAX_DELAY);
                    continue;
                }
            };

            let started_at = std::time::Instant::now();
            if let Err(e) = run_worker(ctx).await {
                tracing::error!("Relay worker {} exited with error: {}", id, e);
            } else {
                tracing::error!("Relay worker {} exited unexpectedly (no error)", id);
            }

            // Count as a fast failure if it died within the detection window.
            if started_at.elapsed() < WORKER_RESPAWN_WINDOW {
                fast_failures += 1;
                if fast_failures >= WORKER_MAX_FAST_FAILURES {
                    tracing::error!(
                        "Relay worker {} crashed {} times rapidly — giving up",
                        id, fast_failures
                    );
                    return;
                }
            } else {
                // Survived long enough; reset the counter and backoff.
                fast_failures = 0;
                backoff = WORKER_RESPAWN_BASE_DELAY;
            }

            tracing::warn!(
                "Relay worker {} will respawn in {:?} (fast_failures={})",
                id, backoff, fast_failures
            );
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(WORKER_RESPAWN_MAX_DELAY);
        }
    }
}
