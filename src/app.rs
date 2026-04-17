use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use tokio::net::UdpSocket;

use crate::config::Config;
use crate::disconnect::{disconnect_all, disconnect_session};
use crate::session::SessionStore;

/// Spawn a background task that periodically reaps idle / expired sessions
/// and sends disconnect packets to both client and backend.
pub fn spawn_reaper(
    sessions: SessionStore,
    config: Arc<ArcSwap<Config>>,
    listener: Arc<UdpSocket>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        loop {
            interval.tick().await;
            let cfg = config.load();
            let timeout = Duration::from_secs(cfg.proxy.session_timeout);
            // transfer_timeout no longer needed — phases carry their own deadlines.
            let transfer_timeout = Duration::from_secs(cfg.proxy.transfer_intent_ttl);
            let expired = sessions.expire_inactive(timeout, transfer_timeout);
            if !expired.is_empty() {
                tracing::info!("Reaped {} inactive session(s)", expired.len());
                metrics::counter!("sessions_reaped_total").increment(expired.len() as u64);
                for (_addr, session) in &expired {
                    disconnect_session(session, &listener, "Timed out").await;
                }
            }
        }
    })
}

/// Spawn a background task that reloads `Config` from `path` on SIGHUP.
/// No-op on non-Unix platforms.
pub fn spawn_config_reloader(path: PathBuf, config: Arc<ArcSwap<Config>>) {
    #[cfg(unix)]
    {
        tokio::spawn(async move {
            let mut sighup =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
                    .expect("Failed to register SIGHUP handler");
            loop {
                sighup.recv().await;
                match Config::hot_reload(&path, &config) {
                    Ok(()) => {
                        metrics::counter!("config_reloads_total", "result" => "ok").increment(1);
                        tracing::info!("Config reloaded from {:?}", path);
                    }
                    Err(e) => {
                        metrics::counter!("config_reloads_total", "result" => "error").increment(1);
                        tracing::error!("Config reload failed (keeping old config): {}", e);
                    }
                }
            }
        });
    }

    #[cfg(not(unix))]
    {
        let _ = (path, config);
    }
}

/// Resolves when SIGTERM or Ctrl-C arrives.
pub async fn shutdown_signal() {
    use tokio::signal;

    #[cfg(unix)]
    {
        let mut sigterm =
            signal::unix::signal(signal::unix::SignalKind::terminate()).unwrap();
        tokio::select! {
            _ = signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }

    #[cfg(not(unix))]
    {
        signal::ctrl_c().await.ok();
    }
}

/// Send disconnect packets to all sessions and remove them from the store.
/// Called once on proxy shutdown.
pub async fn shutdown_all_clients(sessions: &SessionStore, listener: &Arc<UdpSocket>) {
    disconnect_all(sessions, listener, "Proxy shutting down").await;
}
