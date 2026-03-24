use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use std::io::IsTerminal;

use anyhow::Result;
use arc_swap::ArcSwap;
use tokio::net::UdpSocket;
use tracing::info;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use multi_server_common::file_logger;
use multi_server_common::log_buffer::{LogBuffer, TuiLogLayer};
use sv_proxy::ProxyState;
use sv_proxy::config::Config;
use sv_proxy::daemon_client::spawn_daemon_client;
use sv_proxy::health::spawn_health_checker;
use sv_proxy::protocol::build_channel_disconnect;
use sv_proxy::proxy::Proxy;
use sv_proxy::proxy_state::BackendServerInfo;
use sv_proxy::session::SessionStore;
use sv_proxy::steam_auth;
use sv_proxy::transfer::TransferEngine;
use sv_proxy::tui::{self, App};

#[tokio::main]
async fn main() -> Result<()> {
    let config_path = multi_server_common::config::resolve_config_path("config.toml");

    let log_buffer = LogBuffer::new();

    // Load config early so we can read log_dir before tracing init.
    let config = Config::load(&config_path)?;
    let log_dir = config.proxy.log_dir.clone();

    let is_tty = std::io::stdout().is_terminal();
    init_tracing(is_tty, &log_buffer, log_dir.as_deref());
    info!("Loaded config from {:?}", config_path);

    if let Some(addr) = config.proxy.metrics_bind {
        use metrics_exporter_prometheus::Matcher;
        let handshake_buckets = vec![0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0];
        metrics_exporter_prometheus::PrometheusBuilder::new()
            .set_buckets_for_metric(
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
                &[1.0, 5.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0, 3600.0],
            )
            .expect("invalid session_duration buckets")
            .with_http_listener(addr)
            .install()
            .expect("Failed to install Prometheus exporter");
        info!("Prometheus metrics on http://{}/metrics", addr);
    }

    // Record process start time for uptime calculation in Prometheus
    // (uptime = current_time - process_start_time_seconds).
    metrics::gauge!("process_start_time_seconds").set(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64(),
    );

    let state = Arc::new(ProxyState::new());

    // In legacy mode, seed ProxyState from [[server]] entries in config.
    if !config.is_daemon_mode() {
        for sc in &config.servers {
            let addr: std::net::SocketAddr = sc
                .address
                .parse()
                .expect("server address must be a valid SocketAddr");
            state.upsert_server(BackendServerInfo {
                server_id: sc.name.clone(),
                address: addr,
                max_players: sc.max_players as i32,
                player_count: 0,
                bot_count: 0,
                online: false,
                password: sc.password.clone(),
            });
            if sc.default {
                state.set_default_server_id(&sc.name);
            }
        }
        state.set_offline_message(
            &config.proxy.offline_message.clone().unwrap_or_default(),
        );
    }

    let config = Arc::new(ArcSwap::new(Arc::new(config)));
    let mut sessions = SessionStore::new();

    spawn_config_reloader(config_path.clone(), config.clone());

    let mut proxy = Proxy::new(config.clone(), sessions.clone(), state.clone()).await?;
    sessions.set_routing(proxy.routing());
    let listener = proxy.listener();

    // Reaper: periodically expire idle sessions and notify both sides.
    let reaper_sessions = sessions.clone();
    let reaper_config = config.clone();
    let reaper_listener = listener.clone();
    let _reaper_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        loop {
            interval.tick().await;
            let cfg = reaper_config.load();
            let timeout = Duration::from_secs(cfg.proxy.session_timeout);
            let transfer_timeout = Duration::from_secs(cfg.proxy.transfer_intent_ttl);
            let expired = reaper_sessions.expire_inactive(timeout, transfer_timeout);
            if !expired.is_empty() {
                tracing::info!("Reaped {} inactive session(s)", expired.len());
                metrics::counter!("sessions_reaped_total").increment(expired.len() as u64);
                for (client_addr, session) in &expired {
                    let out_seq = session
                        .last_backend_seq
                        .load(Ordering::Relaxed)
                        .wrapping_add(1);
                    let in_ack = session.last_client_seq.load(Ordering::Relaxed);
                    let chal = session.channel_challenge.load(Ordering::Relaxed);
                    // Notify client
                    let pkt = build_channel_disconnect(out_seq, in_ack, "Timed out", chal);
                    let _ = reaper_listener.send_to(&pkt, *client_addr).await;

                    // Notify backend
                    let backend_pkt = build_channel_disconnect(out_seq, 0, "Client timed out", chal);
                    let _ = session
                        .backend_socket
                        .send_to(&backend_pkt, session.backend_addr)
                        .await;
                }
            }
        }
    });

    // Start Steam Game Server registration if configured.
    let steam_handle = steam_auth::spawn_steam_auth(config.clone(), listener.clone());
    if let Some(ref sh) = steam_handle {
        info!("Steam auth enabled — proxy will appear in the server browser");
        proxy.set_steam_auth(sh.clone());
    }

    // In daemon mode: connect to daemon for server state.
    // In legacy mode: run the health checker polling loop.
    let daemon_handle = spawn_daemon_client(
        config.clone(),
        state.clone(),
        sessions.clone(),
        listener.clone(),
    );
    if let Some(ref dh) = daemon_handle {
        proxy.set_daemon_client(dh.clone());
    }
    if !config.load().is_daemon_mode() {
        let _health_handle = spawn_health_checker(
            config.clone(),
            sessions.clone(),
            listener.clone(),
            state.clone(),
        );
    }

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

        let mut app = App::new(
            config.clone(),
            sessions.clone(),
            log_buffer,
            state.clone(),
        );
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

    disconnect_all_clients(&sessions, &listener, "Proxy shutting down").await;
    info!("Shutdown complete.");

    Ok(())
}

fn spawn_config_reloader(path: PathBuf, config: Arc<ArcSwap<Config>>) {
    #[cfg(unix)]
    {
        tokio::spawn(async move {
            let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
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

async fn shutdown_signal() {
    use tokio::signal;

    #[cfg(unix)]
    {
        let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate()).unwrap();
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

async fn disconnect_all_clients(sessions: &SessionStore, listener: &Arc<UdpSocket>, reason: &str) {
    let clients = sessions.all_client_addrs();
    if clients.is_empty() {
        return;
    }
    info!("Disconnecting {} client(s): {}", clients.len(), reason);

    for client_addr in &clients {
        if let Some(session) = sessions.get_session(client_addr) {
            let out_seq = session
                .last_backend_seq
                .load(Ordering::Relaxed)
                .wrapping_add(1);
            let in_ack = session.last_client_seq.load(Ordering::Relaxed);
            let chal = session.channel_challenge.load(Ordering::Relaxed);
            // Notify client
            let pkt = build_channel_disconnect(out_seq, in_ack, reason, chal);
            let _ = listener.send_to(&pkt, *client_addr).await;

            // Notify backend so it frees the player slot immediately.
            let backend_socket = session.backend_socket.clone();
            let backend_addr = session.backend_addr;
            drop(session);
            let backend_pkt = build_channel_disconnect(out_seq, 0, reason, chal);
            let _ = backend_socket.send_to(&backend_pkt, backend_addr).await;
        }
        sessions.remove(client_addr);
        metrics::counter!("disconnects_total", "reason" => "shutdown").increment(1);
    }
}

fn init_tracing(is_tty: bool, log_buffer: &LogBuffer, log_dir: Option<&str>) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    // Optional file-logging layer — writes to <log_dir>/YYYY/MM/DD.log on a
    // dedicated OS thread so it never blocks the async runtime.
    let file_layer = log_dir.map(|dir| {
        let path = PathBuf::from(dir);
        eprintln!("File logging enabled → {}", path.display());
        let logger = file_logger::spawn_file_logger(path);
        file_logger::FileLogLayer::new(logger)
    });

    if is_tty {
        // TUI mode: only use the custom layer (no stdout, TUI owns the screen)
        tracing_subscriber::registry()
            .with(filter)
            .with(TuiLogLayer::new(log_buffer.clone()))
            .with(file_layer)
            .init();
    } else {
        // Headless: standard fmt to stdout + log buffer
        tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer().with_target(false))
            .with(TuiLogLayer::new(log_buffer.clone()))
            .with(file_layer)
            .init();
    }
}
