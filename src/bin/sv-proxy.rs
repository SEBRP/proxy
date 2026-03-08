use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use arc_swap::ArcSwap;
use tokio::net::UdpSocket;
use tracing::info;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

use sv_proxy::config::Config;
use multi_server_common::file_logger;
use multi_server_common::log_buffer::{LogBuffer, TuiLogLayer};
use sv_proxy::protocol;
use sv_proxy::proxy::Proxy;
use sv_proxy::session::SessionStore;
use sv_proxy::transfer::TransferEngine;
use sv_proxy::tui::{self, App};

const DEFAULT_CONFIG: &str = "config.toml";

#[tokio::main]
async fn main() -> Result<()> {
    let (config_path, log_dir_override) = parse_args();

    let log_buffer = LogBuffer::new();

    // Load config early so we can read log_dir before tracing init.
    let config = Config::load(&config_path)?;
    let log_dir = log_dir_override.or_else(|| config.proxy.log_dir.clone());

    let is_tty = atty::is(atty::Stream::Stdout);
    init_tracing(is_tty, &log_buffer, log_dir.as_deref());
    info!("Loaded config from {:?}", config_path);

    if let Some(ref bind) = config.proxy.metrics_bind {
        let addr: SocketAddr = bind.parse()?;
        let builder = metrics_exporter_prometheus::PrometheusBuilder::new();
        builder
            .with_http_listener(addr)
            .install()
            .expect("Failed to install Prometheus exporter");
        info!("Prometheus metrics on http://{}/metrics", addr);
    }

    let config = Arc::new(ArcSwap::new(Arc::new(config)));
    let sessions = SessionStore::new();

    let reaper_sessions = sessions.clone();
    let reaper_config = config.clone();
    let _reaper_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        loop {
            interval.tick().await;
            let timeout = Duration::from_secs(reaper_config.load().proxy.session_timeout);
            let expired = reaper_sessions.expire_inactive(timeout);
            if expired > 0 {
                metrics::counter!("sessions_reaped_total").increment(expired as u64);
                tracing::info!("Reaped {} inactive sessions", expired);
            }
            metrics::gauge!("sessions_active").set(reaper_sessions.active_count() as f64);
        }
    });

    spawn_config_reloader(config_path.clone(), config.clone());

    if is_tty {
        let proxy = Proxy::new(config.clone(), sessions.clone()).await?;
        let listener = proxy.listener();
        let transfer_engine = TransferEngine::new(
            sessions.clone(),
            listener.clone(),
            config.clone(),
        );

        let _health_handle = spawn_health_checker(
            config.clone(),
            sessions.clone(),
            listener.clone(),
        );

        let proxy_handle = tokio::spawn(async move {
            if let Err(e) = proxy.run().await {
                tracing::error!("Proxy error: {}", e);
            }
        });

        let mut app = App::new(config.clone(), sessions.clone(), log_buffer);
        app.set_transfer_engine(transfer_engine);
        tui::run_tui(app).await?;

        proxy_handle.abort();
        disconnect_all_clients(&sessions, &listener, "Proxy shutting down").await;
        info!("Shutdown complete.");
    } else {
        info!("Running in headless mode (no TTY detected)");
        let proxy = Proxy::new(config.clone(), sessions.clone()).await?;
        let listener = proxy.listener();

        let _health_handle = spawn_health_checker(
            config.clone(),
            sessions.clone(),
            listener.clone(),
        );

        tokio::select! {
            result = proxy.run() => { result?; }
            _ = shutdown_signal() => {
                info!("Received shutdown signal");
                disconnect_all_clients(&sessions, &listener, "Proxy shutting down").await;
                info!("Shutdown complete.");
            }
        }
    }

    Ok(())
}


fn spawn_config_reloader(path: PathBuf, config: Arc<ArcSwap<Config>>) {
    #[cfg(unix)]
    {
        tokio::spawn(async move {
            let mut sighup = tokio::signal::unix::signal(
                tokio::signal::unix::SignalKind::hangup(),
            )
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

async fn disconnect_all_clients(
    sessions: &SessionStore,
    listener: &Arc<UdpSocket>,
    reason: &str,
) {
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
            let in_ack = session
                .last_client_seq
                .load(Ordering::Relaxed);

            let pkt = protocol::build_channel_disconnect(out_seq, in_ack, reason);
            let _ = listener.send_to(&pkt, *client_addr).await;
        }
        sessions.remove(client_addr);
        metrics::counter!("disconnects_total", "reason" => "shutdown").increment(1);
    }
}

fn spawn_health_checker(
    config: Arc<ArcSwap<Config>>,
    sessions: SessionStore,
    listener: Arc<UdpSocket>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut failure_counts: std::collections::HashMap<String, u32> =
            std::collections::HashMap::new();

        let probe_socket = match UdpSocket::bind("0.0.0.0:0").await {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Failed to bind health probe socket: {}", e);
                return;
            }
        };

        loop {
            let cfg = config.load();
            let interval = Duration::from_secs(cfg.proxy.health_check_interval.max(1));
            let max_failures = cfg.proxy.health_check_failures.max(1);

            tokio::time::sleep(interval).await;

            // Probe each backend
            for server in &cfg.servers {
                let addr = server.socket_addr();

                let alive = probe_backend(&probe_socket, addr).await;
                let count = failure_counts.entry(server.address.clone()).or_insert(0);

                if alive {
                    if *count > 0 {
                        tracing::info!(
                            "Backend {} ({}) is responding again after {} missed checks",
                            server.name, server.address, count
                        );
                    }
                    *count = 0;
                    metrics::counter!("health_checks_total", "server" => server.name.clone(), "result" => "ok").increment(1);
                } else {
                    *count += 1;
                    metrics::counter!("health_checks_total", "server" => server.name.clone(), "result" => "fail").increment(1);
                    tracing::warn!(
                        "Backend {} ({}) health check failed ({}/{})",
                        server.name, server.address, count, max_failures
                    );

                    if *count >= max_failures {
                        tracing::error!(
                            "Backend {} ({}) is DOWN — disconnecting all clients",
                            server.name, server.address
                        );
                        disconnect_backend_clients(
                            &sessions, &listener, addr, &server.name,
                        ).await;
                        *count = 0; // Reset after disconnect so we re-detect if backend stays down
                    }
                }
            }
        }
    })
}

async fn probe_backend(sock: &UdpSocket, addr: SocketAddr) -> bool {
    // A2S_INFO query
    let query = {
        let mut q = vec![0xFF, 0xFF, 0xFF, 0xFF, b'T'];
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
        if let Some(session) = sessions.get_session(client_addr) {
            let out_seq = session
                .last_backend_seq
                .load(std::sync::atomic::Ordering::Relaxed)
                .wrapping_add(1);
            let in_ack = session
                .last_client_seq
                .load(std::sync::atomic::Ordering::Relaxed);

            let pkt = protocol::build_channel_disconnect(out_seq, in_ack, &reason);
            let _ = listener.send_to(&pkt, *client_addr).await;
        }

        sessions.remove(client_addr);
        metrics::counter!("disconnects_total", "reason" => "health").increment(1);
        tracing::info!("Disconnected client {} (backend {} down)", client_addr, backend_name);
    }
}

fn parse_args() -> (PathBuf, Option<String>) {
    let args: Vec<String> = std::env::args().collect();
    let mut config_path = PathBuf::from(DEFAULT_CONFIG);
    let mut log_dir: Option<String> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--config" | "-c" => {
                if i + 1 < args.len() {
                    config_path = PathBuf::from(&args[i + 1]);
                    i += 2;
                } else {
                    eprintln!("Error: --config requires a path argument");
                    std::process::exit(1);
                }
            }
            "--log-dir" => {
                if i + 1 < args.len() {
                    log_dir = Some(args[i + 1].clone());
                    i += 2;
                } else {
                    eprintln!("Error: --log-dir requires a path argument");
                    std::process::exit(1);
                }
            }
            "--help" | "-h" => {
                println!("sv-proxy - Source Engine server network proxy");
                println!();
                println!("Usage: sv-proxy [OPTIONS]");
                println!();
                println!("Options:");
                println!("  -c, --config <PATH>   Config file path [default: config.toml]");
                println!("      --log-dir <PATH>  Directory for daily log files (overrides config)");
                println!("  -h, --help            Show this help");
                std::process::exit(0);
            }
            other => {
                eprintln!("Unknown argument: {}", other);
                std::process::exit(1);
            }
        }
    }

    (config_path, log_dir)
}

fn init_tracing(is_tty: bool, log_buffer: &LogBuffer, log_dir: Option<&str>) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"));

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
