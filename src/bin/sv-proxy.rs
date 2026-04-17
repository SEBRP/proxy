use std::sync::Arc;

use std::io::IsTerminal;

use anyhow::Result;
use arc_swap::ArcSwap;
use tracing::info;

use multi_server_common::log_buffer::LogBuffer;
use multi_server_common::{metrics_init, tracing_init};
use sv_proxy::ProxyState;
use sv_proxy::app::{shutdown_all_clients, shutdown_signal, spawn_config_reloader, spawn_reaper};
use sv_proxy::config::Config;
use sv_proxy::daemon::spawn_daemon_client;
use sv_proxy::proxy::Proxy;
use sv_proxy::session::SessionStore;
use sv_proxy::steam_auth;
use sv_proxy::transfer::TransferEngine;
use sv_proxy::tui::{self, App};

#[tokio::main]
async fn main() -> Result<()> {
    let config_path = multi_server_common::config::resolve_config_path("config.toml");

    let log_buffer = LogBuffer::new();

    let config = Config::load(&config_path)?;

    let is_tty = std::io::stdout().is_terminal();
    tracing_init::init_tracing(
        is_tty,
        &log_buffer,
        std::path::Path::new("/var/sv-proxy/logs"),
    );
    info!("Loaded config from {:?}", config_path);

    if let Some(addr) = config.proxy.metrics_bind {
        use metrics_exporter_prometheus::Matcher;
        let handshake_buckets = vec![0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0];
        let session_buckets = vec![1.0, 5.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0, 3600.0];
        let bound = metrics_init::init_prometheus(&addr.to_string(), move |b| {
            b.set_buckets_for_metric(
                Matcher::Prefix("transfer_duration".to_string()),
                &handshake_buckets,
            )
            .expect("invalid transfer_duration buckets")
            .set_buckets_for_metric(
                Matcher::Prefix("connect_to_play".to_string()),
                &handshake_buckets,
            )
            .expect("invalid connect_to_play buckets")
            .set_buckets_for_metric(
                Matcher::Prefix("session_duration".to_string()),
                &session_buckets,
            )
            .expect("invalid session_duration buckets")
        })?;
        info!("Prometheus metrics on http://{}/metrics", bound);
    }

    metrics::gauge!("process_start_time_seconds").set(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64(),
    );

    let state = Arc::new(ProxyState::new());

    if let Some(ref msg) = config.proxy.offline_message {
        state.set_offline_message(msg);
    }

    let config = Arc::new(ArcSwap::new(Arc::new(config)));
    let sessions = SessionStore::new();

    spawn_config_reloader(config_path.clone(), config.clone());

    let mut proxy = Proxy::new(config.clone(), sessions.clone(), state.clone()).await?;
    sessions.set_routing(proxy.routing());
    let listener = proxy.listener();

    let _reaper = spawn_reaper(sessions.clone(), config.clone(), listener.clone());

    let steam_handle = steam_auth::spawn_steam_auth(config.clone(), listener.clone());
    if let Some(ref sh) = steam_handle {
        info!("Steam auth enabled — proxy will appear in the server browser");
        proxy.set_steam_auth(sh.clone());
    }

    let daemon_handle = spawn_daemon_client(
        config.clone(),
        state.clone(),
        sessions.clone(),
        listener.clone(),
    );
    proxy.set_daemon_client(daemon_handle.clone());

    if is_tty {
        let transfer_engine = TransferEngine::new(
            sessions.clone(),
            listener.clone(),
            state.clone(),
        );

        let proxy_handle = tokio::spawn(async move {
            if let Err(e) = proxy.run().await {
                tracing::error!("Proxy error: {}", e);
            }
        });

        let mut app = App::new(config.clone(), sessions.clone(), log_buffer, state.clone());
        app.set_transfer_engine(transfer_engine);
        app.set_listener(listener.clone());
        if let Some(ref sh) = steam_handle {
            app.set_steam_auth(sh.clone());
        }
        tui::run_tui(app).await?;

        if let Some(ref sh) = steam_handle {
            sh.request_stop();
        }
        proxy_handle.abort();
    } else {
        info!("Running in headless mode (no TTY detected)");
        tokio::select! {
            result = proxy.run() => { result?; }
            _ = shutdown_signal() => {
                info!("Received shutdown signal");
            }
        }
        if let Some(ref sh) = steam_handle {
            sh.request_stop();
        }
    }

    shutdown_all_clients(&sessions, &listener).await;
    info!("Shutdown complete.");

    Ok(())
}
